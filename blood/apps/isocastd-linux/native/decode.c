// AVC ingress. The reactor copies one bounded AU; the worker owns Wels and
// publishes immutable, size-sealed NV12 memfds for the Vulkan compositor.
#define _GNU_SOURCE
#include <dlfcn.h>
#include <fcntl.h>
#include <math.h>
#include <pthread.h>
#include <stdlib.h>
#include <string.h>
#include <sys/mman.h>
#include <unistd.h>
#include "../../../pkg/frame/dmabuf/include/blood_dmabuf.h"
#include "../../../pkg/codec/openh264/native/abi.h"
#include "../../../pkg/codec/openh264/native/loader.h"

extern uint64_t blood_pw_now(void);
extern bool iso_unbind(uint64_t);

// Prefix of Cisco's ISVCDecoder C ABI, 2.5 and 2.6. See the BSD-2-Clause
// notice in abi.h. Unlike the encoder, Initialize and Create return long.
typedef struct {
    char *file;
    unsigned load;
    unsigned char layer;
    int conceal;
    bool parse_only;
    struct { unsigned size; int type; } stream;
} DecodeParams;
typedef struct {
    int ready;
    unsigned long long input, output;
    int w, h, format, stride[2];
    uint8_t *planes[3];
} BufferInfo;
typedef const struct Methods *Decoder;
struct Methods {
    long (*initialize)(Decoder *, const DecodeParams *);
    long (*uninitialize)(Decoder *);
    int (*decode)(Decoder *, const uint8_t *, int, uint8_t **, int *, int *, int *);
    int (*no_delay)(Decoder *, const uint8_t *, int, uint8_t **, BufferInfo *);
    int (*decode2)(Decoder *, const uint8_t *, int, uint8_t **, BufferInfo *);
};
_Static_assert(sizeof(DecodeParams) == 32 && sizeof(BufferInfo) == 72, "OpenH264 LP64 ABI");
typedef struct {
    void *lib;
    long (*create)(Decoder **);
    void (*destroy)(Decoder *);
    Decoder *decoder;
    void *opus_lib;
    void *(*opus_create)(int, int, int *);
    int (*opus_decode)(void *, const uint8_t *, int, float *, int, int);
    void (*opus_destroy)(void *);
    void *opus;
} Backend;

typedef struct IsoAacDec IsoAacDec;
typedef void (*IsoPcmSink)(void *, int64_t, const float *, size_t, int64_t, int64_t, uint64_t);
extern bool iso_aac_dec_available(void);
extern IsoAacDec *iso_aac_dec_new(void);
extern void iso_aac_dec_reset(IsoAacDec *);
extern void iso_aac_dec_free(IsoAacDec *);
extern void iso_aac_dec_pump(IsoAacDec *, int64_t, uint64_t, IsoPcmSink, void *);
extern void iso_aac_dec_push(IsoAacDec *, const uint8_t *, size_t, int64_t, int64_t, int64_t, int64_t, uint64_t, IsoPcmSink, void *);

static bool bind_backend(void *ctx, void *lib) {
    if (!lib) return false;
    Backend *b = (Backend *)ctx;
    void (*version)(Version *) = dlsym(lib, "WelsGetCodecVersionEx");
    Version v = {0};
    if (version) version(&v);
    b->create = dlsym(lib, "WelsCreateDecoder");
    b->destroy = dlsym(lib, "WelsDestroyDecoder");
    if (v.major == 2 && v.minor >= 6 && b->create && b->destroy) {
        // Reject stub libraries such as Fedora's noopenh264, which export the
        // symbols and report version 2.6 but cannot create a decoder.
        Decoder *probe = NULL;
        if (b->create(&probe) == 0 && probe && *probe) {
            b->destroy(probe);
            b->lib = lib;
            return true;
        }
        if (probe) b->destroy(probe);
    }
    b->create = NULL;
    b->destroy = NULL;
    dlclose(lib);
    return false;
}

static unsigned open_backend(Backend *b) {
    unsigned mask = oh264_load_default_linux(bind_backend, b) ? (1u << 1) : 0;
    void *olib = dlopen("libopus.so.0", RTLD_NOW | RTLD_LOCAL);
    if (olib) {
        b->opus_create = dlsym(olib, "opus_decoder_create");
        b->opus_decode = dlsym(olib, "opus_decode_float");
        b->opus_destroy = dlsym(olib, "opus_decoder_destroy");
        if (b->opus_create && b->opus_decode && b->opus_destroy) {
            b->opus_lib = olib;
            mask |= 1u << 8;
        } else {
            dlclose(olib);
        }
    }
    if (iso_aac_dec_available()) mask |= 1u << 3;
    mask |= 1u << 11; // 48 kHz stereo s16le PCM (e.g. G.711 decoded in Blood)
    return mask;
}

static void close_opus(Backend *b) {
    if (b->opus) {
        b->opus_destroy(b->opus);
        b->opus = NULL;
    }
}

static void close_backend(Backend *b) {
    close_opus(b);
    if (b->opus_lib) { dlclose(b->opus_lib); b->opus_lib = NULL; }
    if (b->lib) dlclose(b->lib);
}

enum {
    TICKS = 141120000, BANK = 19740, STREAMS = 8, DEPTH = 8, QUEUE = 128,
    SAMPLES = 48000 * 3, MAX_AU = 4194304, MAX_OPUS = 4096, OPUS_MAX_FRAME = 5760, MAX_PCM = 65536,
};

typedef struct { float l, r; int64_t stamp, arrived_lo, arrived_hi; } Pair;

typedef struct {
    uint8_t *data;
    size_t len;
    int64_t pts, arrived, rx_lo, rx_hi;
    unsigned kind;
} Unit;

typedef struct {
    uint32_t w, h;
    int64_t pts;
    int fd;
    unsigned pitch;
} Frame;

typedef struct {
    pthread_mutex_t lock;
    pthread_cond_t wake;
    bool enabled, running, pcm_arrived_valid;
    uint64_t generation, received, decoded, decoded_audio;
    int64_t origin, pcm_arrived_lo, pcm_arrived_hi;
    unsigned ready, head, count, cursor;
    size_t bytes;
    Unit queue[QUEUE];
    Frame frames[DEPTH], shown;
    Pair *sound; // guarded by lock, lazily allocated
} Channel;

#define CHANNEL_INIT { .lock = PTHREAD_MUTEX_INITIALIZER, .wake = PTHREAD_COND_INITIALIZER }
static Channel channels[STREAMS] = {
    CHANNEL_INIT, CHANNEL_INIT, CHANNEL_INIT, CHANNEL_INIT,
    CHANNEL_INIT, CHANNEL_INIT, CHANNEL_INIT, CHANNEL_INIT,
};
static void lock(Channel *c) { pthread_mutex_lock(&c->lock); }
static void unlock(Channel *c) { pthread_mutex_unlock(&c->lock); }
static void wait_input(Channel *c) { pthread_cond_wait(&c->wake, &c->lock); }
static void wake(Channel *c) { pthread_cond_signal(&c->wake); }

// Only the serial worker touches the codec, timestamps and parameter sets.
typedef struct { uint8_t *p; size_t n; } Set;
typedef struct {
    Set sets[2];
    int64_t base, source, abase, audio_next, prev_audio_lo, prev_audio_hi;
    uint32_t asource;
    unsigned kind, width, height;
    bool started, has_prev_audio;
    Backend backend;
    IsoAacDec *aac;
} Video;

static bool dimensions(unsigned w, unsigned h) {
    return w >= 16 && h >= 16 && w <= 4096 && h <= 4096 && !((w | h) & 1);
}

// Bound the coded size before opening a decoder. Read only the prefix of
// the SPS needed for an 8-bit 4:2:0 surface; the codec validates the rest.
typedef struct {
    const uint8_t *p, *end;
    unsigned zeros, byte, left;
    bool bad;
} Bits;

static unsigned bits(Bits *b, unsigned n) {
    unsigned v = 0;
    while (n--) {
        if (!b->left) {
            if (b->p < b->end && b->zeros >= 2 && *b->p == 3) {
                ++b->p;
                b->zeros = 0;
            }
            if (b->p == b->end) { b->bad = true; return 0; }
            b->byte = *b->p++;
            b->zeros = b->byte ? 0 : b->zeros + 1;
            b->left = 8;
        }
        v = (v << 1) | ((b->byte >> --b->left) & 1);
    }
    return v;
}

static unsigned ue(Bits *b) {
    unsigned z = 0;
    while (!bits(b, 1)) {
        if (b->bad || ++z > 23) { b->bad = true; return 0; }
    }
    return (1u << z) - 1 + bits(b, z);
}

static bool crop(Bits *b, unsigned w, unsigned h, unsigned fields, Video *v) {
    if (!dimensions(w, h)) return false;
    if (bits(b, 1)) {
        unsigned x = ue(b);
        x += ue(b);
        unsigned y = ue(b);
        y += ue(b);
        if (x * 2 >= w || y * 2 * fields >= h) return false;
        w -= x * 2;
        h -= y * 2 * fields;
    }
    if (b->bad || !dimensions(w, h)) return false;
    v->width = w;
    v->height = h;
    return true;
}

static bool avc_size(Video *v, Set s) {
    Bits b = {.p = s.p + 1, .end = s.p + s.n};
    unsigned profile = bits(&b, 8);
    bits(&b, 16);
    if (ue(&b) > 31) return false;
    if (profile == 100 || profile == 110 || profile == 122 || profile == 244) {
        if (ue(&b) != 1 || ue(&b) || ue(&b)) return false;
        bits(&b, 1);
        if (bits(&b, 1)) for (unsigned i = 0; i < 8; ++i) {
            if (!bits(&b, 1)) continue;
            int scale = 8;
            for (unsigned j = 0; scale && j < (i < 6 ? 16u : 64u); ++j) {
                int code = (int)ue(&b);
                if (code > 256) return false;
                scale = (scale + (code & 1 ? (code + 1) / 2 : -code / 2) + 256) % 256;
            }
        }
    } else if (profile != 66 && profile != 77 && profile != 88) return false;
    if (ue(&b) > 12) return false;
    unsigned poc = ue(&b);
    if (poc == 0) {
        if (ue(&b) > 12) return false;
    } else if (poc == 1) {
        bits(&b, 1);
        ue(&b);
        ue(&b);
        unsigned count = ue(&b);
        if (count > 255) return false;
        while (count--) ue(&b);
    } else if (poc != 2) return false;
    if (ue(&b) > 16) return false;
    bits(&b, 1);
    unsigned w = (ue(&b) + 1) * 16;
    unsigned h = (ue(&b) + 1) * 16;
    unsigned fields = 2 - bits(&b, 1);
    if (fields == 2) bits(&b, 1);
    bits(&b, 1);
    return crop(&b, w, h * fields, fields, v);
}

static void release_frame(Frame f) {
    if (f.w) close(f.fd);
}

static Frame retain_frame(Frame f) {
    if (f.w && (f.fd = fcntl(f.fd, F_DUPFD_CLOEXEC, 0)) < 0) return (Frame){0};
    return f;
}

// Capture aliases have their own lifetime in surfaces.c. Ingress imports
// use the external registry directly; retire the bank after the last lease
// so a rebuilt input list can start again at surface generation 1.
static pthread_mutex_t leases = PTHREAD_MUTEX_INITIALIZER;
static unsigned bound_frames;

bool iso_surface_unbind(uint64_t token) {
    if (token >> 48 != BANK) return iso_unbind(token);
    pthread_mutex_lock(&leases);
    bool ok = bound_frames && !blood_dmabuf_unbind(token);
    if (ok && !--bound_frames) blood_dmabuf_free_bank(BANK);
    pthread_mutex_unlock(&leases);
    return ok;
}

static bool bind_frame(Frame f, uint64_t token) {
    BloodDmaImport im = {
        .width = f.w, .height = f.h, .fourcc = BLOOD_DRM_NV12, .count = 2, .sync_fd = -1,
        .planes = {{f.fd, 0, f.pitch, 0, 0}, {f.fd, f.pitch * f.h, f.pitch, 0, 0}}
    };
    pthread_mutex_lock(&leases);
    bool ok = !blood_dmabuf_import_dmabuf(token, &im);
    if (ok) ++bound_frames;
    pthread_mutex_unlock(&leases);
    return ok;
}

static void publish(Channel *c, uint64_t epoch, Frame frame) {
    lock(c);
    if (c->enabled && c->generation == epoch) {
        unsigned k = c->cursor++ % DEPTH;
        Frame old = c->frames[k];
        c->frames[k] = frame;
        ++c->decoded;
        frame = old;
    }
    unlock(c);
    release_frame(frame);
}

// The frame selected for display can outlive its ring position. Bind only
// a short-lived registry lease. Cover can run concurrently with the bind.
static uint64_t acquire(Channel *c, int64_t due, uint64_t token) {
    if (due <= 0) return 0;
    lock(c);
    uint64_t epoch = c->generation;
    Frame pick = {0}, old = {0};
    if (c->shown.w && c->shown.pts <= due && due - c->shown.pts < TICKS / 2) pick = c->shown;
    for (unsigned i = 0; i < DEPTH; ++i) {
        Frame f = c->frames[i];
        if (f.w && f.pts > pick.pts && f.pts <= due && due - f.pts < TICKS / 2) pick = f;
    }
    if (pick.pts != c->shown.pts) {
        old = c->shown;
        c->shown = retain_frame(pick);
    }
    Frame lease = retain_frame(pick);
    unlock(c);
    release_frame(old);
    if (!lease.w) return 0;
    bool bound = bind_frame(lease, token);
    release_frame(lease);
    if (!bound) return 0;
    lock(c);
    bool current = c->enabled && c->generation == epoch;
    unlock(c);
    if (!current) { iso_surface_unbind(token); return 0; }
    return ((uint64_t)pick.w << 32) | pick.h;
}

static int64_t presentation(Video *v, Unit u, bool is_srt) {
    if (u.pts < 0 || u.pts >= INT64_C(8589934592)) return u.arrived;
    int64_t at = v->base + (u.pts - v->source) * 1568;
    if (is_srt) {
        // SRT keeps one shared A/V anchor while srt_io holds compressed video
        // (up to 500 ms) when a PES batches multiple ADTS frames.
        if (u.kind == 3) {
            if (!v->base || at < u.arrived || at > u.arrived + ((int64_t)TICKS * 3) / 5) {
                v->source = u.pts;
                v->base = at = u.arrived + ((int64_t)TICKS * 2) / 25; // +80 ms
            }
            return at;
        }
        if (!v->base || at < u.arrived - TICKS / 2 || at > u.arrived + TICKS / 6) {
            v->source = u.pts;
            v->base = at = u.arrived + TICKS / 20;
        }
        return at;
    }
    if (!v->base || at < u.arrived - TICKS / 2 || at > u.arrived + TICKS / 12) {
        v->source = u.pts;
        v->base = at = u.arrived + TICKS / 20;
    }
    return at;
}

static void close_codec(Video *v) {
    Backend *b = &v->backend;
    if (b->decoder) {
        (*b->decoder)->uninitialize(b->decoder);
        b->destroy(b->decoder);
        b->decoder = NULL;
    }
    v->started = false;
}

static bool submit(Channel *c, Video *v, const uint8_t *data, size_t n,
                   int64_t at, uint64_t epoch, bool key) {
    Backend *b = &v->backend;
    if (!b->decoder) {
        if (!key || b->create(&b->decoder) || !b->decoder) return false;
        DecodeParams params = {.layer = 255, .stream = {sizeof params.stream, 0}};
        if ((*b->decoder)->initialize(b->decoder, &params)) return false;
    }
    Decoder *dec = b->decoder;
    uint8_t *planes[3] = {0};
    BufferInfo out = {.input = (uint64_t)at};
    int status = (*dec)->no_delay(dec, data, (int)n, planes, &out);
    if (status & ~1) return false; // Never publish concealed pictures.
    if (!out.ready) return true;
    if (!dimensions(out.w, out.h) || out.format != I420 ||
        (unsigned)out.w != v->width || (unsigned)out.h != v->height ||
        !planes[0] || !planes[1] || !planes[2] ||
        out.stride[0] < out.w || out.stride[1] < out.w / 2 ||
        out.stride[0] > 65536 || out.stride[1] > 65536) return false;

    unsigned pitch = (v->width + 63) & ~63u;
    size_t len = (size_t)pitch * v->height * 3 / 2;
    int fd = memfd_create("ingress", MFD_CLOEXEC | MFD_ALLOW_SEALING);
    if (fd < 0) return false;
    if (ftruncate(fd, len)) { close(fd); return false; }
    uint8_t *dst = mmap(NULL, len, PROT_WRITE, MAP_SHARED, fd, 0);
    if (dst == MAP_FAILED) { close(fd); return false; }
    for (unsigned y = 0; y < v->height; ++y)
        memcpy(dst + y * pitch, planes[0] + y * out.stride[0], v->width);
    for (unsigned y = 0; y < v->height / 2; ++y) {
        uint8_t *uv = dst + (v->height + y) * pitch;
        for (unsigned x = 0; x < v->width / 2; ++x) {
            uv[2*x] = planes[1][y * out.stride[1] + x];
            uv[2*x+1] = planes[2][y * out.stride[1] + x];
        }
    }
    munmap(dst, len);
    if (fcntl(fd, F_ADD_SEALS, F_SEAL_GROW | F_SEAL_SHRINK | F_SEAL_WRITE | F_SEAL_SEAL) < 0) {
        close(fd);
        return false;
    }
    if (out.output && out.output <= INT64_MAX) at = (int64_t)out.output;
    publish(c, epoch, (Frame){v->width, v->height, at, fd, pitch});
    return true;
}

static void reset_video(Video *v) {
    close_codec(v);
    for (unsigned i = 0; i < 2; ++i) {
        free(v->sets[i].p);
        v->sets[i] = (Set){0};
    }
    v->kind = 0;
}

static size_t prefix(const uint8_t *p, size_t n, size_t i) {
    for (; i + 3 <= n; ++i) if (!p[i] && !p[i+1] && p[i+2] == 1) return i;
    return n;
}

// Compact only slices into the AU copy. A parameter change closes the
// reference chain; start the new decoder with one complete Annex-B key AU.
static float clean_sample(float x) {
    return (x == x && x >= -16.0f && x <= 16.0f) ? x : 0.0f;
}

static uint64_t load_u64_be(const uint8_t *p) {
    uint64_t v = 0;
    for (unsigned k = 0; k < 8; ++k) v = (v << 8) | (uint64_t)p[k];
    return v;
}

static void audio_arrival_span(Video *v, int64_t rx_lo, int64_t rx_hi, int64_t *lo, int64_t *hi) {
    if (rx_lo <= 0 || rx_hi < rx_lo ||
        (v->has_prev_audio && (v->prev_audio_lo <= 0 || v->prev_audio_hi < v->prev_audio_lo))) {
        *lo = -1;
        *hi = -1;
    } else {
        *lo = v->has_prev_audio && v->prev_audio_lo < rx_lo ? v->prev_audio_lo : rx_lo;
        *hi = v->has_prev_audio && v->prev_audio_hi > rx_hi ? v->prev_audio_hi : rx_hi;
    }
    v->prev_audio_lo = rx_lo;
    v->prev_audio_hi = rx_hi;
    v->has_prev_audio = true;
}

// Opus RTP uses an independent 48 kHz 32-bit clock (2940 media ticks/sample).
static void decode_opus(Channel *c, Video *v, Unit u, uint64_t epoch) {
    Backend *b = &v->backend;
    if (!b->opus_lib || u.len > MAX_OPUS) return;
    if (!b->opus) {
        int err = 0;
        b->opus = b->opus_create(48000, 2, &err);
        if (!b->opus) return;
    }
    float pcm[OPUS_MAX_FRAME * 2];
    int frames = b->opus_decode(b->opus, u.data, (int)u.len, pcm, OPUS_MAX_FRAME, 0);
    if (frames <= 0 || frames > OPUS_MAX_FRAME) return;
    int64_t at = u.arrived + TICKS / 20;
    if (u.pts >= 0 && u.pts <= INT64_C(0xffffffff)) {
        uint32_t ts = (uint32_t)u.pts;
        int32_t delta = (int32_t)(ts - v->asource);
        int64_t cand = v->abase + (int64_t)delta * 2940;
        if (!v->abase || cand < u.arrived - TICKS / 2 || cand > u.arrived + TICKS / 12) {
            v->asource = ts;
            v->abase = cand = u.arrived + TICKS / 20;
        }
        at = cand;
    }
    int64_t a_lo, a_hi;
    audio_arrival_span(v, u.rx_lo, u.rx_hi, &a_lo, &a_hi);
    lock(c);
    if (c->enabled && c->generation == epoch) {
        if (!c->sound) c->sound = calloc(SAMPLES, sizeof(Pair));
        if (c->sound) {
            int64_t pos = (at - c->origin) / 2940;
            for (int j = 0; j < frames; ++j, ++pos) {
                if (pos >= 0) {
                    c->sound[pos % SAMPLES] = (Pair){
                        clean_sample(pcm[2 * j]),
                        clean_sample(pcm[2 * j + 1]),
                        pos + 1, a_lo, a_hi
                    };
                }
            }
            ++c->decoded_audio;
        }
    }
    unlock(c);
}

typedef struct { Channel *c; int64_t *next_pos; } PcmCtx;

static void publish_pcm_f32(void *raw_ctx, int64_t sample_at, const float *lr,
                            size_t frames, int64_t a_lo, int64_t a_hi, uint64_t epoch) {
    if (!frames) return;
    PcmCtx *ctx = raw_ctx;
    Channel *c = ctx->c;
    lock(c);
    if (c->enabled && c->generation == epoch) {
        if (!c->sound) c->sound = calloc(SAMPLES, sizeof(Pair));
        if (c->sound) {
            int64_t target = (sample_at - c->origin) / 2940;
            // Absorb <= 5 ms timestamp quantization (e.g. RTMP 1 ms FLV ticks).
            int64_t pos = (*ctx->next_pos >= 0 && llabs(target - *ctx->next_pos) <= 240) ? *ctx->next_pos : target;
            for (size_t j = 0; j < frames; ++j, ++pos) {
                if (pos >= 0) {
                    float l = lr[2u * j], r = lr[2u * j + 1u];
                    c->sound[pos % SAMPLES] = (Pair){isfinite(l) ? l : 0.0f, isfinite(r) ? r : 0.0f, pos + 1, a_lo, a_hi};
                }
            }
            *ctx->next_pos = pos;
            ++c->decoded_audio;
        }
    }
    unlock(c);
}

static void publish_pcm_s16(Channel *c, int64_t *next_pos, int64_t at,
                            const uint8_t *data, size_t n, int64_t a_lo, int64_t a_hi, uint64_t epoch) {
    if (n < 4u || n > MAX_PCM || (n & 3u) != 0u) return;
    size_t frames = n / 4u;
    lock(c);
    if (c->enabled && c->generation == epoch) {
        if (!c->sound) c->sound = calloc(SAMPLES, sizeof(Pair));
        if (c->sound) {
            int64_t target = (at - c->origin) / 2940;
            int64_t pos = (*next_pos >= 0 && llabs(target - *next_pos) <= 240) ? *next_pos : target;
            for (size_t j = 0; j < frames; ++j, ++pos) {
                if (pos >= 0) {
                    int16_t sl = (int16_t)((uint16_t)data[4u * j] | ((uint16_t)data[4u * j + 1u] << 8));
                    int16_t sr = (int16_t)((uint16_t)data[4u * j + 2u] | ((uint16_t)data[4u * j + 3u] << 8));
                    c->sound[pos % SAMPLES] = (Pair){(float)sl / 32768.0f, (float)sr / 32768.0f, pos + 1, a_lo, a_hi};
                }
            }
            *next_pos = pos;
            ++c->decoded_audio;
        }
    }
    unlock(c);
}

void iso_decode_pcm(uint32_t stream, int64_t pos, float *dst, size_t n) {
    if (stream >= STREAMS || n != 256 || !dst) return;
    Channel *c = &channels[stream];
    lock(c);
    bool valid = false, missing = false;
    int64_t lo = INT64_MAX, hi = INT64_MIN;
    if (c->enabled && c->sound) {
        for (int j = 0; j < 128; ++j, ++pos) {
            if (pos >= 0) {
                Pair f = c->sound[pos % SAMPLES];
                if (f.stamp == pos + 1) {
                    dst[j] = f.l; dst[j + 128] = f.r;
                    if (f.arrived_lo <= 0 || f.arrived_hi < f.arrived_lo) {
                        missing = true;
                    } else {
                        if (f.arrived_lo < lo) lo = f.arrived_lo;
                        if (f.arrived_hi > hi) hi = f.arrived_hi;
                    }
                    valid = true;
                }
            }
        }
    }
    bool ok = valid && !missing;
    c->pcm_arrived_valid = ok;
    c->pcm_arrived_lo = ok ? lo : 0;
    c->pcm_arrived_hi = ok ? hi : 0;
    unlock(c);
}

int64_t iso_decode_pcm_arrived(uint32_t stream, uint8_t *out, size_t n) {
    if (stream >= STREAMS || !out || n < 16) return -1;
    Channel *c = &channels[stream];
    lock(c);
    bool valid = c->enabled && c->pcm_arrived_valid;
    uint64_t lo = (uint64_t)c->pcm_arrived_lo, hi = (uint64_t)c->pcm_arrived_hi;
    unlock(c);
    if (!valid) return 0;
    for (unsigned k = 0; k < 8; ++k) {
        out[7 - k] = (uint8_t)(lo >> (k * 8));
        out[15 - k] = (uint8_t)(hi >> (k * 8));
    }
    return 1;
}

static void decode_unit(Channel *c, Video *v, Unit u, uint64_t epoch) {
    if (u.kind == 8) { decode_opus(c, v, u, epoch); return; }
    int64_t at = presentation(v, u, c == &channels[0]);
    if (u.kind == 3) {
        PcmCtx pctx = { c, &v->audio_next };
        if (!v->aac) v->aac = iso_aac_dec_new();
        iso_aac_dec_push(v->aac, u.data, u.len, at, u.arrived, u.rx_lo, u.rx_hi, epoch, publish_pcm_f32, &pctx);
        return;
    }
    if (u.kind == 11) {
        int64_t a_lo, a_hi;
        audio_arrival_span(v, u.rx_lo, u.rx_hi, &a_lo, &a_hi);
        publish_pcm_s16(c, &v->audio_next, at, u.data, u.len, a_lo, a_hi, epoch);
        return;
    }
    if (v->aac) {
        PcmCtx pctx = { c, &v->audio_next };
        iso_aac_dec_pump(v->aac, u.arrived, epoch, publish_pcm_f32, &pctx);
    }
    if (v->kind != u.kind) {
        reset_video(v);
        v->kind = u.kind;
    }
    unsigned count = 2;
    uint8_t *p = u.data;
    size_t used = 0;
    bool key = false;
    for (size_t start = prefix(p, u.len, 0); start < u.len;) {
        size_t pos = start + 3;
        start = prefix(p, u.len, pos);
        size_t end = start;
        while (end > pos && !p[end-1]) --end;
        if (end == pos) continue;
        size_t size = end - pos;
        if (p[pos] & 128) return;
        if (size <= 1) continue;
        unsigned type = p[pos] & 31;
        unsigned set = type - 7;
        if (set < count) {
            if (used || size > 65535) return;
            Set *s = &v->sets[set];
            if (s->n == size && !memcmp(s->p, p + pos, size)) continue;
            close_codec(v);
            free(s->p);
            *s = (Set){0};
            s->p = malloc(size);
            if (!s->p) return;
            memcpy(s->p, p + pos, size);
            s->n = size;
            continue;
        }
        if (!type || type > 5) continue;
        bool intra = type == 5;
        if (used && key != intra) return;
        key = intra;
        memmove(p + used, p + pos - 3, size + 3);
        used += size + 3;
    }
    if (!used || (!v->started && !key)) return;
    uint8_t *first = NULL;
    if (!v->started) {
        size_t total = used;
        for (unsigned i = 0; i < count; ++i) {
            if (!v->sets[i].n) return;
            total += 4 + v->sets[i].n;
        }
        if (!avc_size(v, v->sets[0])) return;
        first = malloc(total);
        if (!first) return;
        uint8_t *q = first;
        for (unsigned i = 0; i < count; ++i) {
            memcpy(q, "\0\0\0\1", 4);
            memcpy(q + 4, v->sets[i].p, v->sets[i].n);
            q += 4 + v->sets[i].n;
        }
        memcpy(q, p, used);
        p = first;
        used = total;
    }
    if (submit(c, v, p, used, at, epoch, key)) v->started = true;
    else close_codec(v);
    free(first);
}

// Only a worker opens/probes codecs. A disarm wakes an idle worker to
// destroy its resources. A simultaneous rearm reuses that worker.
static void *worker(void *arg) {
    Channel *c = arg;
    for (;;) {
        Video v = { .audio_next = -1 };
        uint64_t active = 0;
        unsigned ready = open_backend(&v.backend);
        lock(c);
        c->ready = ready;
        while (c->enabled) {
            if (active != c->generation) {
                active = c->generation;
                unlock(c);
                reset_video(&v);
                close_opus(&v.backend);
                iso_aac_dec_reset(v.aac);
                v.audio_next = -1;
                v.base = 0;
                v.abase = 0;
                v.asource = 0;
                v.prev_audio_lo = 0;
                v.prev_audio_hi = 0;
                v.has_prev_audio = false;
                lock(c);
                continue;
            }
            if (!c->count) { wait_input(c); continue; }
            Unit u = c->queue[c->head];
            c->head = (c->head + 1) % QUEUE;
            --c->count;
            c->bytes -= u.len;
            unlock(c);
            decode_unit(c, &v, u, active);
            free(u.data);
            lock(c);
        }
        c->ready = 0;
        unlock(c);
        reset_video(&v);
        iso_aac_dec_free(v.aac);
        v.aac = NULL;
        close_backend(&v.backend);
        lock(c);
        if (!c->enabled) {
            c->running = false;
            unlock(c);
            return 0;
        }
        unlock(c);
    }
}

static bool launch(Channel *c) {
    pthread_attr_t attr;
    if (pthread_attr_init(&attr)) return false;
    pthread_t thread;
    bool ok = !pthread_attr_setdetachstate(&attr, PTHREAD_CREATE_DETACHED) &&
              !pthread_create(&thread, &attr, worker, c);
    pthread_attr_destroy(&attr);
    return ok;
}

static void fence(Channel *c, unsigned op, int64_t stamp, uint64_t token) {
    Frame retired[DEPTH + 1];
    uint8_t *pending[QUEUE];
    lock(c);
    if (op != 0) {
        if (!token || token < c->received) { unlock(c); return; }
        c->received = token;
    }
    ++c->generation;
    if (op == 7) { c->origin = stamp; c->enabled = true; }
    if (op == 5) c->enabled = false;
    unsigned n = c->count;
    for (unsigned i = 0; i < n; ++i) pending[i] = c->queue[(c->head + i) % QUEUE].data;
    c->count = c->head = c->bytes = 0;
    memcpy(retired, c->frames, sizeof c->frames);
    retired[DEPTH] = c->shown;
    c->shown = (Frame){0};
    memset(c->frames, 0, sizeof c->frames);
    if (c->sound) memset(c->sound, 0, SAMPLES * sizeof(Pair));
    c->cursor = 0;
    c->decoded = 0;
    c->decoded_audio = 0;
    if (c->sound) memset(c->sound, 0, (size_t)SAMPLES * sizeof(Pair));
    c->pcm_arrived_valid = false;
    c->pcm_arrived_lo = 0;
    c->pcm_arrived_hi = 0;
    if (c->enabled && !c->running) c->running = launch(c);
    wake(c);
    unlock(c);
    for (unsigned i = 0; i < n; ++i) free(pending[i]);
    for (unsigned i = 0; i <= DEPTH; ++i) release_frame(retired[i]);
}

// Reset, AVC, HEVC, AAC, acquire, disarm, count, arm, Opus, audio count, ready.
// The receive token fences both sides of the copy. Only acquire takes a surface token.
uint64_t iso_decode(uint32_t op, uint32_t stream, int64_t stamp, const uint8_t *data,
                    size_t n, uint64_t token) {
    bool has_rx = (op & 0x100u) != 0u;
    if (has_rx) op &= ~0x100u;
    if (stream >= STREAMS || op > 11) return 0;
    if (has_rx && op != 3 && op != 8 && op != 11) return 0;
    Channel *c = &channels[stream];
    if (op == 0 || op == 5 || op == 7) {
        fence(c, op, stamp, token);
        return 0;
    }
    if (op == 6 || op == 9 || op == 10) {
        lock(c);
        uint64_t count = op == 6 ? c->decoded : (op == 9 ? c->decoded_audio : (uint64_t)c->ready);
        unlock(c);
        if (op == 10 && !count) {
            count = (iso_aac_dec_available() ? (1u << 3) : 0u) | (1u << 11);
        }
        return count;
    }
    if (op == 4) {
        if (token >> 48 != BANK || (uint16_t)(token >> 32) != stream || !(uint32_t)token) return 0;
        return acquire(c, stamp, token);
    }
    int64_t rx_lo = 0, rx_hi = 0;
    if (has_rx) {
        if (!data || n < 16u) return 0;
        uint64_t raw_lo = load_u64_be(data);
        uint64_t raw_hi = load_u64_be(data + 8u);
        data += 16u;
        n -= 16u;
        if (raw_lo > 0 && raw_hi >= raw_lo && raw_hi <= (uint64_t)(INT64_MAX / 2)) {
            rx_lo = (int64_t)raw_lo;
            rx_hi = (int64_t)raw_hi;
        } else {
            rx_lo = -1;
            rx_hi = -1;
        }
    }
    bool is_aac = op == 3 && (stream == 0 || stream >= 4);
    bool is_opus = op == 8 && n <= MAX_OPUS;
    bool is_pcm = op == 11 && stream >= 4 && n <= MAX_PCM && (n & 3u) == 0u;
    if ((op != 1 && !is_aac && !is_opus && !is_pcm) || !data || !n || n > MAX_AU) return 0;
    lock(c);
    uint64_t epoch = c->enabled && c->received == token && (c->ready & (1u << op)) &&
        c->count < QUEUE && n <= MAX_AU - c->bytes ? c->generation : 0;
    unlock(c);
    if (!epoch) return 0;
    uint64_t now = blood_pw_now();
    if (!now || now > INT64_MAX / 2) return 0;
    if (!has_rx) { rx_lo = (int64_t)now; rx_hi = (int64_t)now; }
    uint8_t *copy = malloc(n);
    if (!copy) return 0;
    memcpy(copy, data, n);
    lock(c);
    if (!c->enabled || c->generation != epoch || c->count == QUEUE || n > MAX_AU - c->bytes) {
        unlock(c);
        free(copy);
        return 0;
    }
    c->queue[(c->head + c->count) % QUEUE] = (Unit){copy, n, stamp, (int64_t)now, rx_lo, rx_hi, op};
    ++c->count;
    c->bytes += n;
    wake(c);
    unlock(c);
    return 1;
}
