/* AAC-LC. Synchronous AudioConverter input; no borrowed slice is retained.
 * A per-session mutex protects the converter. The bank mutex never spans
 * an AudioToolbox call. Draining and epoch transitions use distinct paths. */
#include <AudioToolbox/AudioToolbox.h>
#include <pthread.h>
#include <stdbool.h>
#include <stdlib.h>
#include <string.h>

enum { SESSIONS = 16, SLOTS = 256, INPUTS = 32, MAX_BYTES = 4096, BUDGET = 8 };
enum { AAC_BANK = 0x4154, PCM_BANK = 0x5043, DRY = 'dry!' };
enum { INVALID = -1, STALE = -2, BUSY = -3, FAULT = -4, OLD = -6, TIME_OVERFLOW = -7 };
enum { FREE, RESERVED, QUEUED, LEASED };

typedef struct {
    uint64_t token, length;
    int64_t pts, dts, duration;
    uint64_t epoch;
    uint32_t kind, track;
} Output;

typedef struct {
    Output out;
    uint64_t owner;
    uint32_t gen, state;
    uint8_t data[MAX_BYTES];
} Packet;

typedef struct {
    uint32_t gen, state, frames, channels;
    float data[2048];
} Input;

typedef struct {
    AudioConverterRef converter;
    uint64_t id;
    uint32_t channels, rate, priming, step, track;
    uint8_t asc[2];
    bool started, drained, failed, eof;
    uint64_t epoch;
    int64_t next, position;
    Packet *queue[SLOTS];
    unsigned head, count;
    float samples[2][2048];
    uint32_t frames, offset, current;
} Session;

typedef struct { pthread_mutex_t owner; uint32_t gen; Session *session; } Entry;
static Entry entries[SESSIONS];
static pthread_once_t once = PTHREAD_ONCE_INIT;
static pthread_mutex_t bank = PTHREAD_MUTEX_INITIALIZER;
static Packet packets[SLOTS];
static Input inputs[INPUTS];

static void initialize(void) {
    for (unsigned i = 0; i < SESSIONS; ++i) pthread_mutex_init(&entries[i].owner, NULL);
}

static Entry *acquire(uint64_t id) {
    pthread_once(&once, initialize);
    if ((uint32_t)id >= SESSIONS) return NULL;
    Entry *e = &entries[(uint32_t)id];
    pthread_mutex_lock(&e->owner);
    if (e->session && e->gen == id >> 32) return e;
    pthread_mutex_unlock(&e->owner);
    return NULL;
}

static uint64_t bits(uint16_t tag, uint16_t i, uint32_t gen) {
    return ((uint64_t)tag << 48) | ((uint64_t)i << 32) | gen;
}

static Input *pcm(uint64_t token) {
    uint16_t i = token >> 32;
    return i < INPUTS && inputs[i].state && token == bits(PCM_BANK, i, inputs[i].gen) ? &inputs[i] : NULL;
}

uint64_t blood_at_acquire(void) {
    uint64_t token = 0;
    pthread_mutex_lock(&bank);
    for (unsigned i = 0; i < INPUTS; ++i) {
        Input *in = &inputs[i];
        if (in->state != FREE || in->gen == UINT32_MAX) continue;
        in->state = RESERVED;
        token = bits(PCM_BANK, i, ++in->gen);
        break;
    }
    pthread_mutex_unlock(&bank);
    return token;
}

int32_t blood_at_write(uint64_t token, const float *data, size_t n, uint32_t frames, uint32_t channels) {
    if (!channels || channels > 2 || !frames || frames > 1024 || n != frames * channels) return INVALID;
    pthread_mutex_lock(&bank);
    Input *in = pcm(token);
    bool ok = in && in->state == RESERVED;
    if (ok) {
        memcpy(in->data, data, n * sizeof(float));
        in->frames = frames;
        in->channels = channels;
        in->state = QUEUED;
    }
    pthread_mutex_unlock(&bank);
    return ok ? 0 : STALE;
}

void blood_at_cancel(uint64_t token) {
    pthread_mutex_lock(&bank);
    Input *in = pcm(token);
    if (in && in->state != LEASED) in->state = FREE;
    pthread_mutex_unlock(&bank);
}

static Packet *packet(uint64_t token) {
    uint16_t i = token >> 32;
    return i < SLOTS && packets[i].state == LEASED && packets[i].out.token == token ? &packets[i] : NULL;
}

uint32_t blood_at_occupied(uint64_t id) {
    unsigned count = 0;
    pthread_mutex_lock(&bank);
    for (unsigned i = 0; i < SLOTS; ++i)
        if (packets[i].state != FREE && packets[i].owner == id) ++count;
    pthread_mutex_unlock(&bank);
    return count;
}
uint64_t blood_at_read(uint64_t token, uint8_t *dst, size_t n) {
    pthread_mutex_lock(&bank);
    Packet *p = packet(token);
    size_t len = p ? p->out.length : 0;
    if (n && n < len) len = 0;
    if (n && len) memcpy(dst, p->data, len);
    pthread_mutex_unlock(&bank);
    return len;
}

void blood_at_release(uint64_t token) {
    pthread_mutex_lock(&bank);
    Packet *p = packet(token);
    if (p) p->state = FREE;
    pthread_mutex_unlock(&bank);
}

static OSStatus set_rate(Session *s, uint32_t kbps) {
    UInt32 bps = kbps * 1000;
    OSStatus rc = AudioConverterSetProperty(s->converter, kAudioConverterEncodeBitRate, sizeof(bps), &bps);
    // Applicable rates are channel- and implementation-dependent. Never silently
    // lower a requested rate or turn a rejected format into a converter fault.
    if (rc == kAudioCodecUnsupportedFormatError || rc == kAudioConverterErr_FormatNotSupported ||
        rc == kAudio_ParamError) return INVALID;
    return rc ? FAULT : 0;
}

static OSStatus create(Session *s, uint32_t kbps, bool vbr) {
    AudioStreamBasicDescription pcm_format = {
        .mSampleRate = s->rate, .mFormatID = kAudioFormatLinearPCM,
        .mFormatFlags = kAudioFormatFlagsNativeFloatPacked | kAudioFormatFlagIsNonInterleaved,
        .mBytesPerPacket = 4, .mFramesPerPacket = 1, .mBytesPerFrame = 4,
        .mChannelsPerFrame = s->channels, .mBitsPerChannel = 32
    };
    AudioStreamBasicDescription aac = { .mSampleRate = s->rate, .mFormatID = kAudioFormatMPEG4AAC,
        .mFormatFlags = kMPEG4Object_AAC_LC, .mFramesPerPacket = 1024, .mChannelsPerFrame = s->channels };
    OSStatus rc = AudioConverterNew(&pcm_format, &aac, &s->converter);
    if (rc) return rc;
    UInt32 mode = vbr ? kAudioCodecBitRateControlMode_LongTermAverage : kAudioCodecBitRateControlMode_Constant;
    rc = AudioConverterSetProperty(s->converter, kAudioCodecPropertyBitRateControlMode, sizeof(mode), &mode);
    if (!rc) rc = set_rate(s, kbps);
    if (rc) return rc;
    AudioConverterPrimeInfo info = {0};
    UInt32 size = sizeof(info);
    rc = AudioConverterGetProperty(s->converter, kAudioConverterPrimeInfo, &size, &info);
    if (rc) return rc;
    s->priming = info.leadingFrames;
    UInt32 max = 0;
    size = sizeof(max);
    rc = AudioConverterGetProperty(s->converter, kAudioConverterPropertyMaximumOutputPacketSize, &size, &max);
    if (rc || max > MAX_BYTES) return FAULT;
    return 0;
}

int32_t blood_at_open(uint32_t rate, uint32_t channels, uint32_t kbps, bool vbr,
                      const uint8_t *asc, size_t n, uint64_t *id) {
    if ((rate != 48000 && rate != 44100) || !channels || channels > 2 || kbps < 64 || kbps > 320 || n != 2)
        return INVALID;
    pthread_once(&once, initialize);
    for (unsigned i = 0; i < SESSIONS; ++i) {
        Entry *e = &entries[i];
        if (pthread_mutex_trylock(&e->owner)) continue;
        if (e->session || e->gen == UINT32_MAX) { pthread_mutex_unlock(&e->owner); continue; }
        Session *s = calloc(1, sizeof(*s));
        if (!s) { pthread_mutex_unlock(&e->owner); return BUSY; }
        s->rate = rate;
        s->step = 141120000 / rate;
        s->channels = channels;
        memcpy(s->asc, asc, n);
        OSStatus rc = create(s, kbps, vbr);
        if (rc) {
            if (s->converter) AudioConverterDispose(s->converter);
            free(s);
        } else {
            e->session = s;
            *id = ((uint64_t)++e->gen << 32) | i;
            s->id = *id;
        }
        pthread_mutex_unlock(&e->owner);
        return rc == INVALID ? INVALID : rc ? FAULT : 0;
    }
    return BUSY;
}

uint32_t blood_at_info(uint64_t id, uint8_t *asc, size_t n) {
    Entry *e = acquire(id);
    if (!e) return 0;
    if (n == 2) memcpy(asc, e->session->asc, 2);
    uint32_t priming = e->session->priming;
    pthread_mutex_unlock(&e->owner);
    return priming;
}

int32_t blood_at_bitrate(uint64_t id, uint32_t kbps) {
    if (kbps < 64 || kbps > 320) return INVALID;
    Entry *e = acquire(id);
    if (!e) return STALE;
    OSStatus rc = set_rate(e->session, kbps);
    pthread_mutex_unlock(&e->owner);
    return rc;
}

// Zero packets + noErr is permanent EOS. A temporary shortage must return
// a distinct error so the converter retains its lookahead and MDCT history.
static OSStatus supply(AudioConverterRef converter, UInt32 *n, AudioBufferList *abl,
                       AudioStreamPacketDescription **desc, void *ctx) {
    (void)converter;
    Session *s = ctx;
    if (desc) *desc = NULL;
    uint32_t available = s->frames - s->offset;
    if (*n > available) *n = available;
    if (!*n) return s->eof ? noErr : DRY;
    if (abl->mNumberBuffers < s->channels) { *n = 0; return kAudio_ParamError; }
    abl->mNumberBuffers = s->channels;
    for (unsigned ch = 0; ch < s->channels; ++ch) {
        abl->mBuffers[ch] = (AudioBuffer){1, *n * sizeof(float), s->samples[s->current] + ch*s->frames + s->offset};
    }
    s->offset += *n;
    return noErr;
}

// Reserve a complete transaction before consuming input. One block can
// produce one new AU, plus at most the priming, padding and config packets.
static bool reserve(Packet **batch, uint64_t owner) {
    unsigned count = 0;
    pthread_mutex_lock(&bank);
    for (unsigned i = 0; i < SLOTS && count < BUDGET; ++i) {
        Packet *p = &packets[i];
        if (p->state != FREE || p->gen == UINT32_MAX) continue;
        p->state = RESERVED;
        p->owner = owner;
        p->out.token = bits(AAC_BANK, i, ++p->gen);
        batch[count++] = p;
    }
    if (count < BUDGET) for (unsigned i = 0; i < count; ++i) batch[i]->state = FREE;
    pthread_mutex_unlock(&bank);
    return count == BUDGET;
}

static void discard(Session *s) {
    pthread_mutex_lock(&bank);
    while (s->count) s->queue[(s->head + --s->count) % SLOTS]->state = FREE;
    pthread_mutex_unlock(&bank);
}

static int pump(Session *s, Packet **batch, unsigned *used) {
    while (*used < BUDGET) {
        Packet *p = batch[*used];
        AudioBufferList out = { .mNumberBuffers = 1, .mBuffers = {{s->channels, MAX_BYTES, p->data}} };
        AudioStreamPacketDescription desc = {0};
        UInt32 count = 1;
        OSStatus rc = AudioConverterFillComplexBuffer(s->converter, supply, s, &count, &out, &desc);
        if (rc && rc != DRY) return FAULT;
        if (count) {
            uint32_t bytes = out.mBuffers[0].mDataByteSize;
            if (count != 1 || !bytes || bytes > MAX_BYTES || desc.mStartOffset != 0) return FAULT;
            int64_t duration = (int64_t)s->step * 1024;
            p->out = (Output){p->out.token, bytes, s->position, s->position, duration, s->epoch, 0, s->track};
            if (__builtin_add_overflow(s->position, duration, &s->position)) return TIME_OVERFLOW;
            ++*used;
        }
        if (!count || rc == DRY) return s->offset == s->frames ? 0 : FAULT;
    }
    return FAULT;
}

static int convert(Session *s, const float *data, uint32_t frames, int64_t pts, uint64_t epoch, uint32_t track) {
    bool eof = frames == 0;
    if (eof && (!s->started || s->drained)) return 0;
    if (!eof && s->started && epoch < s->epoch) return OLD;
    bool fresh = !eof && (!s->started || epoch > s->epoch);
    if (!fresh && s->failed) return FAULT;
    if (!eof && !fresh && (s->drained || pts != s->next || track != s->track)) return INVALID;
    int64_t start = 0, next = 0;
    if (!eof && (__builtin_sub_overflow(pts, (int64_t)s->priming*s->step, &start) ||
                 __builtin_add_overflow(pts, (int64_t)frames*s->step, &next))) return TIME_OVERFLOW;
    Packet *batch[BUDGET];
    if (!reserve(batch, s->id)) return BUSY;
    unsigned used = 0;
    int result = 0;
    if (fresh) {
        if (s->started && AudioConverterReset(s->converter)) result = FAULT;
        discard(s);
        s->epoch = epoch;
        s->track = track;
        s->position = start;
        s->started = true;
        s->drained = false;
        s->failed = false;
        Packet *p = batch[used++];
        memcpy(p->data, s->asc, 2);
        p->out = (Output){p->out.token, 2, pts, pts, 0, epoch, 3, track};
    }
    s->eof = eof;
    s->frames = frames;
    s->offset = 0;
    if (!eof) {
        s->current ^= 1;
        memcpy(s->samples[s->current], data, frames * s->channels * sizeof(float));
        s->next = next;
    }
    if (!result) result = pump(s, batch, &used);
    if (result) { used = 0; s->failed = true; }
    else if (eof) s->drained = true;
    pthread_mutex_lock(&bank);
    for (unsigned i = 0; i < BUDGET; ++i) {
        batch[i]->state = i < used ? QUEUED : FREE;
        if (i < used) s->queue[(s->head + s->count++) % SLOTS] = batch[i];
    }
    pthread_mutex_unlock(&bank);
    return result;
}

int32_t blood_at_submit(uint64_t id, uint64_t token, const float *src, size_t n, uint32_t frames,
                        uint32_t channels, uint32_t rate, int64_t pts, uint64_t epoch, uint32_t track) {
    Entry *e = acquire(id);
    if (!e) return STALE;
    Session *s = e->session;
    int result = 0;
    Input *in = NULL;
    if (!frames || frames > 1024 || channels != s->channels || (rate && rate != s->rate)) result = INVALID;
    else if (token) {
        pthread_mutex_lock(&bank);
        in = pcm(token);
        if (!in || in->state != QUEUED || in->frames != frames || in->channels != channels) {
            in = NULL;
            result = INVALID;
        } else {
            in->state = LEASED;
            src = in->data;
        }
        pthread_mutex_unlock(&bank);
    } else if (n != frames * channels) result = INVALID;
    if (!result) result = convert(s, src, frames, pts, epoch, track);
    if (in) {
        pthread_mutex_lock(&bank);
        in->state = result ? QUEUED : FREE;
        pthread_mutex_unlock(&bank);
    }
    pthread_mutex_unlock(&e->owner);
    return result;
}

int32_t blood_at_poll(uint64_t id, Output *out) {
    Entry *e = acquire(id);
    if (!e) return STALE;
    Session *s = e->session;
    int result = s->failed ? FAULT : 0;
    if (s->count) {
        Packet *p = s->queue[s->head];
        s->head = (s->head + 1) % SLOTS;
        --s->count;
        pthread_mutex_lock(&bank);
        *out = p->out;
        p->state = LEASED;
        pthread_mutex_unlock(&bank);
        result = 1;
    }
    pthread_mutex_unlock(&e->owner);
    return result;
}

int32_t blood_at_flush(uint64_t id) {
    Entry *e = acquire(id);
    if (!e) return STALE;
    int result = convert(e->session, NULL, 0, 0, 0, 0);
    pthread_mutex_unlock(&e->owner);
    return result;
}

void blood_at_close(uint64_t id) {
    Entry *e = acquire(id);
    if (!e) return;
    Session *s = e->session;
    discard(s);
    AudioConverterDispose(s->converter);
    free(s);
    e->session = NULL;
    pthread_mutex_unlock(&e->owner);
}
