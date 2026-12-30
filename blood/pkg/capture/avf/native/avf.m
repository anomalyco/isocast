#import <Foundation/Foundation.h>
#import <CoreMedia/CoreMedia.h>
#import <CoreVideo/CoreVideo.h>
#import <IOSurface/IOSurface.h>
#include <stdint.h>
#include <time.h>
#import <AVFoundation/AVFoundation.h>

/* Registry ABI from frame.iosurface. An external bank owns one retain per lease. */
extern int32_t blood_iosurf_alloc_bank(uint16_t, uint16_t, uint32_t, uint32_t, uint32_t, uint32_t);
extern int32_t blood_iosurf_free_bank(uint16_t);
extern int32_t blood_iosurf_bind_external(uint64_t, CVPixelBufferRef);
extern int32_t blood_iosurf_unbind(uint64_t);

enum { Slots = 64, External = 2, FirstBank = 0xe000, Ticks = 141120000 };
typedef struct {
    uint32_t width, height, num, den, flags, idLen, nameLen;
    uint8_t uid[512], name[512];
} Device;
typedef struct {
    uint64_t token, epoch;
    int64_t pts, duration;
    uint32_t width, height, discontinuity;
} Sample;
typedef struct {
    uint64_t captured, dropped;
    int64_t last;
    uint32_t stale, offline;
} Health;
typedef struct {
    Sample sample;
    bool queued;
} Slot;

static uint32_t text(NSString *s, uint8_t *dst, size_t cap) {
    NSData *data = [s dataUsingEncoding:NSUTF8StringEncoding];
    if (!data.length || data.length > cap) return 0;
    memcpy(dst, data.bytes, data.length);
    return (uint32_t)data.length;
}

uint32_t blood_avf_permission_status(void) {
    @autoreleasepool {
        return (uint32_t)[AVCaptureDevice authorizationStatusForMediaType:AVMediaTypeVideo];
    }
}

/* Explicit opt-in only. A missing usage description would terminate a host. */
int32_t blood_avf_request_permission(void) {
    @autoreleasepool {
        if (blood_avf_permission_status() == AVAuthorizationStatusAuthorized) return 0;
        if (blood_avf_permission_status() != AVAuthorizationStatusNotDetermined ||
            ![NSBundle.mainBundle objectForInfoDictionaryKey:@"NSCameraUsageDescription"]) return -4;
        [AVCaptureDevice requestAccessForMediaType:AVMediaTypeVideo completionHandler:^(BOOL granted) {
            (void)granted;
        }];
        return 0;
    }
}

static NSArray<AVCaptureDevice *> *devices(void) {
    NSArray *types = @[AVCaptureDeviceTypeBuiltInWideAngleCamera, AVCaptureDeviceTypeExternal,
                       AVCaptureDeviceTypeContinuityCamera, AVCaptureDeviceTypeDeskViewCamera];
    return [AVCaptureDeviceDiscoverySession discoverySessionWithDeviceTypes:types
        mediaType:AVMediaTypeVideo position:AVCaptureDevicePositionUnspecified].devices;
}

int32_t blood_avf_list_devices(Device *out, size_t cap) {
    @autoreleasepool {
        NSString *primary = [AVCaptureDevice defaultDeviceWithMediaType:AVMediaTypeVideo].uniqueID;
        int32_t n = 0;
        for (AVCaptureDevice *camera in devices()) {
            if ((size_t)n >= cap) return -3;
            Device *d = out + n;
            *d = (Device){0};
            d->idLen = text(camera.uniqueID, d->uid, sizeof d->uid);
            if (!d->idLen) return -3;
            d->nameLen = text(camera.localizedName, d->name, sizeof d->name);
            d->flags = [camera.uniqueID isEqualToString:primary] ? 1 : 0;
            CMTime best = kCMTimeInvalid;
            for (AVCaptureDeviceFormat *f in camera.formats) {
                CMVideoDimensions size = CMVideoFormatDescriptionGetDimensions(f.formatDescription);
                if (size.width <= 0 || size.height <= 0) continue;
                uint64_t pixels = (uint64_t)size.width * size.height;
                for (AVFrameRateRange *r in f.videoSupportedFrameRateRanges) {
                    CMTime t = r.minFrameDuration;
                    if (!CMTIME_IS_NUMERIC(t) || t.value <= 0 || t.value > UINT32_MAX) continue;
                    uint64_t area = (uint64_t)d->width * d->height;
                    if (pixels < area || (pixels == area && CMTimeCompare(t, best) >= 0)) continue;
                    d->width = size.width; d->height = size.height; best = t;
                    d->num = t.timescale; d->den = (uint32_t)t.value;
                }
            }
            if (CMTIME_IS_VALID(best)) ++n;
        }
        return n;
    }
}

@interface BloodAVFSource : NSObject <AVCaptureVideoDataOutputSampleBufferDelegate> {
@public
    uint64_t handle, epoch, lastUpdate;
    uint16_t bank, capacity, head, count, fifo[Slots];
    Slot slots[Slots];
    OSType format;
    CMTime interval, cutoff;
    Health health;
    BOOL closed, paused, disconnected, gap;
    dispatch_queue_t queue;
    AVCaptureSession *session;
    AVCaptureVideoDataOutput *output;
}
- (void)disconnect;
- (void)discardQueued;
- (void)stop;
@end

/* Slots survive reopen in the generation table only. Never reissue an old token. */
static BloodAVFSource *sources[Slots];
static uint32_t generations[Slots][Slots], incarnations[Slots];

static BloodAVFSource *lookup(uint64_t key) {
    uint32_t index = (uint32_t)key;
    if (index >= Slots) return nil;
    @synchronized (BloodAVFSource.class) {
        BloodAVFSource *s = sources[index];
        return s && s->handle == key ? s : nil;
    }
}

static BloodAVFSource *reserve(uint16_t capacity, OSType format, CMTime interval, uint64_t epoch) {
    if (!capacity || capacity > Slots) return nil;
    @synchronized (BloodAVFSource.class) {
        for (uint32_t i = 0; i < Slots; ++i) {
            if (sources[i] || incarnations[i] == UINT32_MAX) continue;
            int rc = blood_iosurf_alloc_bank(FirstBank + i, capacity, 0, 0, 0, External);
            if (rc == -2) continue;
            if (rc) return nil;
            BloodAVFSource *s = [BloodAVFSource new];
            s->handle = ((uint64_t)++incarnations[i] << 32) | i;
            s->bank = FirstBank + i;
            s->capacity = capacity;
            s->format = format;
            s->interval = interval;
            s->epoch = epoch;
            s->lastUpdate = clock_gettime_nsec_np(CLOCK_MONOTONIC);
            s->queue = dispatch_queue_create("blood.capture.avf", DISPATCH_QUEUE_SERIAL);
            sources[i] = s;
            return s;
        }
        return nil;
    }
}

static void unbind(Slot *slot) {
    blood_iosurf_unbind(slot->sample.token);

    *slot = (Slot){0};
}

/* Serial delegate queue. Leased slots cannot be recycled by a cut or pause. */
static void on_sample_buffer(BloodAVFSource *s, CMSampleBufferRef buffer) {
    if (!buffer || !CMSampleBufferIsValid(buffer) || !CMSampleBufferDataIsReady(buffer)) return;
    CVPixelBufferRef pb = CMSampleBufferGetImageBuffer(buffer);
    CMTime pts = CMSampleBufferGetPresentationTimeStamp(buffer);
    CMClockRef clock = s->session.synchronizationClock;
    if (clock && CMTIME_IS_NUMERIC(pts)) pts = CMSyncConvertTime(pts, clock, CMClockGetHostTimeClock());
    @synchronized (s) {
        if (s->closed || s->paused || s->health.offline) return;
        if (!pb || CVPixelBufferGetPixelFormatType(pb) != s->format ||
            !CVPixelBufferGetIOSurface(pb) || !CMTIME_IS_NUMERIC(pts) ||
            (CMTIME_IS_VALID(s->cutoff) && CMTimeCompare(pts, s->cutoff) < 0)) {
            ++s->health.dropped; s->gap = YES; return;
        }
        uint32_t *gen = generations[s->bank - FirstBank];
        uint16_t i = 0;
        while (i < s->capacity && (s->slots[i].sample.token || gen[i] == UINT32_MAX)) ++i;
        if (i == s->capacity) { ++s->health.dropped; s->gap = YES; return; }
        uint64_t token = ((uint64_t)s->bank << 48) | ((uint64_t)i << 32) | ++gen[i];
        int rc = blood_iosurf_bind_external(token, pb);
        if (rc) { ++s->health.dropped; s->gap = YES; return; }
        CMTime duration = CMSampleBufferGetDuration(buffer);
        if (!CMTIME_IS_NUMERIC(duration) || duration.value <= 0) duration = s->interval;
        Slot *slot = &s->slots[i];
        slot->sample = (Sample){token, s->epoch,
            CMTimeConvertScale(pts, Ticks, kCMTimeRoundingMethod_RoundTowardNegativeInfinity).value,
            CMTimeConvertScale(duration, Ticks, kCMTimeRoundingMethod_RoundTowardNegativeInfinity).value,
            (uint32_t)CVPixelBufferGetWidth(pb), (uint32_t)CVPixelBufferGetHeight(pb), s->gap};
        slot->queued = true;

        s->fifo[(s->head + s->count++) % Slots] = i;
        s->gap = NO;
        ++s->health.captured;
        s->health.last = slot->sample.pts;
        s->lastUpdate = clock_gettime_nsec_np(CLOCK_MONOTONIC);
    }
}

@implementation BloodAVFSource
- (void)discardQueued {
    while (count) {
        unbind(&slots[fifo[head]]);
        head = (head + 1) % Slots;
        --count;
        ++health.dropped;
    }
    gap = YES;
}
- (void)disconnect {
    @synchronized (self) {
        if (closed || health.offline) return;
        [self discardQueued];
        health.offline = 1;
        disconnected = YES;
    }
}
- (void)captureOutput:(AVCaptureOutput *)sender didOutputSampleBuffer:(CMSampleBufferRef)buffer
       fromConnection:(AVCaptureConnection *)connection {
    @autoreleasepool { on_sample_buffer(self, buffer); }
}
- (void)captureOutput:(AVCaptureOutput *)sender didDropSampleBuffer:(CMSampleBufferRef)buffer
       fromConnection:(AVCaptureConnection *)connection {
    @synchronized (self) {
        if (!closed && !paused) { ++health.dropped; gap = YES; }
    }
}
- (void)lostDevice:(NSNotification *)note { [self disconnect]; }
- (void)stop {
    [NSNotificationCenter.defaultCenter removeObserver:self];
    [output setSampleBufferDelegate:nil queue:NULL];
    [session stopRunning];
}
@end

int32_t blood_avf_poll(uint64_t key, Sample *out) {
    @autoreleasepool {
        BloodAVFSource *s = lookup(key);
        if (!s || !out) return -1;
        @synchronized (s) {
            if (s->closed) return -1;
            if (s->disconnected) { s->disconnected = NO; return 2; }
            if (!s->count || s->paused) return 0;
            Slot *slot = &s->slots[s->fifo[s->head]];
            s->head = (s->head + 1) % Slots;
            --s->count;
            slot->queued = false;
            *out = slot->sample;
            return 1;
        }
    }
}

int32_t blood_avf_release(uint64_t key, uint64_t token) {
    @autoreleasepool {
        BloodAVFSource *s = lookup(key);
        if (!s) return -1;
        @synchronized (s) {
            uint16_t i = token >> 32;
            if (s->closed) return -1;
            if (!token || i >= s->capacity || s->slots[i].queued ||
                s->slots[i].sample.token != token) return -2;
            unbind(&s->slots[i]);
            return 0;
        }
    }
}

int32_t blood_avf_health(uint64_t key, Health *out) {
    @autoreleasepool {
        BloodAVFSource *s = lookup(key);
        if (!s || !out) return -1;
        @synchronized (s) {
            if (s->closed) return -1;
            *out = s->health;
            uint64_t elapsed = clock_gettime_nsec_np(CLOCK_MONOTONIC) - s->lastUpdate;
            out->stale = (uint32_t)MIN(elapsed / NSEC_PER_MSEC, UINT32_MAX);
            return 0;
        }
    }
}

/* A queue barrier orders the cut after callbacks already submitted. Reject
 * old host timestamps too: the framework may deliver a pre-cut image later. */
static int32_t cut(uint64_t key, uint64_t epoch, int pause) {
    @autoreleasepool {
        BloodAVFSource *s = lookup(key);
        if (!s) return -1;
        CMTime now = CMClockGetTime(CMClockGetHostTimeClock());
        __block int rc = 0;
        dispatch_sync(s->queue, ^{
            @synchronized (s) {
                if (s->closed) { rc = -1; return; }
                if (pause < 0) {
                    if (epoch <= s->epoch) return;
                    s->epoch = epoch;
                } else {
                    if (s->paused == (pause != 0)) return;
                    s->paused = pause != 0;
                }
                s->cutoff = now;
                [s discardQueued];
            }
        });
        return rc;
    }
}

int32_t blood_avf_set_epoch(uint64_t key, uint64_t epoch) { return cut(key, epoch, -1); }
int32_t blood_avf_set_paused(uint64_t key, uint32_t paused) { return cut(key, 0, !!paused); }

void blood_avf_close(uint64_t key) {
    @autoreleasepool {
        BloodAVFSource *s = lookup(key);
        if (!s) return;
        @synchronized (s) {
            if (s->closed) return;
            s->closed = YES;
            for (uint16_t i = 0; i < s->capacity; ++i)
                if (s->slots[i].sample.token) unbind(&s->slots[i]);
            s->count = 0;
        }
        [s stop];
        @synchronized (BloodAVFSource.class) {
            blood_iosurf_free_bank(s->bank);
            sources[s->bank - FirstBank] = nil;
        }
    }
}

static AVCaptureDeviceFormat *selectFormat(AVCaptureDevice *camera, uint32_t width, uint32_t height,
                                            CMTime interval) {
    for (AVCaptureDeviceFormat *f in camera.formats) {
        CMVideoDimensions size = CMVideoFormatDescriptionGetDimensions(f.formatDescription);
        if (size.width != (int32_t)width || size.height != (int32_t)height) continue;
        for (AVFrameRateRange *r in f.videoSupportedFrameRateRanges)
            if (CMTimeCompare(interval, r.minFrameDuration) >= 0 &&
                CMTimeCompare(interval, r.maxFrameDuration) <= 0) return f;
    }
    return nil;
}

static BOOL configure(BloodAVFSource *s, AVCaptureDevice *camera, AVCaptureDeviceFormat *selected) {
    NSError *error = nil;
    AVCaptureDeviceInput *input = [AVCaptureDeviceInput deviceInputWithDevice:camera error:&error];
    if (!input) return NO;
    AVCaptureSession *session = s->session = [AVCaptureSession new];
    AVCaptureVideoDataOutput *output = s->output = [AVCaptureVideoDataOutput new];
    [session beginConfiguration];
    @try {
        if (![session canAddInput:input]) return NO;
        [session addInput:input];
        if (![session canAddOutput:output]) return NO;
        [session addOutput:output];
        if (![camera lockForConfiguration:&error]) return NO;
        @try {
            camera.activeFormat = selected;
            camera.activeVideoMinFrameDuration = s->interval;
            camera.activeVideoMaxFrameDuration = s->interval;
        } @finally { [camera unlockForConfiguration]; }
        if (![output.availableVideoCVPixelFormatTypes containsObject:@(s->format)]) return NO;
        output.alwaysDiscardsLateVideoFrames = YES;
        output.videoSettings = @{(id)kCVPixelBufferPixelFormatTypeKey: @(s->format),
                                 (id)kCVPixelBufferIOSurfacePropertiesKey: @{}};
        [output setSampleBufferDelegate:s queue:s->queue];
    } @finally { [session commitConfiguration]; }
    NSNotificationCenter *center = NSNotificationCenter.defaultCenter;
    [center addObserver:s selector:@selector(lostDevice:) name:AVCaptureDeviceWasDisconnectedNotification object:camera];
    [center addObserver:s selector:@selector(lostDevice:) name:AVCaptureSessionRuntimeErrorNotification object:session];
    [session startRunning];
    return session.running && camera.connected;
}

int32_t blood_avf_open(const uint8_t *uidBytes, size_t len, uint32_t width, uint32_t height,
                       uint32_t num, uint32_t den, uint32_t format, uint16_t capacity,
                       uint64_t epoch, uint64_t *key) {
    @autoreleasepool {
        if (blood_avf_permission_status() != AVAuthorizationStatusAuthorized) return -4;
        if (!key || !len || !num || num > INT32_MAX || !den || !width || !height ||
            !capacity || capacity > Slots) return -2;
        NSString *uid = [[NSString alloc] initWithBytes:uidBytes length:len encoding:NSUTF8StringEncoding];
        AVCaptureDevice *device = nil;
        for (AVCaptureDevice *d in devices()) if ([uid isEqualToString:d.uniqueID]) { device = d; break; }
        if (!device) return -1;
        CMTime interval = CMTimeMake(den, (int32_t)num);
        AVCaptureDeviceFormat *selected = selectFormat(device, width, height, interval);
        if (!selected) return -2;
        BloodAVFSource *s = reserve(capacity, format, interval, epoch);
        if (!s) return -3;
        BOOL ok = NO;
        @try { ok = configure(s, device, selected); }
        @catch (NSException *error) { (void)error; }
        if (!ok) { blood_avf_close(s->handle); return -2; }
        *key = s->handle;
        return 0;
    }
}
