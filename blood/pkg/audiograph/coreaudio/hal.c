// Trust boundary: the HAL owns its AudioBufferLists only for the duration of
// io(). No Blood pointer escapes a call. Static slots outlive HAL stop/destroy;
// a failed destroy quarantines the slot rather than recycling callback state.
#include <CoreAudio/CoreAudio.h>
#include <CoreAudio/AudioHardwareTapping.h>
#include <unistd.h>
#include <CoreFoundation/CoreFoundation.h>
#include <mach/mach.h>
#include <mach/mach_time.h>
#include <mach/thread_policy.h>
#include <os/lock.h>
#include <pthread.h>
#include <pthread/qos.h>
#include <sched.h>
#include <stdatomic.h>
#include <stdbool.h>
#include <stdint.h>
#include <stdlib.h>
#include <string.h>

enum { Q = 128, DEPTH = 64, SLOTS = 64, TICKS = 141120000 };
typedef struct { int64_t pts; float pcm[2*Q]; } Block;
typedef struct {
    _Alignas(128) _Atomic uint64_t head;
    _Alignas(128) _Atomic uint64_t tail;
    Block data[DEPTH];
} Ring;

static bool blood_ca_ring_push(Ring *r, const Block *b) {
    uint64_t tail = atomic_load_explicit(&r->tail, memory_order_relaxed);
    if (tail - atomic_load_explicit(&r->head, memory_order_acquire) == DEPTH) return false;
    r->data[tail % DEPTH] = *b;
    atomic_store_explicit(&r->tail, tail + 1, memory_order_release);
    return true;
}

static bool blood_ca_ring_pop(Ring *r, Block *b) {
    uint64_t head = atomic_load_explicit(&r->head, memory_order_relaxed);
    if (head == atomic_load_explicit(&r->tail, memory_order_acquire)) return false;
    *b = r->data[head % DEPTH];
    atomic_store_explicit(&r->head, head + 1, memory_order_release);
    return true;
}

typedef struct {
    Ring ring;
    _Atomic uint64_t xruns, frames;
    mach_timebase_info_data_t timebase;
    Block partial;
    uint32_t offset, rate, first;
    bool input, stereo, hfp;
} Endpoint;

static uint64_t ticks(uint64_t host, mach_timebase_info_data_t tb) {
    return (__uint128_t)host * tb.numer * TICKS / ((uint64_t)tb.denom * 1000000000);
}

// Resolve discrete channels across planar, interleaved and multi-stream devices.
typedef struct { float *base; uint32_t stride, count; } Plane;
static Plane channel(const AudioBufferList *list, uint32_t n) {
    for (uint32_t i = 0; list && i < list->mNumberBuffers; i++) {
        const AudioBuffer *b = &list->mBuffers[i];
        if (n < b->mNumberChannels) {
            uint32_t frames = b->mDataByteSize / sizeof(float) / b->mNumberChannels;
            if (frames && b->mData) return (Plane){(float *)b->mData+n, b->mNumberChannels, frames};
            break;
        }
        n -= b->mNumberChannels;
    }
    return (Plane){0};
}

// No calls to HAL, runtime, allocator, locks, or time services here.
static OSStatus io(AudioObjectID device, const AudioTimeStamp *now, const AudioBufferList *in,
                   const AudioTimeStamp *stamp, AudioBufferList *out, const AudioTimeStamp *play, void *ctx) {
    (void)device; (void)now; (void)play;
    Endpoint *e = ctx;
    for (uint32_t i = 0; out && i < out->mNumberBuffers; i++) {
        if (out->mBuffers[i].mData) memset(out->mBuffers[i].mData, 0, out->mBuffers[i].mDataByteSize);
    }
    const AudioBufferList *list = e->input ? in : out;
    Plane l = channel(list, e->first), r = e->stereo ? channel(list, e->first+1) : l;
    if (!l.base || !r.base || l.count != r.count ||
        (e->input && (!stamp || !(stamp->mFlags & kAudioTimeStampHostTimeValid)))) {
        e->offset = 0;
        atomic_fetch_add_explicit(&e->xruns, 1, memory_order_relaxed);
        return noErr;
    }
    uint64_t start = e->input ? ticks(stamp->mHostTime, e->timebase) : 0;
    for (uint32_t j = 0; j < l.count; j++) {
        uint32_t k = e->offset;
        if (e->input) {
            if (!k) e->partial.pts = (int64_t)(start + (uint64_t)j*TICKS/e->rate);
            e->partial.pcm[k] = l.base[j*l.stride];
            e->partial.pcm[Q+k] = r.base[j*r.stride];
            if (k+1 == Q && !blood_ca_ring_push(&e->ring, &e->partial))
                atomic_fetch_add_explicit(&e->xruns, 1, memory_order_relaxed);
        } else {
            if (!k && !blood_ca_ring_pop(&e->ring, &e->partial)) {
                atomic_fetch_add_explicit(&e->xruns, 1, memory_order_relaxed);
                break; // the whole unfilled tail is already silent
            }
            l.base[j*l.stride] = e->partial.pcm[k];
            if (e->stereo) r.base[j*r.stride] = e->partial.pcm[Q+k];
        }
        e->offset = (k+1)%Q;
    }
    atomic_fetch_add_explicit(&e->frames, l.count, memory_order_relaxed);
    return noErr;
}

typedef struct {
    uint32_t channels, rate, transport, input, preferred, hfp, pid, playing;
    char uid[512], name[512];
} Device;

static bool get(AudioObjectID id, UInt32 key, UInt32 scope, void *dst, UInt32 size) {
    AudioObjectPropertyAddress a = {key, scope, kAudioObjectPropertyElementMain};
    UInt32 n = size;
    return !AudioObjectGetPropertyData(id, &a, 0, NULL, &n, dst) && n == size;
}

static AudioObjectID *ids(AudioObjectID id, UInt32 key, UInt32 scope, size_t *count) {
    AudioObjectPropertyAddress a = {key, scope, kAudioObjectPropertyElementMain};
    UInt32 bytes = 0;
    *count = 0;
    if (AudioObjectGetPropertyDataSize(id, &a, 0, NULL, &bytes) || !bytes || bytes > 1048576) return NULL;
    AudioObjectID *v = malloc(bytes);
    if (!v || AudioObjectGetPropertyData(id, &a, 0, NULL, &bytes, v)) { free(v); return NULL; }
    *count = bytes / sizeof(*v);
    return v;
}

static bool text(AudioObjectID id, UInt32 key, char *dst) {
    CFStringRef s = NULL;
    if (!get(id, key, kAudioObjectPropertyScopeGlobal, &s, sizeof(s)) || !s) return false;
    bool ok = CFStringGetCString(s, dst, 512, kCFStringEncodingUTF8);
    CFRelease(s);
    return ok;
}

static bool describe(AudioObjectID id, bool input, Device *d, bool require_float) {
    const UInt32 global = kAudioObjectPropertyScopeGlobal;
    const UInt32 scope = input ? kAudioDevicePropertyScopeInput : kAudioDevicePropertyScopeOutput;
    size_t n;
    AudioObjectID *streams = ids(id, kAudioDevicePropertyStreams, scope, &n);
    uint64_t channels = 0;
    for (size_t j = 0; j < n; j++) {
        AudioStreamBasicDescription f;
        if (!get(streams[j], kAudioStreamPropertyVirtualFormat, global, &f, sizeof(f)) ||
            (require_float && (f.mFormatID != kAudioFormatLinearPCM || f.mBitsPerChannel != 32 ||
             !(f.mFormatFlags & kAudioFormatFlagIsFloat) || (f.mFormatFlags & kAudioFormatFlagIsBigEndian) ||
             f.mBytesPerFrame != 4*((f.mFormatFlags & kAudioFormatFlagIsNonInterleaved) ? 1 : f.mChannelsPerFrame)))) {
            free(streams); return false;
        }
        channels += f.mChannelsPerFrame;
    }
    free(streams);
    double rate = 0;
    if (!channels || channels > UINT32_MAX ||
        !get(id, kAudioDevicePropertyNominalSampleRate, global, &rate, sizeof(rate)) ||
        !(rate >= 1 && rate <= 1000000)) return false;
    *d = (Device){.channels = (uint32_t)channels, .rate = (uint32_t)(rate+0.5), .input = input};
    AudioObjectID preferred = kAudioObjectUnknown;
    get(kAudioObjectSystemObject, input ? kAudioHardwarePropertyDefaultInputDevice :
        kAudioHardwarePropertyDefaultOutputDevice, global, &preferred, sizeof(preferred));
    d->preferred = id == preferred;
    get(id, kAudioDevicePropertyTransportType, global, &d->transport, sizeof(d->transport));
    d->hfp = (d->transport == kAudioDeviceTransportTypeBluetooth ||
              d->transport == kAudioDeviceTransportTypeBluetoothLE) && d->rate <= 16000;
    return text(id, kAudioDevicePropertyDeviceUID, d->uid) && text(id, kAudioObjectPropertyName, d->name);
}

extern AudioObjectID blood_ca_tap_device(const AudioObjectID *, size_t, bool, AudioObjectID *);

static bool process(AudioObjectID id, pid_t *pid, char *bundle) {
    return get(id, kAudioProcessPropertyPID, kAudioObjectPropertyScopeGlobal, pid, sizeof(*pid)) &&
           *pid > 0 && text(id, kAudioProcessPropertyBundleID, bundle) && bundle[0];
}

static AudioObjectID open_tap(const uint8_t *uid, size_t len, bool system, AudioObjectID *tap) {
    size_t count, n = 0;
    AudioObjectID *ids_ = ids(kAudioObjectSystemObject, kAudioHardwarePropertyProcessObjectList,
                              kAudioObjectPropertyScopeGlobal, &count);
    for (size_t i = 0; i < count; ++i) {
        char bundle[512];
        pid_t pid;
        if (system) {
            if (!get(ids_[i], kAudioProcessPropertyPID, kAudioObjectPropertyScopeGlobal, &pid, sizeof(pid)) ||
                pid != getpid()) continue;
        } else if (!process(ids_[i], &pid, bundle) || pid == getpid() ||
                   strlen(bundle) != len-4 || memcmp(bundle, uid+4, len-4)) continue;
        ids_[n++] = ids_[i];
    }
    AudioObjectID device = blood_ca_tap_device(ids_, n, system, tap);
    free(ids_);
    return device;
}

extern void blood_ca_destroy_tap(AudioObjectID device, AudioObjectID tap);

uint64_t blood_ca_list(Device *dst, size_t capacity) {
    size_t n, used = 0;
    AudioObjectID *v = ids(kAudioObjectSystemObject, kAudioHardwarePropertyDevices, kAudioObjectPropertyScopeGlobal, &n);
    for (size_t j = 0; j < n; j++) for (int input = 0; input <= 1; input++) {
        Device d;
        if (!describe(v[j], input, &d, false) || !strncmp(d.uid, "isocast.tap.", 12)) continue;
        if (used < capacity) dst[used] = d;
        used++;
    }
    free(v);
    v = ids(kAudioObjectSystemObject, kAudioHardwarePropertyProcessObjectList, kAudioObjectPropertyScopeGlobal, &n);
    for (size_t i = 0; i < n; ++i) {
        Device d = {.input = 1, .channels = 2, .rate = 48000};
        pid_t pid;
        if (!process(v[i], &pid, d.name) || pid == getpid() || strlen(d.name) >= sizeof(d.uid)-4) continue;
        d.pid = (uint32_t)pid;
        get(v[i], kAudioProcessPropertyIsRunningOutput, kAudioObjectPropertyScopeGlobal,
            &d.playing, sizeof(d.playing));
        memcpy(d.uid, "app:", 4);
        memcpy(d.uid+4, d.name, strlen(d.name));
        if (used < capacity) dst[used] = d;
        ++used;
    }
    free(v);
    return used;
}

typedef struct {
    Endpoint endpoint;
    AudioObjectID id, tap;
    AudioDeviceIOProcID proc;
    uint32_t generation;
    _Atomic uint64_t tag;
} Slot;

static os_unfair_lock control = OS_UNFAIR_LOCK_INIT;
static Slot slots[SLOTS];
static const uint64_t BUSY = UINT64_C(1) << 63;

// Reader/writer access never takes the control lock. An exclusive nonblocking
// claim also protects against a stale handle racing close and slot reuse.
static Slot *claim(uint64_t h) {
    uint32_t i = (uint32_t)h;
    if (!i || i > SLOTS || (h & BUSY)) return NULL;
    Slot *s = &slots[i-1];
    uint64_t want = h;
    return atomic_compare_exchange_strong(&s->tag, &want, h|BUSY) ? s : NULL;
}

uint64_t blood_ca_open(const uint8_t *uid, size_t len, uint32_t first, bool stereo, bool input) {
    if (len > 511) return 0;
    size_t n;
    AudioObjectID *v = ids(kAudioObjectSystemObject, kAudioHardwarePropertyDevices, kAudioObjectPropertyScopeGlobal, &n);
    AudioObjectID id = kAudioObjectUnknown;
    Device d;
    for (size_t i = 0; i < n; i++) {
        if (describe(v[i], input, &d, true) &&
            (len ? (strlen(d.uid) == len && !memcmp(uid, d.uid, len)) : d.preferred)) { id = v[i]; break; }
    }
    free(v);
    AudioObjectID tap = 0;
    bool system = len == 7 && !memcmp(uid, "system:", 7);
    if (input && (system || (len > 4 && !memcmp(uid, "app:", 4)))) {
        id = open_tap(uid, len, system, &tap);
        if (!id || !describe(id, true, &d, true)) { blood_ca_destroy_tap(id, tap); return 0; }
    }
    if (!id || first >= d.channels || (stereo && d.channels-first < 2)) { blood_ca_destroy_tap(id, tap); return 0; }
    uint64_t h = 0;
    os_unfair_lock_lock(&control);
    for (uint32_t i = 0; i < SLOTS; i++) {
        Slot *s = &slots[i];
        if (s->proc || s->generation == INT32_MAX) continue;
        s->id = id;
        s->tap = tap;
        Endpoint *e = &s->endpoint;
        memset(e, 0, sizeof(*e));
        e->input = input; e->stereo = stereo; e->first = first; e->rate = d.rate; e->hfp = d.hfp;
        if (mach_timebase_info(&e->timebase) ||
            AudioDeviceCreateIOProcID(id, io, e, &s->proc)) break;
        if (AudioDeviceStart(id, s->proc)) {
            if (!AudioDeviceDestroyIOProcID(id, s->proc)) s->proc = NULL;
            break;
        }
        h = ((uint64_t)++s->generation << 32) | (i+1);
        atomic_store(&s->tag, h);
        break;
    }
    os_unfair_lock_unlock(&control);
    if (!h) blood_ca_destroy_tap(id, tap);
    return h;
}

void blood_ca_close(uint64_t h) {
    uint32_t i = (uint32_t)h;
    if (!i || i > SLOTS || (h & BUSY)) return;
    os_unfair_lock_lock(&control);
    Slot *s = &slots[i-1];
    for (;;) {
        uint64_t expect = h;
        if (atomic_compare_exchange_strong(&s->tag, &expect, 0)) {
            AudioDeviceStop(s->id, s->proc);
            if (!AudioDeviceDestroyIOProcID(s->id, s->proc)) {
                s->proc = NULL;
                blood_ca_destroy_tap(s->id, s->tap);
                s->tap = 0;
            }
            break;
        }
        if (expect != (h|BUSY)) break;
        sched_yield();
    }
    os_unfair_lock_unlock(&control);
}

int32_t blood_ca_read(uint64_t h, float *dst, size_t n, int64_t *pts) {
    if (n != 2*Q) return -1;
    Slot *s = claim(h);
    if (!s) return -1;
    Block b;
    int32_t rc = s->endpoint.input ? blood_ca_ring_pop(&s->endpoint.ring, &b) : -1;
    if (rc > 0) { memcpy(dst, b.pcm, sizeof(b.pcm)); *pts = b.pts; }
    else { memset(dst, 0, sizeof(b.pcm)); *pts = 0; }
    atomic_store(&s->tag, h);
    return rc;
}

int32_t blood_ca_write(uint64_t h, const float *src, size_t n) {
    if (n != 2*Q) return -1;
    Slot *s = claim(h);
    if (!s) return -1;
    Block b = {0};
    for (size_t j = 0; j < n; j++) {
        float x = src[j];
        b.pcm[j] = x >= -1 && x <= 1 ? x : (x > 1 ? 1 : (x < -1 ? -1 : 0));
    }
    int32_t rc = s->endpoint.input ? -1 : blood_ca_ring_push(&s->endpoint.ring, &b);
    atomic_store(&s->tag, h);
    return rc;
}

bool blood_ca_stats(uint64_t h, uint64_t *xruns, uint64_t *frames, uint32_t *rate, bool *hfp) {
    Slot *s = claim(h);
    if (!s) return false;
    *xruns = atomic_load(&s->endpoint.xruns); *frames = atomic_load(&s->endpoint.frames);
    *rate = s->endpoint.rate; *hfp = s->endpoint.hfp;
    atomic_store(&s->tag, h);
    return true;
}

bool blood_ca_realtime(uint32_t period, uint32_t computation, uint32_t constraint) {
    mach_timebase_info_data_t tb;
    if (!computation || computation > constraint || constraint > period || mach_timebase_info(&tb)) return false;
    uint64_t p = (uint64_t)period*tb.denom/tb.numer;
    uint64_t c = (uint64_t)computation*tb.denom/tb.numer;
    uint64_t k = (uint64_t)constraint*tb.denom/tb.numer;
    if (c && p <= UINT32_MAX) {
        thread_time_constraint_policy_data_t policy = {(uint32_t)p, (uint32_t)c, (uint32_t)k, 1};
        if (!thread_policy_set(pthread_mach_thread_np(pthread_self()), THREAD_TIME_CONSTRAINT_POLICY,
                               (thread_policy_t)&policy, THREAD_TIME_CONSTRAINT_POLICY_COUNT)) return true;
    }
    pthread_set_qos_class_self_np(QOS_CLASS_USER_INTERACTIVE, 0);
    return false;
}

uint64_t blood_ca_now(void) {
    mach_timebase_info_data_t tb;
    return mach_timebase_info(&tb) ? 0 : ticks(mach_absolute_time(), tb);
}

bool blood_ca_wait(uint64_t deadline) {
    mach_timebase_info_data_t tb;
    if (mach_timebase_info(&tb)) return false;
    uint64_t div = (uint64_t)tb.numer*TICKS;
    __uint128_t t = ((__uint128_t)deadline*tb.denom*1000000000 + div-1)/div;
    return t <= UINT64_MAX && !mach_wait_until((uint64_t)t);
}

// Foreign producer exercises the actual IOProc with two half-Q callbacks,
// interleaved three-channel input and the second/third channels selected.
typedef struct { Endpoint e; _Atomic bool stop; } Exercise;
static void *produce(void *arg) {
    Exercise *x = arg;
    float samples[3*Q/2];
    AudioBufferList in = {.mNumberBuffers=1, .mBuffers={{3, sizeof(samples), samples}}};
    for (uint32_t n = 0; n < 10000; n++) {
        while (atomic_load(&x->e.ring.tail)-atomic_load(&x->e.ring.head) == DEPTH) {
            if (atomic_load(&x->stop)) return NULL;
            sched_yield();
        }
        for (int k = 0; k < Q; k += Q/2) {
            AudioTimeStamp ts = {.mHostTime=(uint64_t)n*10000000+k, .mFlags=kAudioTimeStampHostTimeValid};
            for (int j = 0; j < Q/2; j++) {
                samples[3*j] = 0;
                samples[3*j+1] = (float)(n*Q+k+j);
                samples[3*j+2] = -samples[3*j+1];
            }
            io(0, NULL, &in, &ts, NULL, NULL, &x->e);
        }
    }
    return NULL;
}

uint32_t blood_ca_ring_test(void) {
    Exercise x = {0};
    Endpoint *e = &x.e;
    float samples[Q*2];
    AudioBufferList out = {.mNumberBuffers=1, .mBuffers={{2, sizeof(samples), samples}}};
    e->stereo = true;
    memset(samples, 1, sizeof(samples));
    io(0, NULL, NULL, NULL, &out, NULL, e);
    if (atomic_load(&e->xruns) != 1) return 0;
    for (int i = 0; i < Q*2; i++) if (samples[i] != 0) return 0;
    Block b = {0};
    b.pcm[0] = 0.25f; b.pcm[Q] = -0.5f;
    for (int i = 0; i < DEPTH; i++) if (!blood_ca_ring_push(&e->ring, &b)) return 0;
    if (blood_ca_ring_push(&e->ring, &b)) return 0;
    e->input = true; e->rate = 48000; e->timebase = (mach_timebase_info_data_t){1,1};
    AudioTimeStamp stamp = {.mFlags=kAudioTimeStampHostTimeValid};
    io(0, NULL, &out, &stamp, NULL, NULL, e);
    if (atomic_load(&e->xruns) != 2) return 0;
    e->input = false;
    for (int i = 0; i < DEPTH; i++) io(0, NULL, NULL, NULL, &out, NULL, e);
    if (samples[0] != 0.25f || samples[1] != -0.5f || blood_ca_ring_pop(&e->ring, &b)) return 0;
    e->input = true; e->first = 1;
    pthread_t thread;
    if (pthread_create(&thread, NULL, produce, &x)) return 0;
    uint32_t n = 0;
    uint64_t until = blood_ca_now()+10*TICKS;
    while (n < 10000 && blood_ca_now() < until) {
        if (!blood_ca_ring_pop(&e->ring, &b)) { sched_yield(); continue; }
        if (b.pts != (int64_t)n*1411200) break;
        for (int j = 0; j < Q; j++) {
            float expected = (float)(n*Q+j);
            if (b.pcm[j] != expected || b.pcm[Q+j] != -expected) goto done;
        }
        n++;
    }
done:
    atomic_store(&x.stop, true);
    pthread_join(thread, NULL);
    return atomic_load(&e->xruns) == 2 ? n : 0;
}
