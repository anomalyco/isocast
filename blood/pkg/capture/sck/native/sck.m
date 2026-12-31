#import <Foundation/Foundation.h>
#import <CoreMedia/CoreMedia.h>
#import <CoreVideo/CoreVideo.h>
#import <IOSurface/IOSurface.h>
#include <stdint.h>
#include <time.h>
#import <ScreenCaptureKit/ScreenCaptureKit.h>
#import <VideoToolbox/VideoToolbox.h>
#include <unistd.h>

/* Registry ABI from frame.iosurface. An external bank owns one retain per lease. */
extern int32_t blood_iosurf_alloc_bank(uint16_t, uint16_t, uint32_t, uint32_t, uint32_t, uint32_t);
extern int32_t blood_iosurf_free_bank(uint16_t);
extern int32_t blood_iosurf_bind_external(uint64_t, CVPixelBufferRef);
extern int32_t blood_iosurf_unbind(uint64_t);

enum { Slots = 64, External = 2, FirstBank = 0xf000, Ticks = 141120000 };
typedef struct {
    uint32_t width, height, num, den, flags, idLen, nameLen, bundleLen;
    uint8_t uid[512], name[512], bundle[256];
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
    bool borrowed;
} Slot;

static uint32_t text(NSString *s, uint8_t *dst, size_t cap) {
    NSData *data = [s dataUsingEncoding:NSUTF8StringEncoding];
    if (!data.length || data.length > cap) return 0;
    memcpy(dst, data.bytes, data.length);
    return (uint32_t)data.length;
}

uint32_t blood_sck_permission_status(void) { return CGPreflightScreenCaptureAccess() ? 1 : 0; }

static SCShareableContent *content(void) {
    if (!CGPreflightScreenCaptureAccess()) return nil;
    dispatch_semaphore_t done = dispatch_semaphore_create(0);
    __block SCShareableContent *result;
    [SCShareableContent getShareableContentExcludingDesktopWindows:YES onScreenWindowsOnly:NO
        completionHandler:^(SCShareableContent *value, NSError *error) {
            if (!error) result = value;
            dispatch_semaphore_signal(done);
        }];
    if (dispatch_semaphore_wait(done, dispatch_time(DISPATCH_TIME_NOW, 2 * NSEC_PER_SEC))) return nil;
    return result;
}

static void refresh(Device *d, double fps) {
    if (!(fps > 0 && fps <= 1000)) fps = 60;
    double ntsc = round(fps * 1001 / 1000) * 1000;
    if (fabs(fps * 1001 - ntsc) < 0.6) {
        d->num = (uint32_t)ntsc; d->den = 1001;
    } else {
        d->num = (uint32_t)llround(fps * 1000000); d->den = 1000000;
    }
}

/* Decimal CG display IDs are interchangeable with display.calayer screen IDs.
 * The optional SC query never gates basic display enumeration. */
int32_t blood_sck_list_devices(Device *out, size_t cap) {
    @autoreleasepool {
        CGDirectDisplayID ids[64];
        uint32_t n = 0;
        if (CGGetActiveDisplayList(64, ids, &n) != kCGErrorSuccess) return -1;
        if (n > cap) return -3;
        for (uint32_t i = 0; i < n; ++i) {
            CGDirectDisplayID id = ids[i];
            Device *d = out + i;
            *d = (Device){0};
            d->idLen = text(@(id).stringValue, d->uid, sizeof d->uid);
            NSString *label = [@"Display " stringByAppendingString:@(id).stringValue];
            d->nameLen = text(label, d->name, sizeof d->name);
            d->flags = CGDisplayIsMain(id) ? 1 : 0;
            CGDisplayModeRef mode = CGDisplayCopyDisplayMode(id);
            d->width = (uint32_t)(mode ? CGDisplayModeGetPixelWidth(mode) : CGDisplayPixelsWide(id));
            d->height = (uint32_t)(mode ? CGDisplayModeGetPixelHeight(mode) : CGDisplayPixelsHigh(id));
            refresh(d, mode ? CGDisplayModeGetRefreshRate(mode) : 0);
            if (mode) CGDisplayModeRelease(mode);
        }
        for (SCWindow *w in content().windows) {
            if (!w.windowID || w.windowLayer != 0 || CGRectIsEmpty(w.frame)) continue;
            if (n >= cap) return -3;
            Device *d = out + n++;
            *d = (Device){0};
            d->flags = 2;
            NSString *uid = [@"window:" stringByAppendingString:@(w.windowID).stringValue];
            NSString *name = w.title.length ? w.title : w.owningApplication.applicationName;
            d->idLen = text(uid, d->uid, sizeof d->uid);
            d->nameLen = text(name, d->name, sizeof d->name);
            d->bundleLen = text(w.owningApplication.bundleIdentifier, d->bundle, sizeof d->bundle);
            d->width = (uint32_t)ceil(w.frame.size.width);
            d->height = (uint32_t)ceil(w.frame.size.height);
            refresh(d, 60);
        }
        return (int32_t)n;
    }
}

@interface BloodSCKSource : NSObject <SCStreamOutput, SCStreamDelegate> {
@public
    uint64_t handle, epoch, lastUpdate;
    uint16_t bank, capacity, head, count, fifo[Slots];
    Slot slots[Slots];
    OSType format;
    CMTime interval, cutoff;
    Health health;
    BOOL closed, paused, disconnected, gap;
    dispatch_queue_t queue;
    SCStream *capture;
    uint16_t borrowed;
    CVPixelBufferPoolRef pool;
    VTPixelTransferSessionRef transfer;
}
- (void)disconnect;
- (void)discardQueued;
- (void)stop;
@end

/* Slots survive reopen in the generation table only. Never reissue an old token. */
static BloodSCKSource *sources[Slots];
static uint32_t generations[Slots][Slots], incarnations[Slots];

static BloodSCKSource *lookup(uint64_t key) {
    uint32_t index = (uint32_t)key;
    if (index >= Slots) return nil;
    @synchronized (BloodSCKSource.class) {
        BloodSCKSource *s = sources[index];
        return s && s->handle == key ? s : nil;
    }
}

static BloodSCKSource *reserve(uint16_t capacity, OSType format, CMTime interval, uint64_t epoch) {
    if (!capacity || capacity > Slots) return nil;
    @synchronized (BloodSCKSource.class) {
        for (uint32_t i = 0; i < Slots; ++i) {
            if (sources[i] || incarnations[i] == UINT32_MAX) continue;
            int rc = blood_iosurf_alloc_bank(FirstBank + i, capacity, 0, 0, 0, External);
            if (rc == -2) continue;
            if (rc) return nil;
            BloodSCKSource *s = [BloodSCKSource new];
            s->handle = ((uint64_t)++incarnations[i] << 32) | i;
            s->bank = FirstBank + i;
            s->capacity = capacity;
            s->format = format;
            s->interval = interval;
            s->epoch = epoch;
            s->lastUpdate = clock_gettime_nsec_np(CLOCK_MONOTONIC);
            s->queue = dispatch_queue_create("blood.capture.sck", DISPATCH_QUEUE_SERIAL);
            sources[i] = s;
            return s;
        }
        return nil;
    }
}

static void unbind(BloodSCKSource *s, Slot *slot) {
    blood_iosurf_unbind(slot->sample.token);
    if (slot->borrowed) --s->borrowed;
    *slot = (Slot){0};
}

/* Keep four of the stream's eight buffers available to the producer. The
 * pool caps outstanding copies, including any still retained downstream. */
static CVPixelBufferRef spill(BloodSCKSource *s, CVPixelBufferRef src) {
    if (s->capacity <= 4) return NULL;
    if (!s->transfer && VTPixelTransferSessionCreate(NULL, &s->transfer)) return NULL;
    if (!s->pool) {
        NSDictionary *attrs = @{
            (id)kCVPixelBufferWidthKey: @(CVPixelBufferGetWidth(src)),
            (id)kCVPixelBufferHeightKey: @(CVPixelBufferGetHeight(src)),
            (id)kCVPixelBufferPixelFormatTypeKey: @(s->format),
            (id)kCVPixelBufferIOSurfacePropertiesKey: @{}
        };
        if (CVPixelBufferPoolCreate(NULL, NULL, (__bridge CFDictionaryRef)attrs, &s->pool)) return NULL;
    }
    NSDictionary *limit = @{(id)kCVPixelBufferPoolAllocationThresholdKey: @(s->capacity - 4)};
    CVPixelBufferRef dst = NULL;
    if (CVPixelBufferPoolCreatePixelBufferWithAuxAttributes(NULL, s->pool,
        (__bridge CFDictionaryRef)limit, &dst)) return NULL;
    if (CVPixelBufferGetWidth(dst) != CVPixelBufferGetWidth(src) ||
        CVPixelBufferGetHeight(dst) != CVPixelBufferGetHeight(src) ||
        VTPixelTransferSessionTransferImage(s->transfer, src, dst)) {
        CVPixelBufferRelease(dst);
        return NULL;
    }
    CVBufferPropagateAttachments(src, dst);
    return dst;
}
/* Serial delegate queue. Leased slots cannot be recycled by a cut or pause. */
static void on_sample_buffer(BloodSCKSource *s, CMSampleBufferRef buffer) {
    if (!buffer || !CMSampleBufferIsValid(buffer) || !CMSampleBufferDataIsReady(buffer)) return;
    CVPixelBufferRef pb = CMSampleBufferGetImageBuffer(buffer);
    CMTime pts = CMSampleBufferGetPresentationTimeStamp(buffer);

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
        bool borrow = s->borrowed < 4;
        CVPixelBufferRef image = borrow ? pb : spill(s, pb);
        int rc = image ? blood_iosurf_bind_external(token, image) : -1;
        if (!borrow && image) CVPixelBufferRelease(image);
        if (rc) { ++s->health.dropped; s->gap = YES; return; }
        CMTime duration = CMSampleBufferGetDuration(buffer);
        if (!CMTIME_IS_NUMERIC(duration) || duration.value <= 0) duration = s->interval;
        Slot *slot = &s->slots[i];
        slot->sample = (Sample){token, s->epoch,
            CMTimeConvertScale(pts, Ticks, kCMTimeRoundingMethod_RoundTowardNegativeInfinity).value,
            CMTimeConvertScale(duration, Ticks, kCMTimeRoundingMethod_RoundTowardNegativeInfinity).value,
            (uint32_t)CVPixelBufferGetWidth(pb), (uint32_t)CVPixelBufferGetHeight(pb), s->gap};
        slot->queued = true;
    slot->borrowed = borrow;
    if (borrow) ++s->borrowed;
        s->fifo[(s->head + s->count++) % Slots] = i;
        s->gap = NO;
        ++s->health.captured;
        s->health.last = slot->sample.pts;
        s->lastUpdate = clock_gettime_nsec_np(CLOCK_MONOTONIC);
    }
}

@implementation BloodSCKSource
- (void)discardQueued {
    while (count) {
        unbind(self, &slots[fifo[head]]);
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
- (void)stream:(SCStream *)stream didOutputSampleBuffer:(CMSampleBufferRef)buffer
        ofType:(SCStreamOutputType)type {
    @autoreleasepool {
        if (type != SCStreamOutputTypeScreen) return;
        NSArray *info = (__bridge NSArray *)CMSampleBufferGetSampleAttachmentsArray(buffer, false);
        NSNumber *status = info.firstObject[SCStreamFrameInfoStatus];
        if (status.integerValue == SCFrameStatusStopped) { [self disconnect]; return; }
        if (status && status.integerValue != SCFrameStatusComplete) return;
        on_sample_buffer(self, buffer);
    }
}
- (void)stream:(SCStream *)stream didStopWithError:(NSError *)error { [self disconnect]; }
- (void)stop {
    if (capture) {
        dispatch_semaphore_t done = dispatch_semaphore_create(0);
        [capture removeStreamOutput:self type:SCStreamOutputTypeScreen error:NULL];
        [capture stopCaptureWithCompletionHandler:^(NSError *error) {
            (void)error;
            dispatch_semaphore_signal(done);
        }];
        dispatch_semaphore_wait(done, dispatch_time(DISPATCH_TIME_NOW, 2 * NSEC_PER_SEC));
        capture = nil;
    }
    if (transfer) { VTPixelTransferSessionInvalidate(transfer); CFRelease(transfer); transfer = NULL; }
    if (pool) { CVPixelBufferPoolRelease(pool); pool = NULL; }
}
@end

int32_t blood_sck_poll(uint64_t key, Sample *out) {
    @autoreleasepool {
        BloodSCKSource *s = lookup(key);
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

int32_t blood_sck_release(uint64_t key, uint64_t token) {
    @autoreleasepool {
        BloodSCKSource *s = lookup(key);
        if (!s) return -1;
        @synchronized (s) {
            uint16_t i = token >> 32;
            if (s->closed) return -1;
            if (!token || i >= s->capacity || s->slots[i].queued ||
                s->slots[i].sample.token != token) return -2;
            unbind(s, &s->slots[i]);
            return 0;
        }
    }
}

int32_t blood_sck_health(uint64_t key, Health *out) {
    @autoreleasepool {
        BloodSCKSource *s = lookup(key);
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
        BloodSCKSource *s = lookup(key);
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

int32_t blood_sck_set_epoch(uint64_t key, uint64_t epoch) { return cut(key, epoch, -1); }
int32_t blood_sck_set_paused(uint64_t key, uint32_t paused) { return cut(key, 0, !!paused); }

void blood_sck_close(uint64_t key) {
    @autoreleasepool {
        BloodSCKSource *s = lookup(key);
        if (!s) return;
        @synchronized (s) {
            if (s->closed) return;
            s->closed = YES;
            for (uint16_t i = 0; i < s->capacity; ++i)
                if (s->slots[i].sample.token) unbind(s, &s->slots[i]);
            s->count = 0;
        }
        [s stop];
        @synchronized (BloodSCKSource.class) {
            blood_iosurf_free_bank(s->bank);
            sources[s->bank - FirstBank] = nil;
        }
    }
}

/* An embedded helper and its responsible GUI process can have different PIDs.
 * This optional Darwin entry point is unavailable on some hosts. */
extern pid_t responsibility_get_pid_responsible_for_pid(pid_t) __attribute__((weak_import));

static SCContentFilter *filterFor(SCShareableContent *list, NSString *uid, BOOL window,
                                  BOOL excludeSelf, NSSet<NSString *> *bundles) {
    pid_t own = getpid(), owner = own;
    if (excludeSelf && responsibility_get_pid_responsible_for_pid)
        owner = responsibility_get_pid_responsible_for_pid(own);
    NSMutableSet *excluded = [NSMutableSet set];
    if (excludeSelf) {
        [excluded addObject:@(own)];
        if (owner > 0) [excluded addObject:@(owner)];
    }
    for (SCRunningApplication *app in list.applications) {
        for (NSString *bundle in bundles) {
            if (app.bundleIdentifier.length && [bundle caseInsensitiveCompare:app.bundleIdentifier] == NSOrderedSame)
                [excluded addObject:@(app.processID)];
        }
    }
    NSMutableArray *hidden = [NSMutableArray array];
    for (SCRunningApplication *app in list.applications) {
        pid_t pid = app.processID;
        pid_t parent = excluded.count && responsibility_get_pid_responsible_for_pid ?
            responsibility_get_pid_responsible_for_pid(pid) : pid;
        if ([excluded containsObject:@(pid)] || [excluded containsObject:@(parent)]) {
            [hidden addObject:app];
            [excluded addObject:@(pid)];
        }
    }
    if (window) {
        for (SCWindow *w in list.windows) {
            if (![uid isEqualToString:[@"window:" stringByAppendingString:@(w.windowID).stringValue]]) continue;
            SCRunningApplication *app = w.owningApplication;
            if (!app || [excluded containsObject:@(app.processID)] ||
                (app.bundleIdentifier.length && [bundles containsObject:app.bundleIdentifier])) return nil;
            return [[SCContentFilter alloc] initWithDesktopIndependentWindow:w];
        }
    } else {
        for (SCDisplay *d in list.displays)
            if ([uid isEqualToString:@(d.displayID).stringValue]) {
                if (bundles.count) {
                    // A PID denylist becomes unsafe when an excluded app
                    // relaunches. Only admit processes in this snapshot.
                    NSMutableArray *visible = [NSMutableArray array];
                    for (SCRunningApplication *app in list.applications)
                        if (app.bundleIdentifier.length && ![excluded containsObject:@(app.processID)])
                            [visible addObject:app];
                    if (!visible.count) return nil;
                    return [[SCContentFilter alloc] initWithDisplay:d includingApplications:visible exceptingWindows:@[]];
                }
                return [[SCContentFilter alloc] initWithDisplay:d excludingApplications:hidden exceptingWindows:@[]];
            }
    }
    return nil;
}

int32_t blood_sck_open(const uint8_t *device, size_t len, uint32_t width, uint32_t height,
                       uint32_t num, uint32_t den, uint32_t format, uint16_t capacity, uint64_t epoch,
                       uint32_t window, uint32_t excludeSelf, uint32_t cursor,
                       const uint8_t *excluded, size_t bytes, uint64_t *key) {
    @autoreleasepool {
        if (!key || !len || !num || num > INT32_MAX || !den || !width || !height ||
            !capacity || capacity > Slots) return -2;
        SCShareableContent *list = content();
        if (!list) return -4;
        NSString *uid = [[NSString alloc] initWithBytes:device length:len encoding:NSUTF8StringEncoding];
        NSString *ids = [[NSString alloc] initWithBytes:excluded length:bytes encoding:NSUTF8StringEncoding];
        if (!uid || !ids) return -2;
        NSSet *bundles = bytes ? [NSSet setWithArray:[ids componentsSeparatedByString:@"\n"]] : [NSSet set];
        SCContentFilter *filter = filterFor(list, uid, window, excludeSelf, bundles);
        if (!filter) return -1;
        SCStreamConfiguration *cfg = [SCStreamConfiguration new];
        cfg.width = width;
        cfg.height = height;
        cfg.minimumFrameInterval = CMTimeMake(den, (int32_t)num);
        cfg.queueDepth = 8;
        cfg.showsCursor = cursor != 0;
        cfg.capturesAudio = NO;
        cfg.excludesCurrentProcessAudio = excludeSelf != 0;
        cfg.scalesToFit = window != 0;
        cfg.preservesAspectRatio = YES;
        cfg.pixelFormat = format;
        cfg.colorSpaceName = kCGColorSpaceITUR_709;
        if (format != kCVPixelFormatType_32BGRA) cfg.colorMatrix = kCGDisplayStreamYCbCrMatrix_ITU_R_709_2;
        BloodSCKSource *s = reserve(capacity, format, cfg.minimumFrameInterval, epoch);
        if (!s) return -3;
        s->capture = [[SCStream alloc] initWithFilter:filter configuration:cfg delegate:s];
        NSError *error = nil;
        if (![s->capture addStreamOutput:s type:SCStreamOutputTypeScreen sampleHandlerQueue:s->queue error:&error]) {
            blood_sck_close(s->handle);
            return -2;
        }
        dispatch_semaphore_t done = dispatch_semaphore_create(0);
        __block BOOL started = NO;
        [s->capture startCaptureWithCompletionHandler:^(NSError *err) {
            started = !err;
            dispatch_semaphore_signal(done);
        }];
        if (dispatch_semaphore_wait(done, dispatch_time(DISPATCH_TIME_NOW, 5 * NSEC_PER_SEC)) || !started) {
            blood_sck_close(s->handle);
            return -4;
        }
        *key = s->handle;
        return 0;
    }
}
