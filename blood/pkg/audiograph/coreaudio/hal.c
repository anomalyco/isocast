// Trust boundary: the HAL owns its AudioBufferLists only for the duration of
// io(). No Blood pointer escapes a call. Static slots outlive HAL stop/destroy;
// a failed destroy quarantines the slot (and its ring and tap handle) rather
// than recycling callback state.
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

enum { Q = 128, SLOTS = 64, TICKS = 141120000 };
enum { CA_OK = 0, CA_STALE = -1, CA_DEVICE = -2, CA_DISABLED = -3, CA_INVALID = -4, CA_CAPACITY = -5 };
typedef struct { int64_t pts; float pcm[2*Q]; } Block;
typedef struct {
    _Alignas(128) _Atomic uint64_t head;
    _Alignas(128) _Atomic uint64_t tail;
    uint32_t depth; // power of two, fixed before IOProc creation
    Block *data;
} Ring;

// Keep ~170 ms of headroom at every supported rate (64 blocks at 48 kHz,
// 1024 blocks at 768 kHz) without bloating static BSS for unused slots.
static uint32_t ring_depth_for_rate(uint32_t rate) {
    if (rate > 384000) return 1024;
    if (rate > 192000) return 512;
    if (rate > 96000) return 256;
    return 64;
}

static bool blood_ca_ring_push(Ring *r, const Block *b) {
    uint64_t tail = atomic_load_explicit(&r->tail, memory_order_relaxed);
    if (tail - atomic_load_explicit(&r->head, memory_order_acquire) >= r->depth) return false;
    r->data[tail & (r->depth - 1)] = *b;
    atomic_store_explicit(&r->tail, tail + 1, memory_order_release);
    return true;
}

static bool blood_ca_ring_pop(Ring *r, Block *b) {
    uint64_t head = atomic_load_explicit(&r->head, memory_order_relaxed);
    if (head == atomic_load_explicit(&r->tail, memory_order_acquire)) return false;
    *b = r->data[head & (r->depth - 1)];
    atomic_store_explicit(&r->head, head + 1, memory_order_release);
    return true;
}

typedef struct {
    Ring ring;
    _Atomic uint64_t xruns, frames;
    _Atomic uint32_t rate;
    const _Atomic int32_t *tap_broken;
    mach_timebase_info_data_t timebase;
    Block partial;
    uint32_t offset, first, second;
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
    if (e->tap_broken && atomic_load_explicit(e->tap_broken, memory_order_acquire) != 0) {
        return noErr;
    }
    const AudioBufferList *list = e->input ? in : out;
    Plane l = channel(list, e->first), r = e->stereo ? channel(list, e->second) : l;
    uint32_t rate = atomic_load_explicit(&e->rate, memory_order_relaxed);
    if (!l.base || !r.base || l.count != r.count || !rate ||
        (e->input && (!stamp || !(stamp->mFlags & kAudioTimeStampHostTimeValid)))) {
        e->offset = 0;
        atomic_fetch_add_explicit(&e->xruns, 1, memory_order_relaxed);
        return noErr;
    }
    uint64_t start = e->input ? ticks(stamp->mHostTime, e->timebase) : 0;
    for (uint32_t j = 0; j < l.count; j++) {
        uint32_t k = e->offset;
        if (e->input) {
            if (!k) e->partial.pts = (int64_t)(start + (uint64_t)j*TICKS/rate);
            e->partial.pcm[k] = l.base[j*l.stride];
            e->partial.pcm[Q+k] = r.base[j*r.stride];
            if (k+1 == Q && !blood_ca_ring_push(&e->ring, &e->partial))
                atomic_fetch_add_explicit(&e->xruns, 1, memory_order_relaxed);
        } else {
            if (!k && !blood_ca_ring_pop(&e->ring, &e->partial)) {
                atomic_fetch_add_explicit(&e->xruns, 1, memory_order_relaxed);
                break; // the whole unfilled tail is already silent
            }
            if (e->stereo) {
                l.base[j*l.stride] = e->partial.pcm[k];
                r.base[j*r.stride] = e->partial.pcm[Q+k];
            } else {
                l.base[j*l.stride] = 0.5f * (e->partial.pcm[k] + e->partial.pcm[Q+k]);
            }
        }
        e->offset = (k+1)%Q;
    }
    atomic_fetch_add_explicit(&e->frames, l.count, memory_order_relaxed);
    return noErr;
}

typedef struct {
    uint32_t channels, rate, transport, input, preferred, hfp, pid, playing, rate_count, device_screen;
    uint32_t rates[16];
    char uid[512], name[512], bundle_id[512], model[256], manufacturer[256], channel_names[1024];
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

static bool text_cap(AudioObjectID id, UInt32 key, UInt32 scope, UInt32 elem, char *dst, size_t cap) {
    AudioObjectPropertyAddress a = {key, scope, elem};
    CFStringRef s = NULL;
    UInt32 n = sizeof(s);
    if (AudioObjectGetPropertyData(id, &a, 0, NULL, &n, &s) || n != sizeof(s) || !s) return false;
    bool ok = CFStringGetCString(s, dst, (CFIndex)cap, kCFStringEncodingUTF8);
    if (!ok && cap > 0) dst[0] = 0;
    CFRelease(s);
    return ok;
}

static uint32_t valid_rate_u32(double r) {
    return (r >= 1.0 && r <= 1000000.0) ? (uint32_t)(r + 0.5) : 0u;
}

static bool text(AudioObjectID id, UInt32 key, char *dst) {
    return text_cap(id, key, kAudioObjectPropertyScopeGlobal, kAudioObjectPropertyElementMain, dst, 512);
}

static void add_rate(Device *d, uint32_t r) {
    if (!r || r > 1000000) return;
    for (uint32_t i = 0; i < d->rate_count; ++i) if (d->rates[i] == r) return;
    if (d->rate_count < 16) d->rates[d->rate_count++] = r;
}

static void fill_rates(AudioObjectID id, Device *d) {
    AudioObjectPropertyAddress a = {kAudioDevicePropertyAvailableNominalSampleRates,
                                    kAudioObjectPropertyScopeGlobal, kAudioObjectPropertyElementMain};
    UInt32 bytes = 0;
    if (!AudioObjectGetPropertyDataSize(id, &a, 0, NULL, &bytes) && bytes && bytes <= 65536) {
        AudioValueRange *ranges = malloc(bytes);
        if (ranges) {
            if (!AudioObjectGetPropertyData(id, &a, 0, NULL, &bytes, ranges)) {
                size_t count = bytes / sizeof(AudioValueRange);
                for (size_t i = 0; i < count; ++i) {
                    if (ranges[i].mMinimum >= 1.0 && ranges[i].mMinimum <= 1000000.0)
                        add_rate(d, (uint32_t)(ranges[i].mMinimum + 0.5));
                    if (ranges[i].mMaximum >= 1.0 && ranges[i].mMaximum <= 1000000.0)
                        add_rate(d, (uint32_t)(ranges[i].mMaximum + 0.5));
                }
            }
            free(ranges);
        }
    }
    if (!d->rate_count && d->rate) add_rate(d, d->rate);
    for (uint32_t i = 0; i < d->rate_count; ++i) {
        for (uint32_t j = i + 1; j < d->rate_count; ++j) {
            if (d->rates[j] < d->rates[i]) {
                uint32_t t = d->rates[i]; d->rates[i] = d->rates[j]; d->rates[j] = t;
            }
        }
    }
}

static void fill_channel_names(AudioObjectID id, Device *d) {
    uint32_t limit = d->channels < 32 ? d->channels : 32;
    char names[32][64];
    bool any = false;
    for (uint32_t ch = 0; ch < limit; ++ch) {
        names[ch][0] = 0;
        if (text_cap(id, kAudioObjectPropertyElementName, kAudioObjectPropertyScopeInput, ch + 1, names[ch], sizeof(names[ch]))) {
            for (const char *p = names[ch]; *p; ++p) {
                if (*p != ' ' && *p != '\t' && *p != '\r' && *p != '\n') { any = true; break; }
            }
        }
    }
    if (!any) return;
    size_t pos = 0;
    for (uint32_t ch = 0; ch < limit; ++ch) {
        if (ch && pos + 1 < sizeof(d->channel_names)) d->channel_names[pos++] = '\n';
        const char *s = names[ch];
        while (*s == ' ' || *s == '\t') ++s;
        size_t len = strlen(s);
        while (len && (s[len - 1] == ' ' || s[len - 1] == '\t' || s[len - 1] == '\r' || s[len - 1] == '\n')) --len;
        for (size_t k = 0; k < len && pos + 1 < sizeof(d->channel_names); ++k) {
            d->channel_names[pos++] = (s[k] == '\n' || s[k] == '\r') ? ' ' : s[k];
        }
    }
    d->channel_names[pos] = 0;
}

static bool describe_ex(AudioObjectID id, bool input, Device *d, bool require_float,
                        bool include_meta, bool has_preferred, AudioObjectID preferred_id,
                        AudioObjectID *first_stream_out, uint32_t *stream_rate_out) {
    const UInt32 global = kAudioObjectPropertyScopeGlobal;
    const UInt32 scope = input ? kAudioDevicePropertyScopeInput : kAudioDevicePropertyScopeOutput;
    if (first_stream_out) *first_stream_out = kAudioObjectUnknown;
    if (stream_rate_out) *stream_rate_out = 0;
    size_t n;
    AudioObjectID *streams = ids(id, kAudioDevicePropertyStreams, scope, &n);
    uint64_t channels = 0;
    AudioObjectID first_stream = kAudioObjectUnknown;
    uint32_t stream_rate = 0;
    for (size_t j = 0; j < n; j++) {
        AudioStreamBasicDescription f;
        if (!get(streams[j], kAudioStreamPropertyVirtualFormat, global, &f, sizeof(f)) ||
            (require_float && (f.mFormatID != kAudioFormatLinearPCM || f.mBitsPerChannel != 32 ||
             !(f.mFormatFlags & kAudioFormatFlagIsFloat) || (f.mFormatFlags & kAudioFormatFlagIsBigEndian) ||
             f.mBytesPerFrame != 4*((f.mFormatFlags & kAudioFormatFlagIsNonInterleaved) ? 1 : f.mChannelsPerFrame)))) {
            free(streams); return false;
        }
        if (j == 0) {
            first_stream = streams[0];
            stream_rate = valid_rate_u32(f.mSampleRate);
        }
        channels += f.mChannelsPerFrame;
    }
    free(streams);
    double rate = 0;
    if (!channels || channels > UINT32_MAX ||
        !get(id, kAudioDevicePropertyNominalSampleRate, global, &rate, sizeof(rate)) ||
        !(rate >= 1 && rate <= 1000000)) return false;
    *d = (Device){.channels = (uint32_t)channels, .rate = (uint32_t)(rate+0.5), .input = input};
    if (first_stream_out) *first_stream_out = first_stream;
    if (stream_rate_out) *stream_rate_out = stream_rate;
    AudioObjectID preferred = preferred_id;
    if (!has_preferred) {
        preferred = kAudioObjectUnknown;
        get(kAudioObjectSystemObject, input ? kAudioHardwarePropertyDefaultInputDevice :
            kAudioHardwarePropertyDefaultOutputDevice, global, &preferred, sizeof(preferred));
    }
    d->preferred = id == preferred;
    get(id, kAudioDevicePropertyTransportType, global, &d->transport, sizeof(d->transport));
    d->hfp = (d->transport == kAudioDeviceTransportTypeBluetooth ||
              d->transport == kAudioDeviceTransportTypeBluetoothLE) && d->rate <= 16000;
    text_cap(id, kAudioDevicePropertyModelUID, global, kAudioObjectPropertyElementMain, d->model, sizeof(d->model));
    if (include_meta) {
        text_cap(id, kAudioObjectPropertyManufacturer, global, kAudioObjectPropertyElementMain, d->manufacturer, sizeof(d->manufacturer));
        fill_rates(id, d);
        if (input) fill_channel_names(id, d);
    }
    return text(id, kAudioDevicePropertyDeviceUID, d->uid) && text(id, kAudioObjectPropertyName, d->name);
}

static bool describe(AudioObjectID id, bool input, Device *d, bool require_float,
                     AudioObjectID *first_stream_out, uint32_t *stream_rate_out) {
    return describe_ex(id, input, d, require_float, true, false, kAudioObjectUnknown, first_stream_out, stream_rate_out);
}

// Compare a tap aggregate's live stream/nominal rates against its own
// post-start baseline so an expected gap between nominal and stream rate
// never triggers a reopen loop (matching Rust tap.rs format_changed).
static uint32_t reported_tap_rate(uint32_t cur_rate, uint32_t open_nominal,
                                  uint32_t live_stream, uint32_t live_nominal) {
    if (live_stream >= 8000 && live_stream <= 768000 && live_stream != cur_rate) {
        return live_stream;
    }
    if (live_nominal >= 8000 && live_nominal <= 768000 &&
        live_nominal != open_nominal && live_nominal != cur_rate) {
        return live_nominal;
    }
    return cur_rate;
}

extern size_t blood_ca_list_apps(Device *dst, size_t capacity, size_t used);
extern int32_t blood_ca_tap_open(const uint8_t *uid, size_t len, bool system, bool strict_self,
                                 const uint8_t *exclude, size_t exclude_len,
                                 AudioObjectID *device, uint32_t *tap_rate_out,
                                 void **tap_handle, const _Atomic int32_t **broken_ptr);
extern void *blood_ca_tap_retain(void *tap_handle);
extern void blood_ca_tap_release(void *tap_handle);
extern bool blood_ca_tap_check_self(void *tap_handle, uint64_t epoch);
extern void blood_ca_tap_close(void *tap_handle);
extern size_t blood_ca_list_muxed(Device *dst, size_t capacity, size_t used);
extern int32_t blood_ca_muxed_open(const uint8_t *uid, size_t len, uint32_t first, uint32_t second,
                                   bool stereo, bool implicit_stereo, void **out_handle);
extern void blood_ca_muxed_close(void *handle);
extern int32_t blood_ca_muxed_read(void *handle, float *dst, int64_t *pts);
extern int32_t blood_ca_muxed_stats(void *handle, uint64_t *xruns, uint64_t *frames, uint32_t *rate);

static _Atomic uint64_t last_list_all = 128;
static _Atomic uint64_t last_list_hw = 128;

uint64_t blood_ca_list_hint(bool include_apps) {
    uint64_t prev = atomic_load_explicit(include_apps ? &last_list_all : &last_list_hw, memory_order_relaxed);
    uint64_t hint = prev < 112 ? 128 : prev + 16;
    return hint > 65536 ? 65536 : hint;
}

uint64_t blood_ca_list_ex(Device *dst, size_t capacity, bool include_apps, bool include_meta) {
    const UInt32 global = kAudioObjectPropertyScopeGlobal;
    AudioObjectID def_in = kAudioObjectUnknown, def_out = kAudioObjectUnknown;
    get(kAudioObjectSystemObject, kAudioHardwarePropertyDefaultInputDevice, global, &def_in, sizeof(def_in));
    get(kAudioObjectSystemObject, kAudioHardwarePropertyDefaultOutputDevice, global, &def_out, sizeof(def_out));
    size_t n, used = 0;
    AudioObjectID *v = ids(kAudioObjectSystemObject, kAudioHardwarePropertyDevices, global, &n);
    for (size_t j = 0; j < n; j++) for (int input = 0; input <= 1; input++) {
        Device d;
        if (!describe_ex(v[j], input, &d, false, include_meta, true, input ? def_in : def_out, NULL, NULL) ||
            !strncmp(d.uid, "isocast.tap.", 12)) continue;
        if (used < capacity) dst[used] = d;
        used++;
    }
    free(v);
    used = blood_ca_list_muxed(dst, capacity, used);
    if (include_apps) used = blood_ca_list_apps(dst, capacity, used);
    if (used <= 65536) {
        atomic_store_explicit(include_apps ? &last_list_all : &last_list_hw, (uint64_t)used, memory_order_relaxed);
    }
    return used;
}

uint64_t blood_ca_list(Device *dst, size_t capacity) {
    return blood_ca_list_ex(dst, capacity, true, true);
}

typedef struct {
    Endpoint endpoint;
    AudioObjectID id, stream_id;
    uint32_t open_nominal_rate;
    uint32_t tap_cached_rate;
    uint64_t tap_rate_checked_at;
    void *tap_handle;
    void *muxed_handle;
    bool is_system_tap;
    uint64_t barrier_epoch;
    AudioDeviceIOProcID proc;
    uint32_t generation;
    _Atomic uint64_t tag;
} Slot;

static os_unfair_lock control = OS_UNFAIR_LOCK_INIT;
static _Atomic uint32_t system_tap_count = 0;
static _Atomic uint64_t system_tap_epoch = 0;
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

int32_t blood_ca_open(const uint8_t *uid, size_t len, uint32_t first, uint32_t second,
                      bool stereo, bool implicit_stereo, bool input, const uint8_t *exclude,
                      size_t exclude_len, uint64_t *handle) {
    *handle = 0;
    if (len > 511) return CA_INVALID;
    bool system_strict = input && len == 14 && !memcmp(uid, "system-strict:", 14);
    bool system = system_strict || (input && len == 7 && !memcmp(uid, "system:", 7));
    bool strict_tap = system && (system_strict || exclude_len > 0);
    bool app = input && len > 4 && !memcmp(uid, "app:", 4);
    if (exclude_len > 0 && !system) return CA_INVALID;
    AudioObjectID id = kAudioObjectUnknown;
    AudioObjectID stream_id = kAudioObjectUnknown;
    uint32_t stream_rate = 0, tap_rate = 0, open_nominal = 0, rate = 0;
    void *tap_handle = NULL;
    const _Atomic int32_t *tap_broken = NULL;
    Device d = {0};
    if (system || app) {
        int32_t rc = blood_ca_tap_open(uid, len, system, system_strict, exclude, exclude_len,
                                       &id, &tap_rate, &tap_handle, &tap_broken);
        if (rc != CA_OK) return rc;
        if (!id || !describe(id, true, &d, true, &stream_id, &stream_rate)) {
            blood_ca_tap_close(tap_handle);
            return strict_tap ? CA_DISABLED : CA_DEVICE;
        }
        open_nominal = d.rate;
        // Prefer the aggregate input stream's virtual format, then the tap's
        // own format, before the aggregate's pre-start nominal sample rate.
        rate = stream_rate ? stream_rate : (tap_rate ? tap_rate : d.rate);
    } else {
        size_t n;
        AudioObjectID *v = ids(kAudioObjectSystemObject, kAudioHardwarePropertyDevices, kAudioObjectPropertyScopeGlobal, &n);
        for (size_t i = 0; i < n; i++) {
            if (describe(v[i], input, &d, true, NULL, NULL) &&
                (len ? (strlen(d.uid) == len && !memcmp(uid, d.uid, len)) : d.preferred)) { id = v[i]; break; }
        }
        free(v);
        if (!id) {
            if (input && len > 0) {
                void *muxed = NULL;
                int32_t mrc = blood_ca_muxed_open(uid, len, first, second, stereo, implicit_stereo, &muxed);
                if (mrc != CA_OK) return mrc;
                uint64_t mh = 0;
                os_unfair_lock_lock(&control);
                for (uint32_t i = 0; i < SLOTS; i++) {
                    Slot *s = &slots[i];
                    if (s->proc || s->muxed_handle || s->generation == INT32_MAX) continue;
                    memset(&s->endpoint, 0, sizeof(s->endpoint));
                    s->endpoint.input = true;
                    s->endpoint.stereo = stereo;
                    s->id = kAudioObjectUnknown;
                    s->stream_id = kAudioObjectUnknown;
                    s->open_nominal_rate = 48000;
                    s->tap_handle = NULL;
                    s->is_system_tap = false;
                    s->barrier_epoch = 0;
                    s->muxed_handle = muxed;
                    mh = ((uint64_t)++s->generation << 32) | (i + 1);
                    atomic_store(&s->tag, mh);
                    break;
                }
                os_unfair_lock_unlock(&control);
                if (!mh) {
                    blood_ca_muxed_close(muxed);
                    return CA_CAPACITY;
                }
                *handle = mh;
                return CA_OK;
            }
            return CA_DEVICE;
        }
        open_nominal = d.rate;
        rate = d.rate;
    }
    if (rate < 8000 || rate > 768000 || first >= d.channels ||
        (stereo && (second >= d.channels || second == first))) {
        blood_ca_tap_close(tap_handle);
        return CA_INVALID;
    }
    uint32_t depth = ring_depth_for_rate(rate);
    Block *ring_data = calloc(depth, sizeof(Block));
    if (!ring_data) {
        blood_ca_tap_close(tap_handle);
        return CA_CAPACITY;
    }
    uint64_t h = 0;
    int32_t rc = CA_CAPACITY;
    bool quarantined = false;
    os_unfair_lock_lock(&control);
    for (uint32_t i = 0; i < SLOTS; i++) {
        Slot *s = &slots[i];
        if (s->proc || s->muxed_handle || s->generation == INT32_MAX) continue;
        s->id = id;
        s->stream_id = stream_id;
        s->open_nominal_rate = open_nominal;
        s->tap_cached_rate = 0;
        s->tap_rate_checked_at = 0;
        s->tap_handle = tap_handle;
        s->is_system_tap = false;
        s->barrier_epoch = 0;
        Endpoint *e = &s->endpoint;
        memset(e, 0, sizeof(*e));
        e->ring.depth = depth;
        e->ring.data = ring_data;
        e->input = input; e->stereo = stereo; e->first = first; e->second = stereo ? second : first;
        atomic_init(&e->rate, rate);
        e->hfp = d.hfp; e->tap_broken = tap_broken;
        if (mach_timebase_info(&e->timebase) ||
            AudioDeviceCreateIOProcID(id, io, e, &s->proc)) {
            s->tap_handle = NULL;
            e->tap_broken = NULL;
            e->ring.data = NULL;
            rc = strict_tap ? CA_DISABLED : CA_DEVICE;
            break;
        }
        if (AudioDeviceStart(id, s->proc)) {
            if (!AudioDeviceDestroyIOProcID(id, s->proc)) {
                s->proc = NULL;
                s->tap_handle = NULL;
                e->tap_broken = NULL;
                e->ring.data = NULL;
            } else {
                quarantined = true;
            }
            rc = strict_tap ? CA_DISABLED : CA_DEVICE;
            break;
        }
        if (tap_handle) {
            // Record the started aggregate's own baseline rates before handing
            // the handle out so tap auto-start settling cannot look like drift.
            double nr = 0;
            if (get(id, kAudioDevicePropertyNominalSampleRate, kAudioObjectPropertyScopeGlobal, &nr, sizeof(nr))) {
                uint32_t nv = valid_rate_u32(nr);
                if (nv >= 8000 && nv <= 768000) s->open_nominal_rate = nv;
            }
            AudioStreamBasicDescription sf;
            if (stream_id != kAudioObjectUnknown &&
                get(stream_id, kAudioStreamPropertyVirtualFormat, kAudioObjectPropertyScopeGlobal, &sf, sizeof(sf))) {
                uint32_t sv = valid_rate_u32(sf.mSampleRate);
                if (sv >= 8000 && sv <= 768000) atomic_store_explicit(&e->rate, sv, memory_order_relaxed);
            }
            s->tap_cached_rate = atomic_load_explicit(&e->rate, memory_order_relaxed);
            uint64_t now_t = ticks(mach_absolute_time(), e->timebase);
            s->tap_rate_checked_at = now_t ? now_t : 1;
        }
        if (system && tap_handle) {
            s->is_system_tap = true;
            atomic_fetch_add_explicit(&system_tap_count, 1, memory_order_acq_rel);
            atomic_fetch_add_explicit(&system_tap_epoch, 1, memory_order_acq_rel);
        } else if (!input) {
            /* A newly opened output may register a new CoreAudio process object;
             * advance the epoch so active system taps re-verify asynchronously. */
            atomic_fetch_add_explicit(&system_tap_epoch, 1, memory_order_acq_rel);
        }
        ring_data = NULL;
        h = ((uint64_t)++s->generation << 32) | (i+1);
        atomic_store(&s->tag, h);
        rc = CA_OK;
        break;
    }
    os_unfair_lock_unlock(&control);
    if (!h) {
        if (!quarantined) {
            free(ring_data);
            blood_ca_tap_close(tap_handle);
        }
        return rc;
    }
    *handle = h;
    return CA_OK;
}

void blood_ca_close(uint64_t h) {
    uint32_t i = (uint32_t)h;
    if (!i || i > SLOTS || (h & BUSY)) return;
    void *tap_handle = NULL;
    void *muxed_handle = NULL;
    Block *ring_data = NULL;
    os_unfair_lock_lock(&control);
    Slot *s = &slots[i-1];
    for (;;) {
        uint64_t expect = h;
        if (atomic_compare_exchange_strong(&s->tag, &expect, 0)) {
            if (s->muxed_handle) {
                muxed_handle = s->muxed_handle;
                s->muxed_handle = NULL;
                s->open_nominal_rate = 0;
            } else {
                AudioDeviceStop(s->id, s->proc);
                if (s->is_system_tap) {
                    s->is_system_tap = false;
                    atomic_fetch_sub_explicit(&system_tap_count, 1, memory_order_acq_rel);
                    atomic_fetch_add_explicit(&system_tap_epoch, 1, memory_order_acq_rel);
                }
                if (!AudioDeviceDestroyIOProcID(s->id, s->proc)) {
                    s->proc = NULL;
                    s->stream_id = kAudioObjectUnknown;
                    s->open_nominal_rate = 0;
                    s->endpoint.tap_broken = NULL;
                    ring_data = s->endpoint.ring.data;
                    s->endpoint.ring.data = NULL;
                    s->endpoint.ring.depth = 0;
                    tap_handle = s->tap_handle;
                    s->tap_handle = NULL;
                }
            }
            break;
        }
        if (expect != (h|BUSY)) break;
        sched_yield();
    }
    os_unfair_lock_unlock(&control);
    free(ring_data);
    if (tap_handle) blood_ca_tap_close(tap_handle);
    if (muxed_handle) blood_ca_muxed_close(muxed_handle);
}

int32_t blood_ca_read(uint64_t h, float *dst, size_t n, int64_t *pts) {
    if (n != 2*Q) return CA_STALE;
    Slot *s = claim(h);
    if (!s) return CA_STALE;
    int32_t rc;
    if (s->muxed_handle) {
        rc = blood_ca_muxed_read(s->muxed_handle, dst, pts);
        if (rc <= 0) { memset(dst, 0, 2 * Q * sizeof(float)); *pts = 0; }
    } else {
        int32_t broken = s->endpoint.tap_broken ? atomic_load_explicit(s->endpoint.tap_broken, memory_order_acquire) : 0;
        Block b;
        rc = broken ? broken : (s->endpoint.input ? blood_ca_ring_pop(&s->endpoint.ring, &b) : CA_STALE);
        if (rc > 0) { memcpy(dst, b.pcm, sizeof(b.pcm)); *pts = b.pts; }
        else { memset(dst, 0, sizeof(b.pcm)); *pts = 0; }
    }
    atomic_store(&s->tag, h);
    return rc;
}

int32_t blood_ca_write(uint64_t h, const float *src, size_t n) {
    if (n != 2*Q) return CA_STALE;
    Slot *s = claim(h);
    if (!s) return CA_STALE;
    if (s->endpoint.input) { atomic_store(&s->tag, h); return CA_STALE; }
    Block b = {0};
    bool nonzero = false;
    for (size_t j = 0; j < n; j++) {
        float x = src[j];
        float y = x >= -1 && x <= 1 ? x : (x > 1 ? 1 : (x < -1 ? -1 : 0));
        b.pcm[j] = y;
        if (y != 0.0f) nonzero = true;
    }
    if (nonzero && atomic_load_explicit(&system_tap_count, memory_order_acquire) > 0) {
        uint64_t cur_epoch = atomic_load_explicit(&system_tap_epoch, memory_order_acquire);
        if (s->barrier_epoch != cur_epoch) {
            /* trylock avoids deadlocking with blood_ca_close holding control while
             * waiting for this slot's BUSY bit to clear. */
            if (!os_unfair_lock_trylock(&control)) { atomic_store(&s->tag, h); return 0; }
            void *taps[SLOTS];
            size_t ntaps = 0;
            uint64_t snap_epoch = atomic_load_explicit(&system_tap_epoch, memory_order_acquire);
            for (uint32_t i = 0; i < SLOTS; i++) {
                if (slots[i].is_system_tap && slots[i].tap_handle) {
                    taps[ntaps++] = blood_ca_tap_retain(slots[i].tap_handle);
                }
            }
            os_unfair_lock_unlock(&control);
            bool ok = true;
            for (size_t k = 0; k < ntaps; k++) {
                if (!blood_ca_tap_check_self(taps[k], snap_epoch)) ok = false;
                blood_ca_tap_release(taps[k]);
            }
            if (!ok || atomic_load_explicit(&system_tap_epoch, memory_order_acquire) != snap_epoch) {
                atomic_store(&s->tag, h);
                return 0;
            }
            s->barrier_epoch = snap_epoch;
        }
    }
    int32_t rc = blood_ca_ring_push(&s->endpoint.ring, &b);
    atomic_store(&s->tag, h);
    return rc;
}

int32_t blood_ca_stats(uint64_t h, uint64_t *xruns, uint64_t *frames, uint32_t *rate, bool *hfp) {
    Slot *s = claim(h);
    if (!s) return CA_STALE;
    if (s->muxed_handle) {
        int32_t mrc = blood_ca_muxed_stats(s->muxed_handle, xruns, frames, rate);
        *hfp = false;
        atomic_store(&s->tag, h);
        return mrc;
    }
    int32_t broken = s->endpoint.tap_broken ? atomic_load_explicit(s->endpoint.tap_broken, memory_order_acquire) : 0;
    *xruns = atomic_load(&s->endpoint.xruns); *frames = atomic_load(&s->endpoint.frames);
    uint32_t cur = atomic_load_explicit(&s->endpoint.rate, memory_order_relaxed);
    if (!broken && s->tap_handle) {
        uint64_t now_t = ticks(mach_absolute_time(), s->endpoint.timebase);
        if (s->tap_rate_checked_at == 0 || now_t < s->tap_rate_checked_at ||
            now_t - s->tap_rate_checked_at >= (uint64_t)(TICKS / 2)) {
            uint32_t live_stream = 0, live_nominal = 0;
            AudioStreamBasicDescription sf;
            if (s->stream_id != kAudioObjectUnknown &&
                get(s->stream_id, kAudioStreamPropertyVirtualFormat, kAudioObjectPropertyScopeGlobal, &sf, sizeof(sf))) {
                live_stream = valid_rate_u32(sf.mSampleRate);
            }
            double nr = 0;
            if (get(s->id, kAudioDevicePropertyNominalSampleRate, kAudioObjectPropertyScopeGlobal, &nr, sizeof(nr))) {
                live_nominal = valid_rate_u32(nr);
            }
            cur = reported_tap_rate(cur, s->open_nominal_rate, live_stream, live_nominal);
            s->tap_cached_rate = cur;
            s->tap_rate_checked_at = now_t ? now_t : 1;
        } else if (s->tap_cached_rate != 0) {
            cur = s->tap_cached_rate;
        }
    }
    *rate = cur; *hfp = s->endpoint.hfp;
    atomic_store(&s->tag, h);
    return broken ? broken : 1;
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
// interleaved four-channel input and non-consecutive reversed channels (4, 2).
typedef struct { Endpoint e; _Atomic bool stop; } Exercise;
static void *produce(void *arg) {
    Exercise *x = arg;
    float samples[4*Q/2];
    AudioBufferList in = {.mNumberBuffers=1, .mBuffers={{4, sizeof(samples), samples}}};
    for (uint32_t n = 0; n < 10000; n++) {
        while (atomic_load(&x->e.ring.tail)-atomic_load(&x->e.ring.head) >= x->e.ring.depth) {
            if (atomic_load(&x->stop)) return NULL;
            sched_yield();
        }
        for (int k = 0; k < Q; k += Q/2) {
            AudioTimeStamp ts = {.mHostTime=(uint64_t)n*10000000+k, .mFlags=kAudioTimeStampHostTimeValid};
            for (int j = 0; j < Q/2; j++) {
                float v = (float)(n*Q+k+j);
                samples[4*j] = 999.0f;
                samples[4*j+1] = -v;
                samples[4*j+2] = -999.0f;
                samples[4*j+3] = v;
            }
            io(0, NULL, &in, &ts, NULL, NULL, &x->e);
        }
    }
    return NULL;
}

uint32_t blood_ca_ring_test(void) {
    if (ring_depth_for_rate(48000) != 64 || ring_depth_for_rate(96000) != 64 ||
        ring_depth_for_rate(192000) != 256 || ring_depth_for_rate(384000) != 512 ||
        ring_depth_for_rate(768000) != 1024) return 0;
    // Tap rate baseline comparison (S6): ignore stable gap between nominal and stream rate.
    if (reported_tap_rate(96000, 48000, 96000, 48000) != 96000) return 0;
    if (reported_tap_rate(96000, 48000, 96000, 96000) != 96000) return 0;
    if (reported_tap_rate(96000, 48000, 44100, 48000) != 44100) return 0;
    if (reported_tap_rate(96000, 48000, 96000, 44100) != 44100) return 0;
    if (reported_tap_rate(48000, 48000, 0, 0) != 48000) return 0;

    const uint32_t depth = 64;
    Block *buf = calloc(depth, sizeof(Block));
    if (!buf) return 0;
    Exercise x = {0};
    Endpoint *e = &x.e;
    e->ring.depth = depth;
    e->ring.data = buf;
    float samples[Q*2];
    AudioBufferList out = {.mNumberBuffers=1, .mBuffers={{2, sizeof(samples), samples}}};
    e->stereo = true; e->first = 0; e->second = 1;
    atomic_init(&e->rate, 48000);
    memset(samples, 1, sizeof(samples));
    io(0, NULL, NULL, NULL, &out, NULL, e);
    uint32_t result = 0;
    if (atomic_load(&e->xruns) != 1) goto out_free;
    for (int i = 0; i < Q*2; i++) if (samples[i] != 0) goto out_free;
    Block b = {0};
    b.pcm[0] = 0.25f; b.pcm[Q] = -0.5f;
    for (uint32_t i = 0; i < depth; i++) if (!blood_ca_ring_push(&e->ring, &b)) goto out_free;
    if (blood_ca_ring_push(&e->ring, &b)) goto out_free;
    e->input = true; e->timebase = (mach_timebase_info_data_t){1,1};
    AudioTimeStamp stamp = {.mFlags=kAudioTimeStampHostTimeValid};
    io(0, NULL, &out, &stamp, NULL, NULL, e);
    if (atomic_load(&e->xruns) != 2) goto out_free;
    e->input = false;
    for (uint32_t i = 0; i < depth; i++) io(0, NULL, NULL, NULL, &out, NULL, e);
    if (samples[0] != 0.25f || samples[1] != -0.5f || blood_ca_ring_pop(&e->ring, &b)) goto out_free;
    // Fail-closed broken tap drops audio immediately without pushing to the ring.
    _Atomic int32_t broken = CA_DISABLED;
    e->input = true; e->tap_broken = &broken;
    io(0, NULL, &out, &stamp, NULL, NULL, e);
    if (blood_ca_ring_pop(&e->ring, &b)) goto out_free;
    e->tap_broken = NULL;
    // Non-consecutive reversed channels: [4, 2] -> 0-based first=3, second=1.
    e->input = true; e->first = 3; e->second = 1; e->stereo = true;
    pthread_t thread;
    if (pthread_create(&thread, NULL, produce, &x)) goto out_free;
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
    result = atomic_load(&e->xruns) == 2 ? n : 0;
out_free:
    free(buf);
    return result;
}
