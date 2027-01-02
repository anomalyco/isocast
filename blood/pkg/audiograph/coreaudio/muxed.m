// Audio capture for USB-connected iPhone and iPad screens (AVMediaTypeMuxed)
// via AVCaptureAudioDataOutput, matching crates/isocast-platform-macos/src/
// {devices.rs,audio.rs}. These devices do not appear in CoreAudio HAL, list no
// audio formats (defaulting to stereo 48 kHz), and require both Microphone and
// Camera authorization.
#import <AVFoundation/AVFoundation.h>
#import <CoreAudio/CoreAudio.h>
#import <CoreMedia/CoreMedia.h>
#import <CoreMediaIO/CMIOHardwareObject.h>
#import <CoreMediaIO/CMIOHardwareSystem.h>
#import <Foundation/Foundation.h>
#include <math.h>
#include <os/lock.h>
#include <stdatomic.h>
#include <stdbool.h>
#include <stdint.h>
#include <stdlib.h>
#include <string.h>
#include <time.h>

enum {
    MUX_Q = 128,
    MUX_RING_DEPTH = 128, /* ~341 ms at 48 kHz, power of two */
    MUX_TICKS = 141120000,
    MUX_DEFAULT_CHANNELS = 2,
    MUX_SAMPLE_RATE = 48000,
    MUX_MAX_ABL_BYTES = 65536,
};
enum {
    CA_OK = 0,
    CA_STALE = -1,
    CA_DEVICE = -2,
    CA_DISABLED = -3,
    CA_INVALID = -4,
    CA_CAPACITY = -5,
};

/* Must match hal.c, tap.m, and audiograph.coreaudio.Row identically. */
typedef struct {
    uint32_t channels, rate, transport, input, preferred, hfp, pid, playing, rate_count, device_screen;
    uint32_t rates[16];
    char uid[512], name[512], bundle_id[512], model[256], manufacturer[256], channel_names[1024];
} Device;

typedef struct {
    int64_t pts;
    float pcm[2 * MUX_Q];
} MuxBlock;

typedef struct {
    _Alignas(128) _Atomic uint64_t head;
    _Alignas(128) _Atomic uint64_t tail;
    MuxBlock data[MUX_RING_DEPTH];
} MuxRing;

static bool mux_ring_push(MuxRing *r, const MuxBlock *b) {
    uint64_t tail = atomic_load_explicit(&r->tail, memory_order_relaxed);
    if (tail - atomic_load_explicit(&r->head, memory_order_acquire) >= MUX_RING_DEPTH) return false;
    r->data[tail & (MUX_RING_DEPTH - 1)] = *b;
    atomic_store_explicit(&r->tail, tail + 1, memory_order_release);
    return true;
}

static bool mux_ring_pop(MuxRing *r, MuxBlock *b) {
    uint64_t head = atomic_load_explicit(&r->head, memory_order_relaxed);
    if (head == atomic_load_explicit(&r->tail, memory_order_acquire)) return false;
    *b = r->data[head & (MUX_RING_DEPTH - 1)];
    atomic_store_explicit(&r->head, head + 1, memory_order_release);
    return true;
}

static void copy_utf8(char *dst, size_t cap, NSString *s) {
    if (!cap) return;
    dst[0] = '\0';
    if (!s) return;
    const char *u = s.UTF8String;
    if (!u) return;
    size_t n = strnlen(u, cap - 1);
    memcpy(dst, u, n);
    dst[n] = '\0';
}

/* Match Rust devices.rs::DEVICE_WAIT: USB iPhone and iPad screens appear
 * asynchronously right after opting into screen capture devices. */
static const uint64_t MUX_DEVICE_WAIT_NS = UINT64_C(3000000000);

/* Opt in to USB-connected iPhone and iPad screen capture devices, matching
 * QuickTime, avf.m, and Rust devices.rs::allow_device_screens_at. */
static uint64_t allow_device_screens_at_ns(void) {
    static dispatch_once_t once;
    static uint64_t allowed_ns = 0;
    dispatch_once(&once, ^{
        CMIOObjectPropertyAddress addr = {
            kCMIOHardwarePropertyAllowScreenCaptureDevices,
            kCMIOObjectPropertyScopeGlobal,
            kCMIOObjectPropertyElementMain,
        };
        uint32_t allow = 1;
        CMIOObjectSetPropertyData(kCMIOObjectSystemObject, &addr, 0, NULL, sizeof(allow), &allow);
        allowed_ns = clock_gettime_nsec_np(CLOCK_UPTIME_RAW);
    });
    return allowed_ns;
}

static uint64_t muxed_wait_remaining_ns(uint64_t allowed_ns, uint64_t now_ns) {
    if (now_ns <= allowed_ns) return MUX_DEVICE_WAIT_NS;
    uint64_t elapsed = now_ns - allowed_ns;
    return elapsed < MUX_DEVICE_WAIT_NS ? (MUX_DEVICE_WAIT_NS - elapsed) : 0;
}

bool blood_ca_muxed_warming(void) {
    uint64_t allowed = allow_device_screens_at_ns();
    return muxed_wait_remaining_ns(allowed, clock_gettime_nsec_np(CLOCK_UPTIME_RAW)) > 0;
}

static NSArray<AVCaptureDevice *> *muxed_devices(void) {
    (void)allow_device_screens_at_ns();
    NSArray<AVCaptureDeviceType> *types = @[
        AVCaptureDeviceTypeBuiltInWideAngleCamera,
        AVCaptureDeviceTypeExternal,
        AVCaptureDeviceTypeContinuityCamera,
        AVCaptureDeviceTypeDeskViewCamera,
    ];
    NSArray<AVCaptureDevice *> *all = [AVCaptureDeviceDiscoverySession
        discoverySessionWithDeviceTypes:types
        mediaType:nil
        position:AVCaptureDevicePositionUnspecified].devices;
    NSMutableArray<AVCaptureDevice *> *out = [NSMutableArray array];
    for (AVCaptureDevice *d in all) {
        if ([d hasMediaType:AVMediaTypeMuxed]) [out addObject:d];
    }
    return out;
}

static uint32_t default_channels(uint32_t most, bool is_screen) {
    if (most > 0) return most;
    return is_screen ? MUX_DEFAULT_CHANNELS : 1u;
}

static bool muxed_permission_ok(AVAuthorizationStatus audio_st, AVAuthorizationStatus video_st) {
    return audio_st == AVAuthorizationStatusAuthorized &&
           video_st == AVAuthorizationStatusAuthorized;
}

static void add_sorted_rate(uint32_t rates[16], uint32_t *count, uint32_t r) {
    if (!r || r > 1000000u) return;
    for (uint32_t i = 0; i < *count; ++i) {
        if (rates[i] == r) return;
    }
    if (*count >= 16u) return;
    uint32_t pos = *count;
    while (pos > 0 && rates[pos - 1] > r) {
        rates[pos] = rates[pos - 1];
        --pos;
    }
    rates[pos] = r;
    ++(*count);
}

static uint32_t inspect_muxed_formats(AVCaptureDevice *dev, uint32_t rates[16], uint32_t *rate_count) {
    uint32_t most = 0;
    *rate_count = 0;
    for (AVCaptureDeviceFormat *fmt in dev.formats) {
        CMFormatDescriptionRef desc = fmt.formatDescription;
        if (!desc) continue;
        const AudioStreamBasicDescription *asbd = CMAudioFormatDescriptionGetStreamBasicDescription(desc);
        if (!asbd) continue;
        if (isfinite(asbd->mSampleRate) && asbd->mSampleRate >= 1.0 && asbd->mSampleRate <= 1000000.0) {
            add_sorted_rate(rates, rate_count, (uint32_t)(asbd->mSampleRate + 0.5));
        }
        if (asbd->mChannelsPerFrame > most) most = asbd->mChannelsPerFrame;
    }
    if (most == 0 && *rate_count == 0) {
        add_sorted_rate(rates, rate_count, MUX_SAMPLE_RATE);
    }
    return default_channels(most, true);
}

static NSDictionary<NSString *, id> *muxed_pcm_settings(uint32_t channels) {
    return @{
        AVFormatIDKey: @(kAudioFormatLinearPCM),
        AVSampleRateKey: @((double)MUX_SAMPLE_RATE),
        AVNumberOfChannelsKey: @(channels),
        AVLinearPCMBitDepthKey: @(32),
        AVLinearPCMIsFloatKey: @YES,
        AVLinearPCMIsBigEndianKey: @NO,
        AVLinearPCMIsNonInterleaved: @NO,
    };
}

static bool cmtime_to_host_ticks(CMTime t, CMClockRef clock, int64_t *out_ticks) {
    if (!CMTIME_IS_NUMERIC(t) || t.timescale <= 0) return false;
    if (clock) {
        CMClockRef host = CMClockGetHostTimeClock();
        if (host && clock != host) {
            t = CMSyncConvertTime(t, clock, host);
            if (!CMTIME_IS_NUMERIC(t) || t.timescale <= 0) return false;
        }
    }
    if (t.value < 0) return false;
    __int128 scaled = ((__int128)t.value * (__int128)MUX_TICKS) / (__int128)t.timescale;
    if (scaled < 0 || scaled > (__int128)INT64_MAX) return false;
    *out_ticks = (int64_t)scaled;
    return true;
}

static float decode_pcm_sample(const uint8_t *p, bool is_float, uint32_t bits, bool big_endian) {
    if (is_float) {
        uint32_t u = big_endian
            ? (((uint32_t)p[0] << 24) | ((uint32_t)p[1] << 16) | ((uint32_t)p[2] << 8) | (uint32_t)p[3])
            : (((uint32_t)p[3] << 24) | ((uint32_t)p[2] << 16) | ((uint32_t)p[1] << 8) | (uint32_t)p[0]);
        float f = 0.0f;
        memcpy(&f, &u, sizeof(f));
        return isfinite(f) ? f : 0.0f;
    }
    if (bits == 16u) {
        uint16_t u = big_endian
            ? (uint16_t)(((uint16_t)p[0] << 8) | (uint16_t)p[1])
            : (uint16_t)(((uint16_t)p[1] << 8) | (uint16_t)p[0]);
        int16_t s = 0;
        memcpy(&s, &u, sizeof(s));
        return (float)s / 32768.0f;
    }
    uint32_t u = big_endian
        ? (((uint32_t)p[0] << 24) | ((uint32_t)p[1] << 16) | ((uint32_t)p[2] << 8) | (uint32_t)p[3])
        : (((uint32_t)p[3] << 24) | ((uint32_t)p[2] << 16) | ((uint32_t)p[1] << 8) | (uint32_t)p[0]);
    int32_t s = 0;
    memcpy(&s, &u, sizeof(s));
    return (float)((double)s / 2147483648.0);
}

static uint8_t kMuxQueueKey;

@interface BloodCaMuxed : NSObject <AVCaptureAudioDataOutputSampleBufferDelegate> {
@public
    MuxRing *ring;
    MuxBlock partial;
    uint32_t offset;
    uint32_t first;
    uint32_t second;
    bool stereo;
    bool implicit_stereo;
    _Atomic uint64_t xruns;
    _Atomic uint64_t frames;
    _Atomic int32_t broken;
    _Atomic bool ready;
    _Atomic bool closed;
    os_unfair_lock clock_lock;
    CMClockRef clock;
}
@property (nonatomic, strong) AVCaptureSession *session;
@property (nonatomic, strong) AVCaptureAudioDataOutput *output;
@property (nonatomic, strong) dispatch_queue_t queue;
@property (nonatomic, strong) id disconnectObs;
@property (nonatomic, strong) id errorObs;
- (instancetype)initWithFirst:(uint32_t)first second:(uint32_t)second stereo:(bool)stereo implicitStereo:(bool)implicitStereo;
- (void)setSyncClock:(CMClockRef)clk;
- (void)ingestSampleBuffer:(CMSampleBufferRef)sample;
@end

@implementation BloodCaMuxed

- (instancetype)initWithFirst:(uint32_t)f second:(uint32_t)s stereo:(bool)st implicitStereo:(bool)imp {
    self = [super init];
    if (!self) return nil;
    void *mem = NULL;
    if (posix_memalign(&mem, 128, sizeof(MuxRing)) != 0 || !mem) return nil;
    ring = (MuxRing *)mem;
    memset(ring, 0, sizeof(MuxRing));
    atomic_init(&ring->head, 0);
    atomic_init(&ring->tail, 0);
    memset(&partial, 0, sizeof(partial));
    offset = 0;
    first = f;
    second = st ? s : f;
    stereo = st;
    implicit_stereo = st && imp;
    atomic_init(&xruns, 0);
    atomic_init(&frames, 0);
    atomic_init(&broken, 0);
    atomic_init(&ready, false);
    atomic_init(&closed, false);
    clock_lock = OS_UNFAIR_LOCK_INIT;
    clock = NULL;
    return self;
}

- (void)dealloc {
    if (clock) {
        CFRelease(clock);
        clock = NULL;
    }
    free(ring);
    ring = NULL;
}

- (void)setSyncClock:(CMClockRef)clk {
    if (clk) CFRetain(clk);
    os_unfair_lock_lock(&clock_lock);
    CMClockRef prev = clock;
    clock = clk;
    os_unfair_lock_unlock(&clock_lock);
    if (prev) CFRelease(prev);
}

- (void)ingestSampleBuffer:(CMSampleBufferRef)sample {
    if (!atomic_load_explicit(&ready, memory_order_acquire) ||
        atomic_load_explicit(&closed, memory_order_acquire) ||
        atomic_load_explicit(&broken, memory_order_acquire) != 0) {
        return;
    }
    if (!sample || !CMSampleBufferIsValid(sample) || !CMSampleBufferDataIsReady(sample)) return;
    CMItemCount num_samples = CMSampleBufferGetNumSamples(sample);
    if (num_samples <= 0) return;

    CMFormatDescriptionRef desc = CMSampleBufferGetFormatDescription(sample);
    const AudioStreamBasicDescription *asbd =
        desc ? CMAudioFormatDescriptionGetStreamBasicDescription(desc) : NULL;
    if (!asbd || asbd->mSampleRate != (double)MUX_SAMPLE_RATE ||
        asbd->mFormatID != kAudioFormatLinearPCM || asbd->mChannelsPerFrame == 0) {
        atomic_store_explicit(&broken, CA_DEVICE, memory_order_release);
        return;
    }
    bool is_float = (asbd->mFormatFlags & kAudioFormatFlagIsFloat) != 0;
    bool is_signed = (asbd->mFormatFlags & kAudioFormatFlagIsSignedInteger) != 0;
    bool big_endian = (asbd->mFormatFlags & kAudioFormatFlagIsBigEndian) != 0;
    bool planar = (asbd->mFormatFlags & kAudioFormatFlagIsNonInterleaved) != 0;
    uint32_t bits = asbd->mBitsPerChannel;
    if (!((is_float && bits == 32u) || (!is_float && is_signed && (bits == 16u || bits == 32u)))) {
        atomic_store_explicit(&broken, CA_DEVICE, memory_order_release);
        return;
    }
    uint32_t delivered = asbd->mChannelsPerFrame;
    uint32_t sample_bytes = bits / 8u;
    if (delivered > 1024u) {
        atomic_store_explicit(&broken, CA_DEVICE, memory_order_release);
        return;
    }
    uint32_t expected_frame_bytes = planar ? sample_bytes : sample_bytes * delivered;
    if (asbd->mBytesPerFrame != 0 && asbd->mBytesPerFrame != expected_frame_bytes) {
        atomic_store_explicit(&broken, CA_DEVICE, memory_order_release);
        return;
    }

    uint32_t ch_l = first;
    uint32_t ch_r = stereo ? second : first;
    if (ch_l >= delivered || ch_r >= delivered) {
        /* Only implicit default stereo duplicates input 1 if the device drops
         * to mono; an explicit [1, 2] pick stops when channel 2 disappears. */
        if (stereo && implicit_stereo && first == 0 && second == 1 && delivered == 1) {
            ch_l = 0;
            ch_r = 0;
        } else {
            atomic_store_explicit(&broken, CA_DEVICE, memory_order_release);
            return;
        }
    }

    CMClockRef clk = NULL;
    os_unfair_lock_lock(&clock_lock);
    if (clock) {
        clk = clock;
        CFRetain(clk);
    }
    os_unfair_lock_unlock(&clock_lock);
    if (!clk && self.session) {
        CMClockRef sc = self.session.synchronizationClock;
        if (sc) {
            [self setSyncClock:sc];
            clk = sc;
            CFRetain(clk);
        }
    }
    int64_t start_pts = 0;
    bool pts_ok = cmtime_to_host_ticks(CMSampleBufferGetPresentationTimeStamp(sample), clk, &start_pts);
    if (clk) CFRelease(clk);
    if (!pts_ok) return; /* Skip invalid-timestamp buffers without failing the stream. */

    size_t abl_size = 0;
    OSStatus st = CMSampleBufferGetAudioBufferListWithRetainedBlockBuffer(
        sample, &abl_size, NULL, 0, NULL, NULL, 0, NULL);
    if (st != noErr || abl_size < sizeof(AudioBufferList) || abl_size > MUX_MAX_ABL_BYTES) {
        atomic_store_explicit(&broken, CA_DEVICE, memory_order_release);
        return;
    }
    AudioBufferList *abl = (AudioBufferList *)calloc(1, abl_size);
    if (!abl) {
        atomic_fetch_add_explicit(&xruns, 1, memory_order_relaxed);
        return;
    }
    CMBlockBufferRef block = NULL;
    st = CMSampleBufferGetAudioBufferListWithRetainedBlockBuffer(
        sample, NULL, abl, abl_size, NULL, NULL,
        kCMSampleBufferFlag_AudioBufferList_Assure16ByteAlignment, &block);
    if (st != noErr) {
        if (block) CFRelease(block);
        free(abl);
        atomic_store_explicit(&broken, CA_DEVICE, memory_order_release);
        return;
    }

    size_t nframes = (size_t)num_samples;
    const uint8_t *base_l = NULL;
    const uint8_t *base_r = NULL;
    size_t stride_l = 0, stride_r = 0;
    bool layout_ok = false;
    size_t max_bufs = 1u + (abl_size - sizeof(AudioBufferList)) / sizeof(AudioBuffer);
    if (abl->mNumberBuffers <= max_bufs && planar) {
        if (abl->mNumberBuffers > ch_l && abl->mNumberBuffers > ch_r) {
            const AudioBuffer *bl = &abl->mBuffers[ch_l];
            const AudioBuffer *br = &abl->mBuffers[ch_r];
            if (bl->mData && br->mData &&
                nframes <= (size_t)bl->mDataByteSize / sample_bytes &&
                nframes <= (size_t)br->mDataByteSize / sample_bytes) {
                base_l = (const uint8_t *)bl->mData;
                base_r = (const uint8_t *)br->mData;
                stride_l = sample_bytes;
                stride_r = sample_bytes;
                layout_ok = true;
            }
        }
    } else if (abl->mNumberBuffers <= max_bufs && abl->mNumberBuffers >= 1) {
        const AudioBuffer *b0 = &abl->mBuffers[0];
        size_t frame_bytes = (size_t)delivered * sample_bytes;
        if (b0->mData && nframes <= (size_t)b0->mDataByteSize / frame_bytes) {
            base_l = (const uint8_t *)b0->mData + (size_t)ch_l * sample_bytes;
            base_r = (const uint8_t *)b0->mData + (size_t)ch_r * sample_bytes;
            stride_l = frame_bytes;
            stride_r = frame_bytes;
            layout_ok = true;
        }
    }

    if (!layout_ok) {
        if (block) CFRelease(block);
        free(abl);
        atomic_store_explicit(&broken, CA_DEVICE, memory_order_release);
        return;
    }

    for (size_t j = 0; j < nframes; ++j) {
        uint32_t k = offset;
        if (k == 0) {
            __int128 p = (__int128)start_pts + ((__int128)j * (__int128)MUX_TICKS) / MUX_SAMPLE_RATE;
            partial.pts = p > (__int128)INT64_MAX ? INT64_MAX : (int64_t)p;
        }
        float sl = decode_pcm_sample(base_l + j * stride_l, is_float, bits, big_endian);
        float sr = (ch_r == ch_l) ? sl : decode_pcm_sample(base_r + j * stride_r, is_float, bits, big_endian);
        partial.pcm[k] = sl;
        partial.pcm[MUX_Q + k] = sr;
        if (k + 1u == MUX_Q && !mux_ring_push(ring, &partial)) {
            atomic_fetch_add_explicit(&xruns, 1, memory_order_relaxed);
        }
        offset = (k + 1u) % MUX_Q;
    }
    atomic_fetch_add_explicit(&frames, (uint64_t)nframes, memory_order_relaxed);

    if (block) CFRelease(block);
    free(abl);
}

- (void)captureOutput:(AVCaptureOutput *)output
    didOutputSampleBuffer:(CMSampleBufferRef)sampleBuffer
    fromConnection:(AVCaptureConnection *)connection {
    (void)output;
    (void)connection;
    @autoreleasepool {
        [self ingestSampleBuffer:sampleBuffer];
    }
}

@end

size_t blood_ca_list_muxed(Device *dst, size_t capacity, size_t used) {
    @autoreleasepool {
        NSArray<AVCaptureDevice *> *devs = muxed_devices();
        for (AVCaptureDevice *dev in devs) {
            NSString *uid = dev.uniqueID;
            const char *u = uid.UTF8String;
            if (!u || !*u || strlen(u) >= sizeof(((Device *)0)->uid)) continue;
            if (!strncmp(u, "isocast.tap.", 12)) continue;
            bool dup = false;
            size_t scan = used < capacity ? used : capacity;
            for (size_t i = 0; i < scan; ++i) {
                if (dst[i].input && !strcmp(dst[i].uid, u)) { dup = true; break; }
            }
            if (dup) continue;
            if (used < capacity) {
                Device d = {0};
                d.input = 1;
                d.preferred = 0;
                d.device_screen = 1;
                d.channels = inspect_muxed_formats(dev, d.rates, &d.rate_count);
                d.rate = MUX_SAMPLE_RATE;
                copy_utf8(d.uid, sizeof(d.uid), uid);
                copy_utf8(d.name, sizeof(d.name), dev.localizedName);
                copy_utf8(d.model, sizeof(d.model), dev.modelID);
                copy_utf8(d.manufacturer, sizeof(d.manufacturer), dev.manufacturer);
                dst[used] = d;
            }
            ++used;
        }
        return used;
    }
}

static void stop_muxed(BloodCaMuxed *m) {
    atomic_store_explicit(&m->closed, true, memory_order_release);
    NSNotificationCenter *nc = NSNotificationCenter.defaultCenter;
    if (m.disconnectObs) { [nc removeObserver:m.disconnectObs]; m.disconnectObs = nil; }
    if (m.errorObs) { [nc removeObserver:m.errorObs]; m.errorObs = nil; }
    if (m.output) [m.output setSampleBufferDelegate:nil queue:nil];
    if (m.session) {
        @try { [m.session stopRunning]; } @catch (NSException *ex) { (void)ex; }
    }
    if (m.queue && dispatch_get_specific(&kMuxQueueKey) == NULL) {
        dispatch_sync(m.queue, ^{});
    }
}

int32_t blood_ca_muxed_open(const uint8_t *uid, size_t len, uint32_t first, uint32_t second,
                            bool stereo, bool implicit_stereo, void **out_handle) {
    if (!out_handle) return CA_INVALID;
    *out_handle = NULL;
    if (!uid || !len || len > 511) return CA_INVALID;
    @autoreleasepool {
        NSString *want = [[NSString alloc] initWithBytes:uid length:len encoding:NSUTF8StringEncoding];
        if (!want.length) return CA_INVALID;
        /* Single non-blocking lookup: callers (pull_audio) schedule retries
         * while blood_ca_muxed_warming() is true so the media loop never sleeps. */
        AVCaptureDevice *target = nil;
        for (AVCaptureDevice *d in muxed_devices()) {
            if ([d.uniqueID isEqualToString:want]) { target = d; break; }
        }
        if (!target) return CA_DEVICE;

        AVAuthorizationStatus audio_st = [AVCaptureDevice authorizationStatusForMediaType:AVMediaTypeAudio];
        AVAuthorizationStatus video_st = [AVCaptureDevice authorizationStatusForMediaType:AVMediaTypeVideo];
        if (!muxed_permission_ok(audio_st, video_st)) return CA_DISABLED;

        uint32_t rates[16] = {0}, rate_count = 0;
        uint32_t available = inspect_muxed_formats(target, rates, &rate_count);
        if (first >= available || (stereo && (second >= available || second == first))) {
            return CA_INVALID;
        }

        NSError *err = nil;
        AVCaptureDeviceInput *input = [AVCaptureDeviceInput deviceInputWithDevice:target error:&err];
        if (!input) return CA_DEVICE;

        BloodCaMuxed *m = [[BloodCaMuxed alloc] initWithFirst:first second:second stereo:stereo implicitStereo:implicit_stereo];
        if (!m) return CA_CAPACITY;
        AVCaptureSession *session = [AVCaptureSession new];
        AVCaptureAudioDataOutput *output = [AVCaptureAudioDataOutput new];
        dispatch_queue_attr_t attr = dispatch_queue_attr_make_with_qos_class(
            DISPATCH_QUEUE_SERIAL, QOS_CLASS_USER_INTERACTIVE, 0);
        dispatch_queue_t queue = dispatch_queue_create("isocast.muxed-audio", attr);
        dispatch_queue_set_specific(queue, &kMuxQueueKey, &kMuxQueueKey, NULL);
        m.session = session;
        m.output = output;
        m.queue = queue;

        @try {
            output.audioSettings = muxed_pcm_settings(available);
        } @catch (NSException *ex) {
            (void)ex;
            stop_muxed(m);
            return CA_DEVICE;
        }
        [output setSampleBufferDelegate:m queue:queue];

        bool added = false;
        [session beginConfiguration];
        @try {
            if ([session canAddInput:input] && [session canAddOutput:output]) {
                [session addInput:input];
                [session addOutput:output];
                added = true;
            }
        } @catch (NSException *ex) {
            (void)ex;
            added = false;
        } @finally {
            @try { [session commitConfiguration]; } @catch (NSException *ex) { (void)ex; added = false; }
        }
        if (!added) {
            stop_muxed(m);
            return CA_DEVICE;
        }

        __weak BloodCaMuxed *weakM = m;
        NSNotificationCenter *nc = NSNotificationCenter.defaultCenter;
        m.disconnectObs = [nc addObserverForName:AVCaptureDeviceWasDisconnectedNotification
            object:target queue:nil usingBlock:^(NSNotification *note) {
                (void)note;
                BloodCaMuxed *strongM = weakM;
                if (strongM) atomic_store_explicit(&strongM->broken, CA_DEVICE, memory_order_release);
            }];
        m.errorObs = [nc addObserverForName:AVCaptureSessionRuntimeErrorNotification
            object:session queue:nil usingBlock:^(NSNotification *note) {
                (void)note;
                BloodCaMuxed *strongM = weakM;
                if (strongM) atomic_store_explicit(&strongM->broken, CA_DEVICE, memory_order_release);
            }];

        bool started = false;
        @try {
            [session startRunning];
            started = session.isRunning;
        } @catch (NSException *ex) {
            (void)ex;
            started = false;
        }
        if (!started) {
            stop_muxed(m);
            return CA_DEVICE;
        }

        CMClockRef clk = session.synchronizationClock;
        if (clk) [m setSyncClock:clk];
        atomic_store_explicit(&m->ready, true, memory_order_release);
        *out_handle = (void *)CFBridgingRetain(m);
        return CA_OK;
    }
}

void blood_ca_muxed_close(void *handle) {
    if (!handle) return;
    @autoreleasepool {
        BloodCaMuxed *m = CFBridgingRelease(handle);
        stop_muxed(m);
    }
}

int32_t blood_ca_muxed_read(void *handle, float *dst, int64_t *pts) {
    if (!handle) return CA_STALE;
    BloodCaMuxed *m = (__bridge BloodCaMuxed *)handle;
    int32_t br = atomic_load_explicit(&m->broken, memory_order_acquire);
    if (br != 0) return br;
    MuxBlock b;
    if (!mux_ring_pop(m->ring, &b)) return 0;
    memcpy(dst, b.pcm, sizeof(b.pcm));
    *pts = b.pts;
    return 1;
}

int32_t blood_ca_muxed_stats(void *handle, uint64_t *xruns, uint64_t *frames, uint32_t *rate) {
    if (!handle) return CA_STALE;
    BloodCaMuxed *m = (__bridge BloodCaMuxed *)handle;
    int32_t br = atomic_load_explicit(&m->broken, memory_order_acquire);
    *xruns = atomic_load_explicit(&m->xruns, memory_order_relaxed);
    *frames = atomic_load_explicit(&m->frames, memory_order_relaxed);
    *rate = MUX_SAMPLE_RATE;
    return br != 0 ? br : 1;
}

static CMSampleBufferRef make_test_sbuf(const AudioStreamBasicDescription *asbd,
                                        const AudioBufferList *abl,
                                        CMItemCount nframes, CMTime pts) {
    CMAudioFormatDescriptionRef fmt = NULL;
    if (CMAudioFormatDescriptionCreate(kCFAllocatorDefault, asbd, 0, NULL, 0, NULL, NULL, &fmt) != noErr || !fmt) {
        return NULL;
    }
    CMSampleTimingInfo timing = {
        .duration = CMTimeMake(1, (int32_t)(asbd->mSampleRate > 0 ? asbd->mSampleRate : 48000)),
        .presentationTimeStamp = pts,
        .decodeTimeStamp = kCMTimeInvalid,
    };
    CMSampleBufferRef sbuf = NULL;
    OSStatus st = CMSampleBufferCreate(kCFAllocatorDefault, NULL, false, NULL, NULL,
                                       fmt, nframes, 1, &timing, 0, NULL, &sbuf);
    CFRelease(fmt);
    if (st != noErr || !sbuf) return NULL;
    st = CMSampleBufferSetDataBufferFromAudioBufferList(
        sbuf, kCFAllocatorDefault, kCFAllocatorDefault, 0, abl);
    if (st != noErr) {
        CFRelease(sbuf);
        return NULL;
    }
    return sbuf;
}

static bool near_f(float a, float b, float eps) {
    return fabsf(a - b) <= eps;
}

/* Hardware-free self-test exercising muxed defaults, settings, permissions,
 * CMTime conversion, synthetic CMSampleBuffer PCM decoding (f32/s16/s32,
 * LE/BE, interleaved/planar), channel picking, error latching, and ring bounds. */
uint32_t blood_ca_muxed_test(void) {
    @autoreleasepool {
        /* 1. Default channels & permissions & settings. */
        if (default_channels(0, true) != 2 || default_channels(0, false) != 1 ||
            default_channels(4, true) != 4) return 0;
        if (!muxed_permission_ok(AVAuthorizationStatusAuthorized, AVAuthorizationStatusAuthorized)) return 0;
        if (muxed_permission_ok(AVAuthorizationStatusAuthorized, AVAuthorizationStatusDenied)) return 0;
        if (muxed_permission_ok(AVAuthorizationStatusAuthorized, AVAuthorizationStatusNotDetermined)) return 0;
        if (muxed_permission_ok(AVAuthorizationStatusDenied, AVAuthorizationStatusAuthorized)) return 0;

        NSDictionary *cfg = muxed_pcm_settings(2);
        if ([cfg[AVFormatIDKey] unsignedIntValue] != kAudioFormatLinearPCM ||
            [cfg[AVSampleRateKey] doubleValue] != 48000.0 ||
            [cfg[AVNumberOfChannelsKey] unsignedIntValue] != 2 ||
            [cfg[AVLinearPCMBitDepthKey] unsignedIntValue] != 32 ||
            ![cfg[AVLinearPCMIsFloatKey] boolValue] ||
            [cfg[AVLinearPCMIsBigEndianKey] boolValue] ||
            [cfg[AVLinearPCMIsNonInterleaved] boolValue]) return 0;

        /* 2. Timestamp conversion. */
        int64_t tk = 0;
        if (!cmtime_to_host_ticks(CMTimeMake(48000, 48000), CMClockGetHostTimeClock(), &tk) ||
            tk != MUX_TICKS) return 0;
        if (!cmtime_to_host_ticks(CMTimeMake(1, 48000), NULL, &tk) || tk != 2940) return 0;
        if (cmtime_to_host_ticks(kCMTimeInvalid, NULL, &tk)) return 0;
        if (cmtime_to_host_ticks(CMTimeMake(-1, 48000), NULL, &tk)) return 0;
        if (cmtime_to_host_ticks(CMTimeMake(INT64_MAX, 1), NULL, &tk)) return 0;

        /* 3. Interleaved f32 stereo split across 100 + 156 = 256 frames (2 blocks),
         *    plus ready==false ignore, invalid-PTS skip, and NaN sanitization. */
        AudioStreamBasicDescription f32_st = {
            .mSampleRate = 48000.0, .mFormatID = kAudioFormatLinearPCM,
            .mFormatFlags = kAudioFormatFlagIsFloat | kAudioFormatFlagIsPacked,
            .mBytesPerPacket = 8, .mFramesPerPacket = 1, .mBytesPerFrame = 8,
            .mChannelsPerFrame = 2, .mBitsPerChannel = 32,
        };
        float chunk1[200], chunk2[312];
        for (int i = 0; i < 100; ++i) { chunk1[2*i] = 0.25f; chunk1[2*i + 1] = -0.5f; }
        chunk1[0] = NAN;
        for (int i = 0; i < 156; ++i) { chunk2[2*i] = 0.75f; chunk2[2*i + 1] = -0.25f; }
        AudioBufferList abl1 = { .mNumberBuffers = 1, .mBuffers = {{ 2, sizeof(chunk1), chunk1 }} };
        AudioBufferList abl2 = { .mNumberBuffers = 1, .mBuffers = {{ 2, sizeof(chunk2), chunk2 }} };
        CMSampleBufferRef sb1 = make_test_sbuf(&f32_st, &abl1, 100, CMTimeMake(48000, 48000));
        CMSampleBufferRef sb2 = make_test_sbuf(&f32_st, &abl2, 156, CMTimeMake(48100, 48000));
        CMSampleBufferRef sb_badpts = make_test_sbuf(&f32_st, &abl1, 100, kCMTimeInvalid);
        if (!sb1 || !sb2 || !sb_badpts) {
            if (sb1) CFRelease(sb1);
            if (sb2) CFRelease(sb2);
            if (sb_badpts) CFRelease(sb_badpts);
            return 0;
        }
        BloodCaMuxed *m = [[BloodCaMuxed alloc] initWithFirst:0 second:1 stereo:true implicitStereo:true];
        [m ingestSampleBuffer:sb1]; /* ignored while !ready */
        if (atomic_load(&m->frames) != 0) { CFRelease(sb1); CFRelease(sb2); CFRelease(sb_badpts); return 0; }
        atomic_store(&m->ready, true);
        [m ingestSampleBuffer:sb_badpts]; /* skipped without breaking */
        if (atomic_load(&m->broken) != 0 || atomic_load(&m->frames) != 0) {
            CFRelease(sb1); CFRelease(sb2); CFRelease(sb_badpts); return 0;
        }
        [m ingestSampleBuffer:sb1];
        [m ingestSampleBuffer:sb2];
        CFRelease(sb1); CFRelease(sb2); CFRelease(sb_badpts);

        float out[2 * MUX_Q];
        int64_t pts = 0;
        if (blood_ca_muxed_read((__bridge void *)m, out, &pts) != 1) return 0;
        if (pts != MUX_TICKS || out[0] != 0.0f || !near_f(out[1], 0.25f, 1e-6f) ||
            !near_f(out[MUX_Q + 1], -0.5f, 1e-6f) || !near_f(out[100], 0.75f, 1e-6f) ||
            !near_f(out[MUX_Q + 100], -0.25f, 1e-6f)) return 0;
        if (blood_ca_muxed_read((__bridge void *)m, out, &pts) != 1) return 0;
        if (pts != MUX_TICKS + 128 * 2940 || !near_f(out[0], 0.75f, 1e-6f) ||
            !near_f(out[MUX_Q], -0.25f, 1e-6f)) return 0;
        if (blood_ca_muxed_read((__bridge void *)m, out, &pts) != 0) return 0;

        /* 4. Planar f32 stereo with reversed channel pick (1, 0). */
        AudioStreamBasicDescription f32_pl = {
            .mSampleRate = 48000.0, .mFormatID = kAudioFormatLinearPCM,
            .mFormatFlags = kAudioFormatFlagIsFloat | kAudioFormatFlagIsPacked | kAudioFormatFlagIsNonInterleaved,
            .mBytesPerPacket = 4, .mFramesPerPacket = 1, .mBytesPerFrame = 4,
            .mChannelsPerFrame = 2, .mBitsPerChannel = 32,
        };
        float pl0[MUX_Q], pl1[MUX_Q];
        for (int i = 0; i < MUX_Q; ++i) { pl0[i] = 0.1f; pl1[i] = 0.9f; }
        _Alignas(AudioBufferList) uint8_t abl_buf[sizeof(AudioBufferList) + sizeof(AudioBuffer)];
        memset(abl_buf, 0, sizeof(abl_buf));
        AudioBufferList *abl_pl = (AudioBufferList *)abl_buf;
        abl_pl->mNumberBuffers = 2;
        abl_pl->mBuffers[0] = (AudioBuffer){ 1, sizeof(pl0), pl0 };
        abl_pl->mBuffers[1] = (AudioBuffer){ 1, sizeof(pl1), pl1 };
        CMSampleBufferRef sb_pl = make_test_sbuf(&f32_pl, abl_pl, MUX_Q, CMTimeMake(0, 48000));
        if (!sb_pl) return 0;
        BloodCaMuxed *mr = [[BloodCaMuxed alloc] initWithFirst:1 second:0 stereo:true implicitStereo:false];
        atomic_store(&mr->ready, true);
        [mr ingestSampleBuffer:sb_pl];
        CFRelease(sb_pl);
        if (blood_ca_muxed_read((__bridge void *)mr, out, &pts) != 1 ||
            !near_f(out[0], 0.9f, 1e-6f) || !near_f(out[MUX_Q], 0.1f, 1e-6f)) return 0;

        /* 5. s16 LE, s16 BE, and s32 LE mono pick (channel 1 -> both L and R). */
        AudioStreamBasicDescription s16_le = {
            .mSampleRate = 48000.0, .mFormatID = kAudioFormatLinearPCM,
            .mFormatFlags = kAudioFormatFlagIsSignedInteger | kAudioFormatFlagIsPacked,
            .mBytesPerPacket = 4, .mFramesPerPacket = 1, .mBytesPerFrame = 4,
            .mChannelsPerFrame = 2, .mBitsPerChannel = 16,
        };
        int16_t pcm16[2 * MUX_Q];
        for (int i = 0; i < MUX_Q; ++i) { pcm16[2*i] = 16384; pcm16[2*i + 1] = -16384; }
        AudioBufferList abl16 = { .mNumberBuffers = 1, .mBuffers = {{ 2, sizeof(pcm16), pcm16 }} };
        CMSampleBufferRef sb16 = make_test_sbuf(&s16_le, &abl16, MUX_Q, CMTimeMake(0, 48000));
        if (!sb16) return 0;
        BloodCaMuxed *mm = [[BloodCaMuxed alloc] initWithFirst:1 second:1 stereo:false implicitStereo:false];
        atomic_store(&mm->ready, true);
        [mm ingestSampleBuffer:sb16];
        CFRelease(sb16);
        if (blood_ca_muxed_read((__bridge void *)mm, out, &pts) != 1 ||
            !near_f(out[0], -0.5f, 1e-5f) || !near_f(out[MUX_Q], -0.5f, 1e-5f)) return 0;

        const uint8_t be16[2] = { 0x40, 0x00 }; /* +16384 */
        const uint8_t le32[4] = { 0x00, 0x00, 0x00, 0xc0 }; /* -1073741824 = -0.5 */
        if (!near_f(decode_pcm_sample(be16, false, 16, true), 0.5f, 1e-5f)) return 0;
        if (!near_f(decode_pcm_sample(le32, false, 32, false), -0.5f, 1e-5f)) return 0;

        /* 6. Implicit default stereo duplicates mono delivery; explicit [1, 2]
         *    and explicit ch 1 both fail when channel 2 disappears. */
        AudioStreamBasicDescription f32_mo = {
            .mSampleRate = 48000.0, .mFormatID = kAudioFormatLinearPCM,
            .mFormatFlags = kAudioFormatFlagIsFloat | kAudioFormatFlagIsPacked,
            .mBytesPerPacket = 4, .mFramesPerPacket = 1, .mBytesPerFrame = 4,
            .mChannelsPerFrame = 1, .mBitsPerChannel = 32,
        };
        AudioBufferList abl_mo = { .mNumberBuffers = 1, .mBuffers = {{ 1, sizeof(pl0), pl0 }} };
        CMSampleBufferRef sb_mo = make_test_sbuf(&f32_mo, &abl_mo, MUX_Q, CMTimeMake(0, 48000));
        if (!sb_mo) return 0;
        [m ingestSampleBuffer:sb_mo];
        if (blood_ca_muxed_read((__bridge void *)m, out, &pts) != 1 ||
            !near_f(out[0], 0.1f, 1e-6f) || !near_f(out[MUX_Q], 0.1f, 1e-6f)) { CFRelease(sb_mo); return 0; }
        BloodCaMuxed *m_exp = [[BloodCaMuxed alloc] initWithFirst:0 second:1 stereo:true implicitStereo:false];
        atomic_store(&m_exp->ready, true);
        [m_exp ingestSampleBuffer:sb_mo];
        [mm ingestSampleBuffer:sb_mo];
        CFRelease(sb_mo);
        uint64_t xr = 0, fr = 0; uint32_t rt = 0;
        if (blood_ca_muxed_read((__bridge void *)m_exp, out, &pts) != CA_DEVICE) return 0;
        if (blood_ca_muxed_stats((__bridge void *)m_exp, &xr, &fr, &rt) != CA_DEVICE) return 0;
        if (blood_ca_muxed_read((__bridge void *)mm, out, &pts) != CA_DEVICE) return 0;
        if (blood_ca_muxed_stats((__bridge void *)mm, &xr, &fr, &rt) != CA_DEVICE) return 0;

        /* 7. Wrong sample rate (44100) and unsupported 24-bit LPCM mark broken. */
        AudioStreamBasicDescription bad_rate = f32_mo;
        bad_rate.mSampleRate = 44100.0;
        CMSampleBufferRef sb_br = make_test_sbuf(&bad_rate, &abl_mo, MUX_Q, CMTimeMake(0, 44100));
        if (!sb_br) return 0;
        BloodCaMuxed *mb = [[BloodCaMuxed alloc] initWithFirst:0 second:1 stereo:true implicitStereo:true];
        atomic_store(&mb->ready, true);
        [mb ingestSampleBuffer:sb_br];
        CFRelease(sb_br);
        if (blood_ca_muxed_read((__bridge void *)mb, out, &pts) != CA_DEVICE) return 0;

        AudioStreamBasicDescription bad_24 = {
            .mSampleRate = 48000.0, .mFormatID = kAudioFormatLinearPCM,
            .mFormatFlags = kAudioFormatFlagIsSignedInteger | kAudioFormatFlagIsPacked,
            .mBytesPerPacket = 3, .mFramesPerPacket = 1, .mBytesPerFrame = 3,
            .mChannelsPerFrame = 1, .mBitsPerChannel = 24,
        };
        uint8_t raw24[3 * MUX_Q] = {0};
        AudioBufferList abl24 = { .mNumberBuffers = 1, .mBuffers = {{ 1, sizeof(raw24), raw24 }} };
        CMSampleBufferRef sb24 = make_test_sbuf(&bad_24, &abl24, MUX_Q, CMTimeMake(0, 48000));
        if (!sb24) return 0;
        BloodCaMuxed *m24 = [[BloodCaMuxed alloc] initWithFirst:0 second:0 stereo:false implicitStereo:false];
        atomic_store(&m24->ready, true);
        [m24 ingestSampleBuffer:sb24];
        CFRelease(sb24);
        if (blood_ca_muxed_read((__bridge void *)m24, out, &pts) != CA_DEVICE) return 0;

        /* 8. Overflowing frame count (2^61 + 1 stereo f32 frames in an 8-byte
         *    ready buffer, where nframes * 8 wraps to 8) is rejected cleanly. */
        {
            uint8_t *eight = (uint8_t *)calloc(1, 8);
            if (!eight) return 0;
            CMBlockBufferRef bb = NULL;
            OSStatus bst = CMBlockBufferCreateWithMemoryBlock(
                kCFAllocatorDefault, eight, 8, kCFAllocatorDefault, NULL, 0, 8, 0, &bb);
            if (bst != kCMBlockBufferNoErr || !bb) { free(eight); return 0; }
            CMAudioFormatDescriptionRef fmt = NULL;
            OSStatus fst = CMAudioFormatDescriptionCreate(
                kCFAllocatorDefault, &f32_st, 0, NULL, 0, NULL, NULL, &fmt);
            if (fst != noErr || !fmt) { CFRelease(bb); return 0; }
            CMItemCount huge = (CMItemCount)((INT64_C(1) << 61) + 1);
            CMSampleTimingInfo timing = {
                .duration = CMTimeMake(1, 48000),
                .presentationTimeStamp = CMTimeMake(0, 48000),
                .decodeTimeStamp = kCMTimeInvalid,
            };
            size_t sample_sz = 8;
            CMSampleBufferRef sb_ovf = NULL;
            OSStatus sst = CMSampleBufferCreateReady(
                kCFAllocatorDefault, bb, fmt, huge, 1, &timing, 1, &sample_sz, &sb_ovf);
            CFRelease(fmt);
            CFRelease(bb);
            if (sst != noErr || !sb_ovf || !CMSampleBufferIsValid(sb_ovf) ||
                !CMSampleBufferDataIsReady(sb_ovf) ||
                CMSampleBufferGetNumSamples(sb_ovf) != huge) {
                if (sb_ovf) CFRelease(sb_ovf);
                return 0;
            }
            BloodCaMuxed *m_ovf = [[BloodCaMuxed alloc] initWithFirst:0 second:1 stereo:true implicitStereo:true];
            atomic_store(&m_ovf->ready, true);
            [m_ovf ingestSampleBuffer:sb_ovf];
            CFRelease(sb_ovf);
            if (atomic_load(&m_ovf->frames) != 0 ||
                blood_ca_muxed_read((__bridge void *)m_ovf, out, &pts) != CA_DEVICE) return 0;
        }

        /* 9. Ring overflow counts xruns without corrupting retained blocks. */
        CMSampleBufferRef sb_fill = make_test_sbuf(&f32_mo, &abl_mo, MUX_Q, CMTimeMake(0, 48000));
        if (!sb_fill) return 0;
        for (int i = 0; i < MUX_RING_DEPTH + 5; ++i) [m ingestSampleBuffer:sb_fill];
        CFRelease(sb_fill);
        if (blood_ca_muxed_stats((__bridge void *)m, &xr, &fr, &rt) != 1 || xr != 5 || rt != 48000) return 0;

        /* 10. Cold-start wait window math, and invalid/missing UIDs fail
         *     immediately without opening hardware or sleeping during warm-up. */
        if (muxed_wait_remaining_ns(100, 100) != MUX_DEVICE_WAIT_NS) return 0;
        if (muxed_wait_remaining_ns(100, 100 + UINT64_C(500000000)) != MUX_DEVICE_WAIT_NS - UINT64_C(500000000)) return 0;
        if (muxed_wait_remaining_ns(100, 100 + MUX_DEVICE_WAIT_NS) != 0) return 0;
        if (muxed_wait_remaining_ns(UINT64_MAX - 10, UINT64_MAX) != MUX_DEVICE_WAIT_NS - 10) return 0;
        void *h = NULL;
        if (blood_ca_muxed_open(NULL, 0, 0, 1, true, true, &h) != CA_INVALID || h != NULL) return 0;
        uint64_t allowed = allow_device_screens_at_ns();
        const char *missing = "nonexistent-ios-muxed-device-uid";
        uint64_t t0 = clock_gettime_nsec_np(CLOCK_UPTIME_RAW);
        uint64_t rem_before = muxed_wait_remaining_ns(allowed, t0);
        if (blood_ca_muxed_open((const uint8_t *)missing, strlen(missing), 0, 1, true, true, &h) != CA_DEVICE || h != NULL)
            return 0;
        if (clock_gettime_nsec_np(CLOCK_UPTIME_RAW) - t0 > UINT64_C(500000000)) return 0;
        if (rem_before > UINT64_C(1000000000) && !blood_ca_muxed_warming()) return 0;
        return 1;
    }
}
