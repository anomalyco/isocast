/* VideoToolbox owns the pixel buffer between EncodeFrame and completion. The
 * owner serializes session operations; callbacks touch only the bounded queues
 * and packet bank under bank_lock. Never call into VT while holding that lock. */
#import <Foundation/Foundation.h>
#import <VideoToolbox/VideoToolbox.h>
#import <CoreMedia/CMFormatDescriptionBridge.h>
#include <os/lock.h>
#include <os/os_sync_wait_on_address.h>
#include <stdatomic.h>
#include <pthread.h>

extern CVPixelBufferRef blood_iosurf_copy_pixel_buffer(uint64_t token_bits);

enum { SESSIONS = 32, SLOTS = 1024, INPUTS = 64, TIMESCALE = 141120000, BANK = 0x5654 };
enum { INVALID = -1, STALE = -2, BUSY = -3, FAULT = -4, DISABLED = -5 };
enum { FREE, RESERVED, READY, LEASED };
enum { KEY, INTER, DISPOSABLE, CONFIG };
enum { CBR, VBR, QUALITY, QVBR };

typedef struct {
    uint32_t codec, format, width, height, profile, level, keyint, bframes;
    uint32_t mode, kbps, peak, quality, primaries, transfer, matrix, fast;
    uint32_t fallback, limit;
    uint64_t num, den;
} Settings;

typedef struct {
    uint64_t token, length;
    int64_t pts, dts, duration;
    uint64_t epoch;
    uint32_t kind, track;
} Output;

typedef struct {
    Output out;
    uint64_t owner;
    uint32_t generation, state;
    CFTypeRef payload;  // CMSampleBuffer for pictures; CFData or CMBlockBuffer for configuration.
} Packet;

typedef struct {
    uint64_t token, epoch;
    int64_t pts, duration;
    uint32_t track;
    Packet *picture, *config;
} Input;

typedef struct {
    VTCompressionSessionRef encoder;
    Settings settings;
    bool force, constant, has_epoch, has_dts;
    int64_t decode_lead, last_dts;
    uint64_t epoch, config_epoch;
    OSStatus status;
    CMFormatDescriptionRef format;
    CFTypeRef record;
    Input inputs[INPUTS];
    _Atomic uint32_t waiting;
    uint64_t completed[INPUTS];
    Packet *queue[SLOTS];
    unsigned inflight, head, count, first, done;
} Session;

typedef struct { pthread_mutex_t owner; uint32_t gen; Session *session; } Entry;
static Entry entries[SESSIONS];
static pthread_once_t once = PTHREAD_ONCE_INIT;
static os_unfair_lock bank_lock = OS_UNFAIR_LOCK_INIT;
static Packet packets[SLOTS];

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

static Packet *reserve(uint64_t owner) {
    for (unsigned i = 0; i < SLOTS; ++i) {
        Packet *p = &packets[i];
        if (p->state != FREE || p->generation == UINT32_MAX) continue;
        p->state = RESERVED;
        p->owner = owner;
        p->out.token = ((uint64_t)BANK << 48) | ((uint64_t)i << 32) | ++p->generation;
        return p;
    }
    return NULL;
}

static Packet *lookup(uint64_t token) {
    uint16_t i = token >> 32;
    if (i >= SLOTS || packets[i].state != LEASED || packets[i].out.token != token) return NULL;
    return &packets[i];
}

static size_t length(CFTypeRef ref) {
    if (CFGetTypeID(ref) == CFDataGetTypeID()) return (size_t)CFDataGetLength(ref);
    CMBlockBufferRef block = CFGetTypeID(ref) == CMSampleBufferGetTypeID()
        ? CMSampleBufferGetDataBuffer((CMSampleBufferRef)ref) : (CMBlockBufferRef)ref;
    return block ? CMBlockBufferGetDataLength(block) : 0;
}

// Retain under the bank lock; perform potentially large copies outside it.
static uint64_t read_ref(CFTypeRef ref, uint8_t *dst, size_t capacity) {
    if (!ref) return 0;
    size_t n = length(ref);
    if (capacity) {
        if (!dst || capacity < n) return 0;
        if (CFGetTypeID(ref) == CFDataGetTypeID()) {
            CFDataGetBytes(ref, CFRangeMake(0, n), dst);
        } else {
            CMBlockBufferRef block = CFGetTypeID(ref) == CMSampleBufferGetTypeID()
                ? CMSampleBufferGetDataBuffer((CMSampleBufferRef)ref) : (CMBlockBufferRef)ref;
            if (!block || CMBlockBufferCopyDataBytes(block, 0, n, dst)) return 0;
        }
    }
    return n;
}

uint32_t blood_vt_occupied(uint64_t id) {
    unsigned count = 0;
    os_unfair_lock_lock(&bank_lock);
    for (unsigned i = 0; i < SLOTS; ++i)
        if (packets[i].state != FREE && packets[i].owner == id) ++count;
    os_unfair_lock_unlock(&bank_lock);
    return count;
}
uint64_t blood_vt_read(uint64_t token, uint8_t *dst, size_t capacity) {
    os_unfair_lock_lock(&bank_lock);
    Packet *p = lookup(token);
    CFTypeRef ref = p ? CFRetain(p->payload) : NULL;
    os_unfair_lock_unlock(&bank_lock);
    uint64_t n = read_ref(ref, dst, capacity);
    if (ref) CFRelease(ref);
    return n;
}

void blood_vt_release(uint64_t token) {
    os_unfair_lock_lock(&bank_lock);
    Packet *p = lookup(token);
    CFTypeRef ref = p ? p->payload : NULL;
    if (p) { p->state = FREE; p->payload = NULL; }
    os_unfair_lock_unlock(&bank_lock);
    if (ref) CFRelease(ref);
}

static bool prores(uint32_t codec) {
    return codec == 'apco' || codec == 'apcs' || codec == 'apcn' ||
           codec == 'apch' || codec == 'ap4h' || codec == 'ap4x';
}

static CFTypeRef copy_record(CMFormatDescriptionRef fmt) CF_RETURNS_RETAINED {
    FourCharCode codec = CMFormatDescriptionGetMediaSubType(fmt);
    if (prores(codec)) {
        CMBlockBufferRef block = NULL;
        OSStatus rc = CMVideoFormatDescriptionCopyAsBigEndianImageDescriptionBlockBuffer(
            NULL, fmt, kCFStringEncodingMacRoman, NULL, &block);
        return rc ? NULL : block;
    }
    CFDictionaryRef atoms = CMFormatDescriptionGetExtension(fmt,
        kCMFormatDescriptionExtension_SampleDescriptionExtensionAtoms);
    CFStringRef key = codec == 'avc1' ? CFSTR("avcC") : codec == 'hvc1' ? CFSTR("hvcC") : CFSTR("av1C");
    CFDataRef data = atoms ? CFDictionaryGetValue(atoms, key) : NULL;
    return data && CFGetTypeID(data) == CFDataGetTypeID() ? CFRetain(data) : NULL;
}

static int64_t ticks(CMTime t, int64_t otherwise) {
    if (!CMTIME_IS_NUMERIC(t)) return otherwise;
    CMTime scaled = CMTimeConvertScale(t, TIMESCALE, kCMTimeRoundingMethod_Default);
    return CMTIME_IS_NUMERIC(scaled) ? scaled.value : otherwise;
}

static uint32_t picture_kind(CMSampleBufferRef sample) {
    CFArrayRef a = CMSampleBufferGetSampleAttachmentsArray(sample, false);
    CFDictionaryRef d = a && CFArrayGetCount(a) ? CFArrayGetValueAtIndex(a, 0) : NULL;
    if (!d || CFDictionaryGetValue(d, kCMSampleAttachmentKey_NotSync) != kCFBooleanTrue) return KEY;
    return CFDictionaryGetValue(d, kCMSampleAttachmentKey_IsDependedOnByOthers) == kCFBooleanFalse
        ? DISPOSABLE : INTER;
}

static void enqueue(Session *s, Packet *p, CFTypeRef payload, Output out) {
    out.token = p->out.token;
    out.length = length(payload);
    p->out = out;
    p->payload = CFRetain(payload);
    p->state = READY;
    s->queue[(s->head + s->count++) % SLOTS] = p;
}

static void complete(void *ctx, void *source, OSStatus rc, VTEncodeInfoFlags flags, CMSampleBufferRef sample) {
    Session *s = ctx;
    Input *in = source;
    if (!in) return;
    if (!rc && ((flags & kVTEncodeInfo_FrameDropped) || !sample || !CMSampleBufferDataIsReady(sample) ||
                !CMSampleBufferGetFormatDescription(sample) || !length(sample))) rc = kVTVideoEncoderMalfunctionErr;
    os_unfair_lock_lock(&bank_lock);
    if (!in->picture) { os_unfair_lock_unlock(&bank_lock); return; }
    if (!rc) {
        CMFormatDescriptionRef fmt = CMSampleBufferGetFormatDescription(sample);
        int64_t pts = ticks(CMSampleBufferGetPresentationTimeStamp(sample), in->pts);
        int64_t duration = ticks(CMSampleBufferGetDuration(sample), in->duration);
        Output out = { .pts = pts, .dts = ticks(CMSampleBufferGetDecodeTimeStamp(sample), pts),
            .duration = duration > 0 ? duration : in->duration, .kind = picture_kind(sample),
            .epoch = in->epoch, .track = in->track };
        // Some encoders number decode slots from the first presentation
        // timestamp. Shift that timeline once, never clamp individual B frames:
        // clamping would duplicate or reverse decode timestamps.
        if (!s->has_dts && s->settings.bframes && out.pts == out.dts &&
            __builtin_mul_overflow(out.duration, (int64_t)s->settings.bframes, &s->decode_lead))
            rc = kVTParameterErr;
        if (__builtin_sub_overflow(out.dts, s->decode_lead, &out.dts) || out.dts > out.pts ||
            (s->has_dts && out.dts <= s->last_dts)) rc = kVTParameterErr;
        if (!rc) { s->has_dts = true; s->last_dts = out.dts; }
        bool changed = !s->format || !CMFormatDescriptionEqual(s->format, fmt);
        if (changed) {
            CFTypeRef record = copy_record(fmt);
            if (!record || !length(record)) {
                if (record) CFRelease(record);
                rc = kVTVideoEncoderMalfunctionErr;
            } else {
                if (s->format) CFRelease(s->format);
                if (s->record) CFRelease(s->record);
                s->format = (CMFormatDescriptionRef)CFRetain(fmt);
                s->record = record;
            }
        }
        if (!rc && (changed || (out.kind == KEY && in->epoch != s->config_epoch))) {
            Output header = out;
            header.kind = CONFIG;
            header.duration = 0;
            enqueue(s, in->config, s->record, header);
            s->config_epoch = in->epoch;
        }
        if (!rc) enqueue(s, in->picture, sample, out);
    }
    if (rc) { s->status = rc; in->picture->state = FREE; }
    if (in->config->state == RESERVED) in->config->state = FREE;
    s->completed[(s->first + s->done++) % INPUTS] = in->token;
    in->picture = NULL;
    --s->inflight;
    if (atomic_load_explicit(&s->waiting, memory_order_relaxed)) {
        atomic_store_explicit(&s->waiting, 0, memory_order_release);
        os_sync_wake_by_address_any(&s->waiting, sizeof s->waiting, OS_SYNC_WAKE_BY_ADDRESS_NONE);
    }
    os_unfair_lock_unlock(&bank_lock);
}

uint32_t blood_vt_probe(void) {
    @autoreleasepool {
        uint32_t mask = VTIsHardwareDecodeSupported(kCMVideoCodecType_AV1) ? 1u << 16 : 0;
        CFArrayRef list = NULL;
        if (VTCopyVideoEncoderList(NULL, &list) || !list) return 0;
        const uint32_t codecs[] = {'avc1','hvc1','av01','apco','apcs','apcn','apch','ap4h','ap4x'};
        for (NSDictionary *row in CFBridgingRelease(list)) {
            if (![row[(__bridge NSString *)kVTVideoEncoderList_IsHardwareAccelerated] boolValue]) continue;
            uint32_t code = [row[(__bridge NSString *)kVTVideoEncoderList_CodecType] unsignedIntValue];
            for (unsigned i = 0; i < sizeof(codecs)/sizeof(*codecs); ++i)
                if (codecs[i] == code) mask |= 1u << i;
            NSNumber *b = row[(__bridge NSString *)kVTVideoEncoderList_SupportsFrameReordering];
            if ((code == 'avc1' || code == 'hvc1') && (!b || b.boolValue)) mask |= 1u << 17;
        }
        return mask | (1u << 31);
    }
}

static OSStatus set(Session *s, CFStringRef key, id value) {
    return VTSessionSetProperty(s->encoder, key, (__bridge CFTypeRef)value);
}

static OSStatus bitrate(Session *s, uint32_t kbps, uint32_t peak, bool initial) {
    NSNumber *rate = @((int64_t)kbps * 1000);
    // Apple's constant-rate mode excludes both AverageBitRate and DataRateLimits.
    if (s->settings.mode == CBR && (initial || s->constant)) {
        OSStatus rc = set(s, kVTCompressionPropertyKey_ConstantBitRate, rate);
        if (!rc) { s->constant = true; return 0; }
        if (!initial || (rc != kVTPropertyNotSupportedErr && rc != kVTParameterErr &&
                         rc != kVTPropertyReadOnlyErr)) return rc;
    }
    NSArray *limits = peak ? @[@((int64_t)peak * 125), @1.0] : nil;
    if (!initial && limits && kbps > s->settings.kbps) {
        OSStatus rc = set(s, kVTCompressionPropertyKey_DataRateLimits, limits);
        return rc ? rc : set(s, kVTCompressionPropertyKey_AverageBitRate, rate);
    }
    OSStatus rc = set(s, kVTCompressionPropertyKey_AverageBitRate, rate);
    if (!rc && limits) rc = set(s, kVTCompressionPropertyKey_DataRateLimits, limits);
    return rc;
}

static OSStatus hint(Session *s, bool fast) {
    OSStatus rc = set(s, kVTCompressionPropertyKey_PrioritizeEncodingSpeedOverQuality, fast ? @YES : @NO);
    // LookAheadFrames=0 is HEVC-only: on H.264 it emits a half-rate SPS VUI,
    // and with DataRateLimits VT rejects PrepareToEncodeFrames (-17691).
    if (fast && s->settings.codec == 'hvc1' && (s->constant || s->settings.mode == QUALITY || !s->settings.peak))
        set(s, CFSTR("LookAheadFrames"), @0);
    return rc == kVTPropertyNotSupportedErr || rc == kVTParameterErr || rc == kVTPropertyReadOnlyErr ? 0 : rc;
}

static OSStatus configure(Session *s, const uint8_t *mdcv, size_t mlen, const uint8_t *clli, size_t clen) {
    Settings c = s->settings;
    double fps = (double)c.num / (double)c.den;
    const CFStringRef prim[] = { kCVImageBufferColorPrimaries_ITU_R_709_2, kCVImageBufferColorPrimaries_SMPTE_C,
        kCVImageBufferColorPrimaries_P3_D65, kCVImageBufferColorPrimaries_ITU_R_2020 };
    const CFStringRef transfer[] = { kCVImageBufferTransferFunction_sRGB, kCVImageBufferTransferFunction_ITU_R_709_2,
        kCVImageBufferTransferFunction_SMPTE_ST_2084_PQ, kCVImageBufferTransferFunction_ITU_R_2100_HLG,
        kCVImageBufferTransferFunction_Linear };
    const CFStringRef matrix[] = { NULL, kCVImageBufferYCbCrMatrix_ITU_R_709_2, kCVImageBufferYCbCrMatrix_ITU_R_601_4,
        kCVImageBufferYCbCrMatrix_ITU_R_2020 };
#define REQUIRE(expr) do { OSStatus err = (expr); if (err) return err; } while (0)
    REQUIRE(set(s, kVTCompressionPropertyKey_RealTime, @YES));
    OSStatus rate = set(s, kVTCompressionPropertyKey_ExpectedFrameRate, @(fps));
    if (rate && !prores(c.codec)) return rate;
    set(s, kVTCompressionPropertyKey_PixelTransferProperties,
        @{(__bridge NSString *)kVTPixelTransferPropertyKey_ScalingMode: (__bridge NSString *)kVTScalingMode_Letterbox});
    REQUIRE(set(s, kVTCompressionPropertyKey_ColorPrimaries, (__bridge NSString *)prim[c.primaries]));
    REQUIRE(set(s, kVTCompressionPropertyKey_TransferFunction, (__bridge NSString *)transfer[c.transfer]));
    if (c.matrix) REQUIRE(set(s, kVTCompressionPropertyKey_YCbCrMatrix, (__bridge NSString *)matrix[c.matrix]));
    if (prores(c.codec)) return 0;
    if (c.codec == 'avc1') {
        NSString *family = c.profile == 66 ? @"Baseline" : c.profile == 77 ? @"Main" : @"High";
        NSString *level = c.level ? [NSString stringWithFormat:@"%u_%u", c.level/10, c.level%10] : @"AutoLevel";
        REQUIRE(set(s, kVTCompressionPropertyKey_ProfileLevel,
                    c.profile == 66 && !c.level ? (__bridge NSString *)kVTProfileLevel_H264_ConstrainedBaseline_AutoLevel :
                    [NSString stringWithFormat:@"H264_%@_%@", family, level]));
    } else if (c.codec == 'hvc1') {
        bool ten = c.format == 'x420' || c.format == 'xf20';
        REQUIRE(set(s, kVTCompressionPropertyKey_ProfileLevel, (__bridge NSString *)(ten ?
            kVTProfileLevel_HEVC_Main10_AutoLevel : kVTProfileLevel_HEVC_Main_AutoLevel)));
    }
    REQUIRE(set(s, kVTCompressionPropertyKey_AllowFrameReordering, c.bframes ? @YES : @NO));
    REQUIRE(set(s, kVTCompressionPropertyKey_MaxKeyFrameInterval, @(c.keyint)));
    REQUIRE(set(s, kVTCompressionPropertyKey_MaxKeyFrameIntervalDuration, @((c.keyint + 0.5) / fps)));
    if (c.mode == QUALITY || c.mode == QVBR)
        REQUIRE(set(s, kVTCompressionPropertyKey_Quality, @(c.quality / 100.0)));
    if (c.mode != QUALITY) REQUIRE(bitrate(s, c.kbps, c.peak, true));
    if (c.transfer == 2 || c.transfer == 3)
        REQUIRE(set(s, kVTCompressionPropertyKey_HDRMetadataInsertionMode, (__bridge NSString *)kVTHDRMetadataInsertionMode_Auto));
    if (mlen) REQUIRE(set(s, kVTCompressionPropertyKey_MasteringDisplayColorVolume, [NSData dataWithBytes:mdcv length:mlen]));
    if (clen) REQUIRE(set(s, kVTCompressionPropertyKey_ContentLightLevelInfo, [NSData dataWithBytes:clli length:clen]));
    uint32_t max_delay = c.bframes ? c.bframes : (c.limit > 2 ? 2u : c.limit - 1u);
    set(s, kVTCompressionPropertyKey_MaxFrameDelayCount, @(max_delay));
    if (c.fast) REQUIRE(hint(s, true));
#undef REQUIRE
    return 0;
}

int32_t blood_vt_open(const Settings *c, const uint8_t *mdcv, size_t mlen, const uint8_t *clli,
                      size_t clen, uint64_t *id) {
    @autoreleasepool {
        if (!c || !id || !c->num || !c->den || !c->limit || c->limit > INPUTS || c->primaries > 3 || c->transfer > 4 ||
            c->matrix > 3 || (mlen && (!mdcv || mlen != 24)) || (clen && (!clli || clen != 4))) return INVALID;
        pthread_once(&once, initialize);
        for (unsigned i = 0; i < SESSIONS; ++i) {
            Entry *e = &entries[i];
            if (pthread_mutex_trylock(&e->owner)) continue;
            if (e->session || e->gen == UINT32_MAX) { pthread_mutex_unlock(&e->owner); continue; }
            Session *s = calloc(1, sizeof(*s));
            if (!s) { pthread_mutex_unlock(&e->owner); return BUSY; }
            atomic_init(&s->waiting, 0);
            s->settings = *c;
            NSDictionary *spec = c->fallback ?
                @{(__bridge NSString *)kVTVideoEncoderSpecification_EnableHardwareAcceleratedVideoEncoder: @YES} :
                @{(__bridge NSString *)kVTVideoEncoderSpecification_RequireHardwareAcceleratedVideoEncoder: @YES};
            NSDictionary *attrs = @{(__bridge NSString *)kCVPixelBufferPixelFormatTypeKey: @(c->format),
                                    (__bridge NSString *)kCVPixelBufferIOSurfacePropertiesKey: @{}};
            OSStatus rc = VTCompressionSessionCreate(NULL, c->width, c->height, c->codec, (__bridge CFDictionaryRef)spec,
                (__bridge CFDictionaryRef)attrs, NULL, complete, s, &s->encoder);
            if (!rc) rc = configure(s, mdcv, mlen, clli, clen);
            if (!rc) rc = VTCompressionSessionPrepareToEncodeFrames(s->encoder);
            if (rc) {
                if (s->encoder) { VTCompressionSessionInvalidate(s->encoder); CFRelease(s->encoder); }
                free(s);
            } else {
                e->session = s;
                *id = ((uint64_t)++e->gen << 32) | i;
            }
            pthread_mutex_unlock(&e->owner);
            return rc == kVTCouldNotFindVideoEncoderErr ? DISABLED : rc ? FAULT : 0;
        }
        return BUSY;
    }
}

int32_t blood_vt_submit(uint64_t id, uint64_t token, int64_t pts, int64_t duration,
                        uint64_t epoch, uint32_t track, bool force) {
    @autoreleasepool {
        Entry *e = acquire(id);
        if (!e) return STALE;
        Session *s = e->session;
        CVPixelBufferRef pb = blood_iosurf_copy_pixel_buffer(token);
        int result = 0;
        if (!pb || CVPixelBufferGetWidth(pb) != s->settings.width ||
            CVPixelBufferGetHeight(pb) != s->settings.height ||
            CVPixelBufferGetPixelFormatType(pb) != s->settings.format || duration <= 0) result = INVALID;
        if (s->has_epoch && epoch < s->epoch) result = -6;
        Input *in = NULL;
        os_unfair_lock_lock(&bank_lock);
        if (!result && (s->inflight >= s->settings.limit || s->inflight + s->done >= INPUTS)) result = BUSY;
        if (!result) {
            for (unsigned i = 0; i < INPUTS; ++i) {
                if (!s->inputs[i].picture) { in = &s->inputs[i]; break; }
            }
            Packet *picture = reserve(id), *config = reserve(id);
            if (!in || !picture || !config) {
                if (picture) picture->state = FREE;
                if (config) config->state = FREE;
                result = BUSY;
            } else {
                *in = (Input){token, epoch, pts, duration, track, picture, config};
                ++s->inflight;
            }
        }
        os_unfair_lock_unlock(&bank_lock);
        if (!result) {
            NSDictionary *props = force || s->force || (s->has_epoch && s->epoch != epoch)
                ? @{(__bridge NSString *)kVTEncodeFrameOptionKey_ForceKeyFrame: @YES} : nil;
            OSStatus rc = VTCompressionSessionEncodeFrame(s->encoder, pb, CMTimeMake(pts, TIMESCALE),
                CMTimeMake(duration, TIMESCALE), (__bridge CFDictionaryRef)props, in, NULL);
            if (rc) {
                os_unfair_lock_lock(&bank_lock);
                s->status = rc;
                if (in->picture) {
                    in->picture->state = in->config->state = FREE;
                    in->picture = NULL;
                    --s->inflight;
                    result = FAULT;
                }
                os_unfair_lock_unlock(&bank_lock);
            } else { s->force = false; s->has_epoch = true; s->epoch = epoch; }
        }
        if (pb) CFRelease(pb);
        pthread_mutex_unlock(&e->owner);
        return result;
    }
}

int32_t blood_vt_poll(uint64_t id, Output *out) {
    Entry *e = acquire(id);
    if (!e) return STALE;
    Session *s = e->session;
    os_unfair_lock_lock(&bank_lock);
    int result = s->status ? FAULT : 0;
    if (s->count) {
        Packet *p = s->queue[s->head];
        p->state = LEASED;
        *out = p->out;
        s->head = (s->head + 1) % SLOTS;
        --s->count;
        result = 1;
    }
    os_unfair_lock_unlock(&bank_lock);
    pthread_mutex_unlock(&e->owner);
    return result;
}

// Hold the generation owner across the wait, never the packet lock. The
// callback cannot miss a waiter: it either published a completion already
// or changes the value checked atomically by the kernel before sleeping.
bool blood_vt_wait_surface(uint64_t id, uint32_t timeout_ms) {
    Entry *e = acquire(id);
    if (!e) return false;
    Session *s = e->session;
    os_unfair_lock_lock(&bank_lock);
    if (!s->done && s->inflight && timeout_ms) {
        atomic_store_explicit(&s->waiting, 1, memory_order_relaxed);
        os_unfair_lock_unlock(&bank_lock);
        os_sync_wait_on_address_with_timeout(&s->waiting, 1, sizeof s->waiting,
            OS_SYNC_WAIT_ON_ADDRESS_NONE, OS_CLOCK_MACH_ABSOLUTE_TIME,
            (uint64_t)timeout_ms * 1000000);
        os_unfair_lock_lock(&bank_lock);
        atomic_store_explicit(&s->waiting, 0, memory_order_relaxed);
    }
    bool ready = s->done != 0;
    os_unfair_lock_unlock(&bank_lock);
    pthread_mutex_unlock(&e->owner);
    return ready;
}

bool blood_vt_completed(uint64_t id, uint64_t *token) {
    Entry *e = acquire(id);
    if (!e) return false;
    Session *s = e->session;
    os_unfair_lock_lock(&bank_lock);
    bool found = s->done != 0;
    if (found) {
        *token = s->completed[s->first];
        s->first = (s->first + 1) % INPUTS;
        --s->done;
    }
    os_unfair_lock_unlock(&bank_lock);
    pthread_mutex_unlock(&e->owner);
    return found;
}

uint64_t blood_vt_config(uint64_t id, uint8_t *dst, size_t n) {
    Entry *e = acquire(id);
    if (!e) return 0;
    os_unfair_lock_lock(&bank_lock);
    CFTypeRef ref = e->session->record ? CFRetain(e->session->record) : NULL;
    os_unfair_lock_unlock(&bank_lock);
    pthread_mutex_unlock(&e->owner);
    uint64_t bytes = read_ref(ref, dst, n);
    if (ref) CFRelease(ref);
    return bytes;
}

int32_t blood_vt_status(uint64_t id) {
    Entry *e = acquire(id);
    if (!e) return kVTInvalidSessionErr;
    os_unfair_lock_lock(&bank_lock);
    OSStatus rc = e->session->status;
    os_unfair_lock_unlock(&bank_lock);
    pthread_mutex_unlock(&e->owner);
    return rc;
}

int32_t blood_vt_control(uint64_t id, uint32_t op, uint32_t value) {
    @autoreleasepool {
        Entry *e = acquire(id);
        if (!e) return STALE;
        Session *s = e->session;
        OSStatus rc = 0;
        switch (op) {
            case 0: s->force = true; break;
            case 1: {
                if (!value || prores(s->settings.codec)) { pthread_mutex_unlock(&e->owner); return INVALID; }
                uint32_t peak = s->settings.mode == VBR && s->settings.peak > value ? s->settings.peak : value;
                rc = bitrate(s, value, peak, false);
                if (!rc) { s->settings.kbps = value; s->settings.peak = peak; }
                break;
            }
            case 2: rc = hint(s, value != 0); break;
            case 3: rc = VTCompressionSessionCompleteFrames(s->encoder, kCMTimeInvalid); break;
            default: pthread_mutex_unlock(&e->owner); return INVALID;
        }
        os_unfair_lock_lock(&bank_lock);
        if (rc) s->status = rc;
        if (op == 3 && s->status) rc = s->status;
        os_unfair_lock_unlock(&bank_lock);
        pthread_mutex_unlock(&e->owner);
        return rc ? FAULT : 0;
    }
}

void blood_vt_close(uint64_t id) {
    @autoreleasepool {
        Entry *e = acquire(id);
        if (!e) return;
        Session *s = e->session;
        VTCompressionSessionCompleteFrames(s->encoder, kCMTimeInvalid);
        VTCompressionSessionInvalidate(s->encoder);
        CFRelease(s->encoder);
        os_unfair_lock_lock(&bank_lock);
        for (unsigned i = 0; i < INPUTS; ++i) {
            Input *in = &s->inputs[i];
            if (in->picture) in->picture->state = in->config->state = FREE;
        }
        for (unsigned i = 0; i < s->count; ++i) {
            Packet *p = s->queue[(s->head + i) % SLOTS];
            CFRelease(p->payload);
            p->state = FREE;
            p->payload = NULL;
        }
        os_unfair_lock_unlock(&bank_lock);
        if (s->record) CFRelease(s->record);
        if (s->format) CFRelease(s->format);
        free(s);
        e->session = NULL;
        pthread_mutex_unlock(&e->owner);
    }
}
