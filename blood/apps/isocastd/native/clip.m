// Local, self-contained file input. The media thread owns every clip slot;
// blocking AVFoundation opens and loop restarts run off the recording loop so
// neither playback ticks nor Stop wait on decoder preroll.
#import <AVFoundation/AVFoundation.h>
#import <CoreVideo/CoreVideo.h>
#import <ImageIO/ImageIO.h>
#import "webm.h"
#include <math.h>
#include <pthread.h>
#include <pthread/qos.h>
#include <stdbool.h>
#include <stdint.h>
#include <stdlib.h>
#include <string.h>
#include <unistd.h>
#include <errno.h>
#include <fcntl.h>
#include <sys/param.h>
#include <sys/stat.h>
#include <sys/wait.h>
#include <spawn.h>
#include <poll.h>
#include <signal.h>
#include <libproc.h>
#include <sys/resource.h>
#include <time.h>
#include <mach/mach.h>
#include <mach/task_policy.h>

enum {
    // Keep a power-of-two ring larger than the trailing-reader history window
    // so packet overshoot never evicts samples needed by lagging mixers.
    CLIP_HISTORY_SAMPLES = 65536,
    CLIP_CACHE_SAMPLES = 131072,
    CLIP_VIDEO_MIN_STEP = 200,
    CLIP_VIDEO_EXCESS_STEPS = 16,
    CLIP_VIDEO_EXCESS_BYTES = 32 * 1024 * 1024,
    CLIP_VIDEO_EXCESS_US = 8000,
    CLIP_AUDIO_WIN_US = 30000,
    CLIP_AUDIO_NORMAL_WAIT_US = 12000,
    CLIP_AUDIO_OBS_STEPS = 16,
    CLIP_AUDIO_MIN_AVG_FRAMES = 15,
    CLIP_AUDIO_OBS_BAD_BYTES = 4 * 1024 * 1024,
    CLIP_AUDIO_SLOW_WIN_US = 20000,
    CLIP_AUDIO_HEAVY_PCT = 15,
    CLIP_AUDIO_TOTAL_PCT = 70,
    CLIP_AUDIO_LOAD_TTL_US = 100000,
    CLIP_AUDIO_UNMARK_STEPS = 4,
    CLIP_AUDIO_UNMARK_FRAMES = 480,
    CLIP_AUDIO_TH_CLIP_STEPS = 16,
    CLIP_AUDIO_TH_CLIP_US = 1500,
    CLIP_AUDIO_TH_CLIP_BYTES = 2 * 1024 * 1024,
    CLIP_AUDIO_TH_SHARED_STEPS = 48,
    CLIP_AUDIO_TH_SHARED_US = 4000,
    CLIP_AUDIO_TH_SHARED_BYTES = 8 * 1024 * 1024,
    CLIP_AUDIO_DISC_MAX_STEPS = 512,
    CLIP_AUDIO_DISC_MAX_US = 12000,
    CLIP_AUDIO_DISC_MAX_BYTES = 4 * 1024 * 1024,
    CLIP_AUDIO_STALL_US = 5000000,
    CLIP_AUDIO_LOOP_MAX = 96000,
    CLIP_VLOOP_MAX_SAMPLES = 96000,
    CLIP_VLOOP_MAX_FRAMES = 32,
    CLIP_VLOOP_MAX_BYTES = 8 * 1024 * 1024,
    CLIP_PREFETCH_LEAD_SAMPLES = 24000,
    CLIP_BG_WORKERS = 8,
    CLIP_BG_QUEUE_CAP = 48,
    CLIP_BG_MAX_RESTARTS = 2,
    CLIP_SLOW_RESTART_US = 150000,
    CLIP_MAX_COOLDOWN_US = 4000000,
    CLIP_TICK_POLL_BUDGET_US = 6000,
    CLIP_TRACK_AHEAD = 3,
    CLIP_TRACK_AHEAD_MAX = 6,
};
static const size_t CLIP_GLOBAL_VIDEO_MAX_BYTES = 512u * 1024u * 1024u;
static const size_t CLIP_GLOBAL_VLOOP_MAX_BYTES = 64u * 1024u * 1024u;

static uint64_t clipNowUs(void) {
    return clock_gettime_nsec_np(CLOCK_UPTIME_RAW) / 1000u;
}

extern int32_t blood_iosurf_bind_external(uint64_t, CVPixelBufferRef);
extern int32_t blood_iosurf_unbind(uint64_t);
extern int32_t blood_iosurf_free_bank(uint16_t);

typedef struct {
    int64_t pts;
    CVPixelBufferRef pb;
    size_t bytes;
} ClipVLoopFrame;

@class IsoClipFile;

@interface IsoTrack : NSObject {
@public
    AVURLAsset *asset;
    IsoClipFile *file;
    AVAssetReader *reader;
    AVAssetReaderOutput *output;
    id<IsoSampleSource> custom;
    CMSampleBufferRef next;
    dispatch_queue_t q;
    pthread_mutex_t mu;
    pthread_cond_t cv;
    CMSampleBufferRef ring[CLIP_TRACK_AHEAD_MAX];
    unsigned rHead, rCount, aheadCap;
    BOOL running;
    BOOL eof;
    BOOL stopped;
    BOOL pending;
    AVAssetTrack *track;
    NSDictionary *settings;
    int64_t minFrameDur;
    int64_t last;
}
- (BOOL)step;
- (void)prime;
- (void)request;
- (BOOL)poll:(int64_t)ns;
- (BOOL)isDry;
- (BOOL)hasFailed;
- (BOOL)hasSource;
- (void)stop;
@end

// Keep AVFoundation on the exact file we checked. It can seek or restart
// much later, when a directory entry may have been replaced.
@interface IsoClipFile : NSObject <AVAssetResourceLoaderDelegate> {
@public
    int fd;
    off_t size;
    NSURL *url;
    NSString *type;
    NSString *ext;
    BOOL isMkv;
    volatile int cancelled;
}
@end

@implementation IsoClipFile
- (void)dealloc { if (fd >= 0) close(fd); }
- (BOOL)resourceLoader:(AVAssetResourceLoader *)loader
        shouldWaitForLoadingOfRequestedResource:(AVAssetResourceLoadingRequest *)request {
    (void)loader;
    if (![request.request.URL isEqual:url]) return NO;
    if (__atomic_load_n(&cancelled, __ATOMIC_ACQUIRE)) {
        [request finishLoadingWithError:[NSError errorWithDomain:NSPOSIXErrorDomain code:ECANCELED userInfo:nil]];
        return YES;
    }
    AVAssetResourceLoadingContentInformationRequest *info = request.contentInformationRequest;
    info.contentType = type;
    info.contentLength = size;
    info.byteRangeAccessSupported = YES;
    info.entireLengthAvailableOnDemand = YES;
    AVAssetResourceLoadingDataRequest *data = request.dataRequest;
    if (data) {
        off_t pos = data.currentOffset;
        off_t start = data.requestedOffset;
        if (start < 0 || pos < start || pos > size || data.requestedLength < 0) return NO;
        off_t end = size;
        if (!data.requestsAllDataToEndOfResource && data.requestedLength < size-start) {
            end = start + data.requestedLength;
        }
        while (pos < end && !request.cancelled) {
            if (__atomic_load_n(&cancelled, __ATOMIC_ACQUIRE)) {
                [request finishLoadingWithError:[NSError errorWithDomain:NSPOSIXErrorDomain code:ECANCELED userInfo:nil]];
                return YES;
            }
            @autoreleasepool {
                size_t n = (size_t)MIN(end-pos, (off_t)262144);
                void *buf = malloc(n);
                if (!buf) {
                    [request finishLoadingWithError:[NSError errorWithDomain:NSPOSIXErrorDomain code:ENOMEM userInfo:nil]];
                    return YES;
                }
                ssize_t got;
                do {
                    got = pread(fd, buf, n, pos);
                } while (got < 0 && errno == EINTR);
                if (got <= 0) {
                    int err = got < 0 ? errno : EIO;
                    free(buf);
                    [request finishLoadingWithError:[NSError errorWithDomain:NSPOSIXErrorDomain code:err userInfo:nil]];
                    return YES;
                }
                [data respondWithData:[NSData dataWithBytesNoCopy:buf length:(NSUInteger)got freeWhenDone:YES]];
                pos += got;
            }
        }
    }
    if (!request.cancelled) [request finishLoading];
    return YES;
}
@end

@implementation IsoTrack
- (instancetype)init {
    self = [super init];
    if (self) {
        pthread_mutex_init(&mu, NULL);
        pthread_cond_init(&cv, NULL);
        aheadCap = CLIP_TRACK_AHEAD;
    }
    return self;
}
- (BOOL)step {
    if (next) CFRelease(next);
    next = custom ? [custom copyNextSampleBuffer] : [output copyNextSampleBuffer];
    return next != NULL;
}
// Keep up to CLIP_TRACK_AHEAD decoded frames queued off the media thread so
// >1x clips (two source frames on one tick) and brief scheduler jitter do not
// stall on a single-frame read or drain the shared per-tick poll budget.
- (void)scheduleFill {
    if (!q) {
        dispatch_queue_attr_t attr = dispatch_queue_attr_make_with_qos_class(
            DISPATCH_QUEUE_SERIAL, QOS_CLASS_USER_INITIATED, 0);
        q = dispatch_queue_create("isocast.clip.step", attr);
    }
    dispatch_async(q, ^{
        for (;;) {
            pthread_mutex_lock(&self->mu);
            if (self->stopped || self->eof || self->rCount >= self->aheadCap) {
                self->running = NO;
                pthread_mutex_unlock(&self->mu);
                break;
            }
            pthread_mutex_unlock(&self->mu);

            CMSampleBufferRef sb = NULL;
            @autoreleasepool { sb = self->custom ? [self->custom copyNextSampleBuffer] : [self->output copyNextSampleBuffer]; }

            pthread_mutex_lock(&self->mu);
            if (self->stopped) {
                self->running = NO;
                pthread_cond_signal(&self->cv);
                pthread_mutex_unlock(&self->mu);
                if (sb) CFRelease(sb);
                break;
            }
            if (!sb) {
                self->eof = YES;
                self->running = NO;
                pthread_cond_signal(&self->cv);
                pthread_mutex_unlock(&self->mu);
                break;
            }
            unsigned tail = (self->rHead + self->rCount) % CLIP_TRACK_AHEAD_MAX;
            self->ring[tail] = sb;
            self->rCount++;
            pthread_cond_signal(&self->cv);
            pthread_mutex_unlock(&self->mu);
        }
    });
}
- (void)prime {
    pthread_mutex_lock(&mu);
    BOOL kick = !running && !eof && !stopped && rCount < aheadCap;
    if (kick) running = YES;
    pthread_mutex_unlock(&mu);
    if (kick) [self scheduleFill];
}
- (void)request {
    if (next) { CFRelease(next); next = NULL; }
    pthread_mutex_lock(&mu);
    if (rCount > 0) {
        next = ring[rHead];
        ring[rHead] = NULL;
        rHead = (rHead + 1u) % CLIP_TRACK_AHEAD_MAX;
        rCount--;
        pending = NO;
    } else if (eof) {
        pending = NO;
    } else {
        pending = YES;
    }
    BOOL kick = !running && !eof && !stopped && rCount < aheadCap;
    if (kick) running = YES;
    pthread_mutex_unlock(&mu);
    if (kick) [self scheduleFill];
}
- (BOOL)poll:(int64_t)ns {
    if (!pending) return YES;
    uint64_t endUs = ns > 0 ? clipNowUs() + (uint64_t)((ns + 999) / 1000) : 0;
    pthread_mutex_lock(&mu);
    while (rCount == 0 && !eof && !stopped && ns > 0) {
        uint64_t now = clipNowUs();
        if (now >= endUs) break;
        uint64_t remUs = endUs - now;
        struct timespec ts;
        ts.tv_sec = (time_t)(remUs / 1000000u);
        ts.tv_nsec = (long)((remUs % 1000000u) * 1000u);
        if (pthread_cond_timedwait_relative_np(&cv, &mu, &ts) != 0) break;
    }
    if (rCount > 0) {
        next = ring[rHead];
        ring[rHead] = NULL;
        rHead = (rHead + 1u) % CLIP_TRACK_AHEAD_MAX;
        rCount--;
        pending = NO;
        BOOL kick = !running && !eof && !stopped && rCount < aheadCap;
        if (kick) running = YES;
        pthread_mutex_unlock(&mu);
        if (kick) [self scheduleFill];
        return YES;
    }
    if (eof) {
        next = NULL;
        pending = NO;
        pthread_mutex_unlock(&mu);
        return YES;
    }
    pthread_mutex_unlock(&mu);
    return NO;
}
- (BOOL)isDry {
    if (pending) return YES;
    pthread_mutex_lock(&mu);
    BOOL dry = (rCount == 0 && !eof && !stopped);
    pthread_mutex_unlock(&mu);
    return dry;
}
- (BOOL)hasFailed {
    return custom ? [custom failed] : (reader.status == AVAssetReaderStatusFailed);
}
- (BOOL)hasSource {
    return track != nil || custom != nil;
}
- (void)stop {
    pthread_mutex_lock(&mu);
    stopped = YES;
    pthread_cond_signal(&cv);
    pthread_mutex_unlock(&mu);
    if (custom) [custom cancel];
}
- (void)dealloc {
    for (unsigned k = 0; k < CLIP_TRACK_AHEAD_MAX; ++k) {
        if (ring[k]) CFRelease(ring[k]);
    }
    if (next) CFRelease(next);
    if (custom) [custom cancel];
    [reader cancelReading];
    pthread_cond_destroy(&cv);
    pthread_mutex_destroy(&mu);
}
@end

@interface IsoClipJob : NSObject {
@public
    pthread_mutex_t mu;
    BOOL cancelled;
    BOOL done;
    BOOL ok;
    BOOL isOpen;
    BOOL restartAudio;
    BOOL wantAudio;
    BOOL countedRestart;
    BOOL useNv12;
    int64_t knownLength;
    size_t heldImageBytes;
    IsoClipFile *jobFile;
    // Outputs transferred to IsoClip on media thread once done && ok && !cancelled
    int64_t length;
    BOOL fileHasAudio;
    BOOL videoNv12;
    BOOL videoBt601;
    BOOL oom;
    BOOL busy;
    size_t videoBytes;
    IsoTrack *video;
    IsoTrack *audio;
    uint64_t elapsedUs;
}
@end

@implementation IsoClipJob
- (instancetype)init {
    self = [super init];
    if (self) pthread_mutex_init(&mu, NULL);
    return self;
}
static void clipVideoRelease(size_t bytes);
- (void)dealloc {
    if (videoBytes) clipVideoRelease(videoBytes);
    pthread_mutex_destroy(&mu);
}
@end

static pthread_mutex_t gBgLock = PTHREAD_MUTEX_INITIALIZER;
static pthread_cond_t gBgCond = PTHREAD_COND_INITIALIZER;
static pthread_once_t gBgOnce = PTHREAD_ONCE_INIT;
static void *gBgQueue[CLIP_BG_QUEUE_CAP];
static size_t gBgQHead = 0;
static size_t gBgQLen = 0;
static bool gBgPoolOk = false;
static int gBgRestartsInflight = 0;
static size_t gVideoBytes = 0;
static size_t gVLoopBytes = 0;

static bool clipVideoReserve(size_t bytes) {
    if (bytes == 0) return true;
    pthread_mutex_lock(&gBgLock);
    bool ok = bytes <= CLIP_GLOBAL_VIDEO_MAX_BYTES &&
              gVideoBytes <= CLIP_GLOBAL_VIDEO_MAX_BYTES - bytes;
    if (ok) gVideoBytes += bytes;
    pthread_mutex_unlock(&gBgLock);
    return ok;
}

static void clipVideoRelease(size_t bytes) {
    if (bytes == 0) return;
    pthread_mutex_lock(&gBgLock);
    gVideoBytes = (gVideoBytes >= bytes) ? (gVideoBytes - bytes) : 0u;
    pthread_mutex_unlock(&gBgLock);
}

static bool clipVLoopReserve(size_t bytes) {
    if (bytes == 0) return true;
    pthread_mutex_lock(&gBgLock);
    bool ok = bytes <= CLIP_GLOBAL_VLOOP_MAX_BYTES &&
              gVLoopBytes <= CLIP_GLOBAL_VLOOP_MAX_BYTES - bytes &&
              bytes <= CLIP_GLOBAL_VIDEO_MAX_BYTES &&
              gVideoBytes <= CLIP_GLOBAL_VIDEO_MAX_BYTES - bytes;
    if (ok) {
        gVLoopBytes += bytes;
        gVideoBytes += bytes;
    }
    pthread_mutex_unlock(&gBgLock);
    return ok;
}

static void clipVLoopRelease(size_t bytes) {
    if (bytes == 0) return;
    pthread_mutex_lock(&gBgLock);
    gVLoopBytes = (gVLoopBytes >= bytes) ? (gVLoopBytes - bytes) : 0u;
    gVideoBytes = (gVideoBytes >= bytes) ? (gVideoBytes - bytes) : 0u;
    pthread_mutex_unlock(&gBgLock);
}

static void clipRunJob(IsoClipJob *j);

static void *clipBgWorkerMain(void *arg) {
    (void)arg;
    for (;;) {
        pthread_mutex_lock(&gBgLock);
        while (gBgQLen == 0) pthread_cond_wait(&gBgCond, &gBgLock);
        void *raw = gBgQueue[gBgQHead];
        gBgQueue[gBgQHead] = NULL;
        gBgQHead = (gBgQHead + 1u) % CLIP_BG_QUEUE_CAP;
        gBgQLen--;
        pthread_mutex_unlock(&gBgLock);
        @autoreleasepool {
            IsoClipJob *j = (__bridge_transfer IsoClipJob *)raw;
            clipRunJob(j);
        }
    }
    return NULL;
}

static void clipBgInit(void) {
    pthread_attr_t attr;
    if (pthread_attr_init(&attr) != 0) return;
    pthread_attr_setdetachstate(&attr, PTHREAD_CREATE_DETACHED);
    int started = 0;
    for (int k = 0; k < CLIP_BG_WORKERS; ++k) {
        pthread_t tid;
        if (pthread_create(&tid, &attr, clipBgWorkerMain, NULL) == 0) started++;
    }
    pthread_attr_destroy(&attr);
    gBgPoolOk = (started > 0);
}

static bool clipBgEnqueue(IsoClipJob *j) {
    pthread_once(&gBgOnce, clipBgInit);
    if (!gBgPoolOk) return false;
    pthread_mutex_lock(&gBgLock);
    if (gBgQLen >= CLIP_BG_QUEUE_CAP) {
        pthread_mutex_unlock(&gBgLock);
        return false;
    }
    gBgQueue[(gBgQHead + gBgQLen) % CLIP_BG_QUEUE_CAP] = (__bridge_retained void *)j;
    gBgQLen++;
    pthread_cond_signal(&gBgCond);
    pthread_mutex_unlock(&gBgLock);
    return true;
}

// Never call [AVAssetReader cancelReading] from a second thread concurrently
// with copyNextSampleBuffer. Marking jobFile cancelled makes IsoClipFile return
// ECANCELED cleanly so the worker unwinds and cancels its own reader safely.
static void clipCancelJob(IsoClipJob * __strong *slot) {
    IsoClipJob *j = *slot;
    if (!j) return;
    *slot = nil;
    pthread_mutex_lock(&j->mu);
    j->cancelled = YES;
    IsoClipFile *f = j->jobFile;
    BOOL giveBack = j->countedRestart;
    j->countedRestart = NO;
    pthread_mutex_unlock(&j->mu);
    if (f) __atomic_store_n(&f->cancelled, 1, __ATOMIC_RELEASE);
    if (giveBack) {
        pthread_mutex_lock(&gBgLock);
        if (gBgRestartsInflight > 0) gBgRestartsInflight--;
        pthread_mutex_unlock(&gBgLock);
    }
}

static BOOL clipNumericSeconds(CMTime time, double *out) {
    if (!CMTIME_IS_NUMERIC(time) || time.timescale <= 0) return NO;
    double secs = (double)time.value / (double)time.timescale;
    if (!isfinite(secs)) return NO;
    *out = secs;
    return YES;
}

// Display size and origin-normalised transform for a video track whose
// preferredTransform is not identity (e.g. rotated portrait phone clips),
// matching crates/isocast-platform-macos/src/media.rs.
static BOOL clipDisplayTransform(CGSize size, CGAffineTransform t,
                                 uint32_t *outW, uint32_t *outH, CGAffineTransform *outT) {
    double vals[8] = { size.width, size.height, t.a, t.b, t.c, t.d, t.tx, t.ty };
    for (int i = 0; i < 8; ++i) {
        if (!isfinite(vals[i])) return NO;
    }
    if (size.width <= 0.0 || size.height <= 0.0) return NO;
    if (fabs(t.a - 1.0) < 1e-6 && fabs(t.b) < 1e-6 &&
        fabs(t.c) < 1e-6 && fabs(t.d - 1.0) < 1e-6) {
        return NO;
    }
    double det = t.a * t.d - t.b * t.c;
    if (!isfinite(det) || fabs(det) < 1e-6) return NO;
    double cx[4] = { 0.0, size.width, 0.0, size.width };
    double cy[4] = { 0.0, 0.0, size.height, size.height };
    double minX = INFINITY, maxX = -INFINITY, minY = INFINITY, maxY = -INFINITY;
    for (int i = 0; i < 4; ++i) {
        double px = t.a * cx[i] + t.c * cy[i] + t.tx;
        double py = t.b * cx[i] + t.d * cy[i] + t.ty;
        if (px < minX) minX = px;
        if (px > maxX) maxX = px;
        if (py < minY) minY = py;
        if (py > maxY) maxY = py;
    }
    double w = round(maxX - minX);
    double h = round(maxY - minY);
    if (!isfinite(w) || !isfinite(h) || w < 1.0 || w > 8192.0 || h < 1.0 || h > 8192.0) {
        return NO;
    }
    t.tx -= minX;
    t.ty -= minY;
    *outW = (uint32_t)w;
    *outH = (uint32_t)h;
    *outT = t;
    return YES;
}

static AVAssetReaderOutput *clipRotatedOutput(AVAsset *asset, AVAssetTrack *track,
                                              NSDictionary *settings, uint32_t width,
                                              uint32_t height, CGAffineTransform transform) {
    @try {
#pragma clang diagnostic push
#pragma clang diagnostic ignored "-Wdeprecated-declarations"
    CMTimeRange trackRange = track.timeRange;
    CMTime assetDur = asset.duration;
    float fps = track.nominalFrameRate;
#pragma clang diagnostic pop
    double trStart = 0.0, trDur = 0.0, aDur = 0.0;
    BOOL hasStart = clipNumericSeconds(trackRange.start, &trStart);
    CMTime start = (hasStart && trStart < 0.0) ? trackRange.start : CMTimeMake(0, 1);
    double startS = (hasStart && trStart < 0.0) ? trStart : 0.0;
    if (!clipNumericSeconds(trackRange.duration, &trDur) || trDur < 0.0) trDur = 0.0;
    if (!clipNumericSeconds(assetDur, &aDur) || aDur < 0.0) aDur = 0.0;
    double trackEndS = (hasStart ? trStart : 0.0) + trDur;
    double endS = trackEndS > aDur ? trackEndS : aDur;
    double spanS = endS - startS;
    if (spanS < 1.0 / 240.0) spanS = 1.0 / 240.0;
    if (spanS > 86400.0 * 7.0) spanS = 86400.0 * 7.0;
    CMTimeRange range = CMTimeRangeMake(start, CMTimeMake((int64_t)ceil(spanS * 1000000000.0), 1000000000));
    CMTime frameDur = (isfinite(fps) && fps >= 1.0f && fps <= 1000.0f)
        ? CMTimeMake(1000, (int32_t)llround((double)fps * 1000.0))
        : CMTimeMake(1, 30);

    AVMutableVideoCompositionLayerInstruction *layer =
        [AVMutableVideoCompositionLayerInstruction videoCompositionLayerInstructionWithAssetTrack:track];
    if (!layer) return nil;
    [layer setTransform:transform atTime:start];
    AVMutableVideoCompositionInstruction *inst =
        [AVMutableVideoCompositionInstruction videoCompositionInstruction];
    if (!inst) return nil;
    inst.timeRange = range;
    inst.layerInstructions = @[layer];
    AVMutableVideoComposition *comp = [AVMutableVideoComposition videoComposition];
    if (!comp) return nil;
    comp.renderSize = CGSizeMake((CGFloat)width, (CGFloat)height);
    comp.frameDuration = frameDur;
    if (track.trackID != 0) comp.sourceTrackIDForFrameTiming = track.trackID;
    comp.instructions = @[inst];
    AVAssetReaderVideoCompositionOutput *out =
        [AVAssetReaderVideoCompositionOutput assetReaderVideoCompositionOutputWithVideoTracks:@[track]
                                                                               videoSettings:settings];
    if (!out) return nil;
    out.videoComposition = comp;
    return out;
    } @catch (NSException *ex) {
        (void)ex;
        return nil;
    }
}

static BOOL trackStartWithJob(IsoTrack *t, IsoClipJob *job) {
    pthread_mutex_lock(&job->mu);
    BOOL dead = job->cancelled;
    pthread_mutex_unlock(&job->mu);
    if (dead) return NO;

    AVAssetReader *reader = [[AVAssetReader alloc] initWithAsset:t->track.asset error:NULL];
    AVAssetReaderOutput *output = nil;
    if ([t->track.mediaType isEqualToString:AVMediaTypeVideo]) {
#pragma clang diagnostic push
#pragma clang diagnostic ignored "-Wdeprecated-declarations"
        CGSize nat = t->track.naturalSize;
        CGAffineTransform pref = t->track.preferredTransform;
#pragma clang diagnostic pop
        uint32_t rw = 0, rh = 0;
        CGAffineTransform norm = CGAffineTransformIdentity;
        if (clipDisplayTransform(nat, pref, &rw, &rh, &norm)) {
            output = clipRotatedOutput(t->track.asset, t->track, t->settings, rw, rh, norm);
        }
    }
    if (!output) {
        output = [AVAssetReaderTrackOutput assetReaderTrackOutputWithTrack:t->track outputSettings:t->settings];
    }
    output.alwaysCopiesSampleData = NO;
    if (!reader || !output || ![reader canAddOutput:output]) return NO;
    [reader addOutput:output];

    BOOL started = [reader startReading];
    CMSampleBufferRef sb = started ? [output copyNextSampleBuffer] : NULL;

    pthread_mutex_lock(&job->mu);
    dead = job->cancelled;
    pthread_mutex_unlock(&job->mu);

    if (dead || !started || (!sb && reader.status == AVAssetReaderStatusFailed)) {
        if (sb) CFRelease(sb);
        [reader cancelReading];
        return NO;
    }
    // AVAssetReaderTrackOutput leaves CMSampleBufferGetDuration invalid on
    // decoded H.264 frames; capture the track's minimum frame duration on the
    // background worker so the media thread can tell when a pending frame is
    // not yet due without blocking.
    int64_t minDur = 0;
    if ([t->track.mediaType isEqualToString:AVMediaTypeVideo]) {
#pragma clang diagnostic push
#pragma clang diagnostic ignored "-Wdeprecated-declarations"
        CMTime mfd = t->track.minFrameDuration;
#pragma clang diagnostic pop
        if (CMTIME_IS_NUMERIC(mfd) && mfd.value > 0) {
            CMTime sc = CMTimeConvertScale(mfd, 48000, kCMTimeRoundingMethod_RoundTowardZero);
            if (CMTIME_IS_NUMERIC(sc) && sc.value > 0) minDur = sc.value;
        }
    }
    t->reader = reader;
    t->output = output;
    t->next = sb;
    t->minFrameDur = minDur;
    if (!sb) t->eof = YES;
    t->last = -1;
    return YES;
}

static uint32_t clipU32Le(const uint8_t *p) {
    return (uint32_t)p[0] | ((uint32_t)p[1] << 8) | ((uint32_t)p[2] << 16) | ((uint32_t)p[3] << 24);
}

static bool clipAsciiPrefixCi(const uint8_t *p, size_t n, const char *lit) {
    size_t m = strlen(lit);
    if (n < m) return false;
    for (size_t i = 0; i < m; ++i) {
        unsigned char a = p[i];
        unsigned char b = (unsigned char)lit[i];
        if (a >= 'A' && a <= 'Z') a = (unsigned char)(a - 'A' + 'a');
        if (a != b) return false;
    }
    return true;
}

static bool isStillMagic(const uint8_t *p, size_t n, int64_t fileSize) {
    if (n >= 3 && p[0] == 0xFF && p[1] == 0xD8 && p[2] == 0xFF) return true;
    if (n >= 8 && memcmp(p, "\x89PNG\r\n\x1a\n", 8) == 0) return true;
    if (n >= 6 && (memcmp(p, "GIF87a", 6) == 0 || memcmp(p, "GIF89a", 6) == 0)) return true;
    if (n >= 12 && memcmp(p, "RIFF", 4) == 0 && memcmp(p + 8, "WEBP", 4) == 0) return true;
    if (n >= 26 && p[0] == 'B' && p[1] == 'M' &&
        p[6] == 0 && p[7] == 0 && p[8] == 0 && p[9] == 0) {
        uint32_t dib = clipU32Le(p + 14);
        if (dib == 12u || dib == 40u || dib == 52u || dib == 56u || dib == 108u || dib == 124u) return true;
    }
    if (n >= 4 && ((p[0] == 'I' && p[1] == 'I' && (p[2] == 42 || p[2] == 43) && p[3] == 0) ||
                   (p[0] == 'M' && p[1] == 'M' && p[2] == 0 && (p[3] == 42 || p[3] == 43)))) return true;
    if (n >= 4 && memcmp(p, "qoif", 4) == 0) return true;
    if (n >= 6 && memcmp(p, "8BPS\x00", 5) == 0 && (p[5] == 1 || p[5] == 2)) return true;
    if (n >= 4 && p[0] == 0x76 && p[1] == 0x2F && p[2] == 0x31 && p[3] == 0x01) return true;
    if ((n >= 12 && memcmp(p, "\x00\x00\x00\x0cjP  \r\n\x87\n", 12) == 0) ||
        (n >= 4 && p[0] == 0xFF && p[1] == 0x4F && p[2] == 0xFF && p[3] == 0x51)) return true;
    if ((n >= 2 && p[0] == 0xFF && p[1] == 0x0A) ||
        (n >= 12 && memcmp(p, "\x00\x00\x00\x0cJXL \r\n\x87\n", 12) == 0)) return true;
    if (n >= 3 && p[0] == 'P' && p[1] >= '1' && p[1] <= '7' &&
        (p[2] == ' ' || p[2] == '\t' || p[2] == '\r' || p[2] == '\n' || p[2] == '#')) return true;
    if (n >= 8 && memcmp(p, "DDS \x7c\x00\x00\x00", 8) == 0) return true;
    if ((n >= 10 && memcmp(p, "#?RADIANCE", 10) == 0) ||
        (n >= 6 && memcmp(p, "#?RGBE", 6) == 0)) return true;
    if (n >= 12 && memcmp(p + 4, "ftyp", 4) == 0) {
        static const char *const imgBrands[] = {
            "mif1", "msf1", "heic", "heix", "heim", "heis",
            "avif", "avis", "jxl ", "jp2 ", "jpx ", "jpm ", NULL
        };
        for (size_t k = 0; imgBrands[k]; ++k) {
            if (memcmp(p + 8, imgBrands[k], 4) == 0) return true;
        }
    }
    if (n >= 22 && p[0] == 0 && p[1] == 0 && (p[2] == 1 || p[2] == 2) && p[3] == 0) {
        uint16_t cnt = (uint16_t)((uint16_t)p[4] | ((uint16_t)p[5] << 8));
        uint32_t imgSz = clipU32Le(p + 14);
        uint32_t imgOff = clipU32Le(p + 18);
        if (cnt >= 1u && cnt <= 64u && p[9] == 0 && imgSz > 0 &&
            imgOff >= 6u + (uint32_t)cnt * 16u &&
            (int64_t)imgOff + (int64_t)imgSz <= fileSize) {
            return true;
        }
    }
    if (n >= 3 && p[0] == 0x1F && p[1] == 0x8B && p[2] == 0x08) return true;
    size_t off = 0;
    if (n >= 3 && p[0] == 0xEF && p[1] == 0xBB && p[2] == 0xBF) off = 3;
    while (off < n && (p[off] == ' ' || p[off] == '\t' || p[off] == '\r' || p[off] == '\n')) ++off;
    if (clipAsciiPrefixCi(p + off, n - off, "<svg") ||
        clipAsciiPrefixCi(p + off, n - off, "<?xml") ||
        clipAsciiPrefixCi(p + off, n - off, "<!doctype") ||
        clipAsciiPrefixCi(p + off, n - off, "/* xpm */")) {
        return true;
    }
    return false;
}

static IsoClipFile *openClipFile(NSString *name) {
    NSString *ext = name.pathExtension.lowercaseString;
    NSString *type = @{@"mov": AVFileTypeQuickTimeMovie, @"mp4": AVFileTypeMPEG4,
                       @"m4v": AVFileTypeAppleM4V, @"wav": AVFileTypeWAVE,
                       @"m4a": AVFileTypeAppleM4A, @"mp3": AVFileTypeMPEGLayer3,
                       @"aif": AVFileTypeAIFF, @"aiff": AVFileTypeAIFF,
                       @"aifc": AVFileTypeAIFC, @"caf": AVFileTypeCoreAudioFormat,
                       @"webm": @"org.webmproject.webm", @"mkv": @"org.matroska.mkv"}[ext];
    if (!name.isAbsolutePath || !type) return nil;
    // Only the installer may resolve links. Open the checked spelling
    // atomically; never open a path obtained by following it a second time.
    const char *path = name.fileSystemRepresentation;
    if (!path) return nil;
    int fd = open(path, O_RDONLY | O_CLOEXEC | O_NONBLOCK | O_NOFOLLOW_ANY);
    if (fd < 0) return nil;
    struct stat st;
    char actual[MAXPATHLEN], canonical[PATH_MAX];
    if (fstat(fd, &st) || !S_ISREG(st.st_mode) || st.st_size <= 0 ||
        fcntl(fd, F_GETPATH, actual) || !realpath(path, canonical) || strcmp(canonical, actual)) {
        close(fd);
        return nil;
    }
    uint8_t head[512];
    ssize_t got;
    do {
        got = pread(fd, head, sizeof head, 0);
    } while (got < 0 && errno == EINTR);
    if (got <= 0 || isStillMagic(head, (size_t)got, (int64_t)st.st_size)) {
        close(fd);
        return nil;
    }
    BOOL isMkv = (got >= 4 && head[0] == 0x1a && head[1] == 0x45 && head[2] == 0xdf && head[3] == 0xa3);
    if (!isMkv && ([ext isEqualToString:@"webm"] || [ext isEqualToString:@"mkv"])) {
        close(fd);
        return nil;
    }
    IsoClipFile *file = [IsoClipFile new];
    file->fd = fd;
    file->size = st.st_size;
    file->type = type;
    file->ext = ext;
    file->isMkv = isMkv;
    file->url = [NSURL URLWithString:[NSString stringWithFormat:@"isocast-clip://local/%@.%@",
        NSUUID.UUID.UUIDString, ext]];
    return file;
}

@interface IsoClip : NSObject {
@public
    BOOL open, opening, openFailed, openOom, wantAudio, fileHasAudio, videoNv12, videoBt601;
    size_t videoBytes;
    int clipFd;
    off_t clipSize;
    NSString *fileType;
    NSString *fileExt;
    BOOL isMkv;
    IsoTrack *video, *audio;
    IsoClipJob *openJob, *vJob, *aJob;
    CVPixelBufferRef image;
    BOOL hasImagePts;
    int64_t imagePts;
    int64_t imageDur;
    uint64_t lastPollWinUs;
    uint64_t token;
    double speed;
    int64_t length;
    BOOL loop;
    float *cache;
    int64_t cachedFrom, cachedEnd;
    int64_t audioEpoch, audioMax;
    BOOL aEnded, aEpochDone, aThrottled, aPendingSlow, aDiscarding, hasAMaxEnd;
    int64_t aMaxEnd;
    uint64_t aWaitSinceUs;
    unsigned aObsSteps;
    uint64_t aObsFrames, aObsUs, aObsOutUs;
    size_t aObsBadBytes;
    uint64_t aSlowUs, aSlowOutUs, aLoadAtUs;
    unsigned aLoadPct, aHeavyStreak;
    uint64_t audioWinStart;
    unsigned aThSteps, aDiscSteps;
    uint64_t aThUs, aDiscUs;
    size_t aThBytes, aDiscBytes;
    BOOL vSingleFrame, vPassIncomplete, vWrapWaiting, vRestartDropped, hasLastRawDue;
    int64_t lastRawDue;
    uint64_t lastSlot;
    uint32_t vPassFrames;
    BOOL vloopOk, vloopReady;
    ClipVLoopFrame *vloopFrames;
    size_t vloopCount, vloopCap, vloopBytes;
    int vloopCurIdx;
    uint64_t vRestartNotBeforeUs;
    float *loopPcm;
    int64_t loopFilled;
    BOOL loopReady, loopDirty, audioStarted, audioFailed;
    BOOL aResetPending, aRestartDropped;
    int64_t aResetPos, aResetEpoch;
    uint64_t aRestartNotBeforeUs;
}
@end

static void clipVLoopFree(IsoClip *c) {
    for (size_t k = 0; k < c->vloopCount; ++k) {
        if (c->vloopFrames[k].pb) CVPixelBufferRelease(c->vloopFrames[k].pb);
    }
    free(c->vloopFrames);
    c->vloopFrames = NULL;
    if (c->vloopBytes) clipVLoopRelease(c->vloopBytes);
    c->vloopCount = 0;
    c->vloopCap = 0;
    c->vloopBytes = 0;
    c->vloopCurIdx = -1;
    c->vloopReady = NO;
    c->vloopOk = NO;
}

@implementation IsoClip
- (instancetype)init {
    self = [super init];
    if (self) clipFd = -1;
    return self;
}
- (void)dealloc {
    clipCancelJob(&openJob);
    clipCancelJob(&vJob);
    clipCancelJob(&aJob);
    if (video) [video stop];
    if (audio) [audio stop];
    if (video && video->file) __atomic_store_n(&video->file->cancelled, 1, __ATOMIC_RELEASE);
    if (audio && audio->file) __atomic_store_n(&audio->file->cancelled, 1, __ATOMIC_RELEASE);
    video = nil;
    audio = nil;
    clipVLoopFree(self);
    if (videoBytes) { clipVideoRelease(videoBytes); videoBytes = 0; }
    if (clipFd >= 0) close(clipFd);
    if (token) blood_iosurf_unbind(token);
    if (image) CVPixelBufferRelease(image);
    free(cache);
    free(loopPcm);
}
@end

enum { MAX_CLIPS = 72 };
typedef struct {
    uint64_t winStartUs;
    unsigned steps;
    uint64_t us;
    size_t bytes;
} ClipAudioThrottle;

static _Thread_local void *clips[MAX_CLIPS];
static _Thread_local bool clipBusy[MAX_CLIPS];
static _Thread_local ClipAudioThrottle gAudioThrottle;
static IsoClip *clip(uint32_t i) {
    return i < MAX_CLIPS ? (__bridge IsoClip *)clips[i] : nil;
}

void iso_clips_close(void) {
    @autoreleasepool {
        for (unsigned i = 0; i < MAX_CLIPS; ++i) {
            clipBusy[i] = false;
            if (clips[i]) { (void)CFBridgingRelease(clips[i]); clips[i] = NULL; }
        }
    }
    (void)blood_iosurf_free_bank(19000);
    (void)blood_iosurf_free_bank(19160);
}

static IsoClipFile *dupClipFile(IsoClip *c) {
    if (c->clipFd < 0 || !c->fileType || !c->fileExt) return nil;
    int dupFd = fcntl(c->clipFd, F_DUPFD_CLOEXEC, 0);
    if (dupFd < 0) return nil;
    IsoClipFile *f = [IsoClipFile new];
    f->fd = dupFd;
    f->size = c->clipSize;
    f->type = c->fileType;
    f->ext = c->fileExt;
    f->isMkv = c->isMkv;
    f->url = [NSURL URLWithString:[NSString stringWithFormat:@"isocast-clip://local/%@.%@",
        NSUUID.UUID.UUIDString, c->fileExt]];
    return f;
}

#pragma clang diagnostic push
#pragma clang diagnostic ignored "-Wdeprecated-declarations"
static AVURLAsset *makeClipAsset(IsoClipFile *f) {
    AVURLAsset *asset = [AVURLAsset URLAssetWithURL:f->url options:@{
        AVURLAssetReferenceRestrictionsKey: @(AVAssetReferenceRestrictionForbidAll),
        AVURLAssetPreferPreciseDurationAndTimingKey: @YES
    }];
    dispatch_queue_attr_t attr = dispatch_queue_attr_make_with_qos_class(
        DISPATCH_QUEUE_SERIAL, QOS_CLASS_USER_INITIATED, 0);
    [asset.resourceLoader setDelegate:f queue:dispatch_queue_create("isocast.clip", attr)];
    return asset;
}

static int64_t fmtDescInt(CMFormatDescriptionRef desc, CFStringRef key, int64_t fallback) {
    CFPropertyListRef val = CMFormatDescriptionGetExtension(desc, key);
    if (!val) return fallback;
    CFTypeID tid = CFGetTypeID(val);
    if (tid == CFBooleanGetTypeID()) return CFBooleanGetValue((CFBooleanRef)val) ? 1 : 0;
    if (tid == CFNumberGetTypeID()) {
        int64_t out = fallback;
        if (CFNumberGetValue((CFNumberRef)val, kCFNumberSInt64Type, &out)) return out;
    }
    return fallback;
}

static BOOL cfStrEq(CFPropertyListRef val, CFStringRef want) {
    return val && CFGetTypeID(val) == CFStringGetTypeID() && CFEqual(val, want);
}

// Decode opaque, even-sized, 8-bit limited-range SDR 4:2:0 tracks directly as
// NV12 (420v) to avoid 2.67x larger 32BGRA IOSurfaces and decode-time YUV->BGRA
// conversion. Keep 32BGRA for alpha, >8-bit, non-4:2:0, full-range, HDR/wide
// gamut, odd dimensions, or multi-description tracks so colours stay exact.
static BOOL trackCanUseNv12(AVAssetTrack *track, BOOL *outBt601) {
    *outBt601 = NO;
    // Keep rotated, flipped, or scaled tracks on 32BGRA so
    // AVAssetReaderVideoCompositionOutput rotation handling never mixes with NV12.
#pragma clang diagnostic push
#pragma clang diagnostic ignored "-Wdeprecated-declarations"
    CGAffineTransform pref = track.preferredTransform;
    NSArray *descs = track.formatDescriptions;
#pragma clang diagnostic pop
    if (!isfinite(pref.a) || !isfinite(pref.b) || !isfinite(pref.c) || !isfinite(pref.d) ||
        fabs(pref.a - 1.0) >= 1e-6 || fabs(pref.b) >= 1e-6 ||
        fabs(pref.c) >= 1e-6 || fabs(pref.d - 1.0) >= 1e-6) {
        return NO;
    }
    if (descs.count != 1) return NO;
    CMFormatDescriptionRef desc = (__bridge CMFormatDescriptionRef)descs.firstObject;
    CMVideoCodecType sub = CMFormatDescriptionGetMediaSubType(desc);
    if (sub != kCMVideoCodecType_H264 && sub != 'avc3' &&
        sub != kCMVideoCodecType_HEVC && sub != 'hev1' &&
        sub != kCMVideoCodecType_AV1) {
        return NO;
    }
    CMVideoDimensions dim = CMVideoFormatDescriptionGetDimensions(desc);
    if (dim.width <= 0 || dim.height <= 0 || (dim.width & 1) || (dim.height & 1)) return NO;
    if (fmtDescInt(desc, kCMFormatDescriptionExtension_ContainsAlphaChannel, 0) != 0) return NO;
    int64_t depth = fmtDescInt(desc, kCMFormatDescriptionExtension_Depth, 24);
    if (depth > 24) return NO;
    if (fmtDescInt(desc, kCMFormatDescriptionExtension_BitsPerComponent, 8) > 8) return NO;
    if (fmtDescInt(desc, kCMFormatDescriptionExtension_FullRangeVideo, 0) != 0) return NO;

    // Fail closed when the codec configuration atom is missing or truncated
    // (e.g. in-band hev1/avc3/av01) so untagged 10-bit or 4:2:2 stays 32BGRA.
    CFPropertyListRef atomsRef = CMFormatDescriptionGetExtension(
        desc, kCMFormatDescriptionExtension_SampleDescriptionExtensionAtoms);
    if (!atomsRef || CFGetTypeID(atomsRef) != CFDictionaryGetTypeID()) return NO;
    NSDictionary *atoms = (__bridge NSDictionary *)atomsRef;
    if (sub == kCMVideoCodecType_HEVC || sub == 'hev1') {
        NSData *hvcC = [atoms[@"hvcC"] isKindOfClass:[NSData class]] ? atoms[@"hvcC"] : nil;
        if (!hvcC || hvcC.length < 19) return NO;
        const uint8_t *b = (const uint8_t *)hvcC.bytes;
        if ((b[16] & 0x03u) != 1u || (b[17] & 0x07u) != 0u || (b[18] & 0x07u) != 0u) return NO;
    } else if (sub == kCMVideoCodecType_H264 || sub == 'avc3') {
        NSData *avcC = [atoms[@"avcC"] isKindOfClass:[NSData class]] ? atoms[@"avcC"] : nil;
        if (!avcC || avcC.length < 2) return NO;
        uint8_t prof = ((const uint8_t *)avcC.bytes)[1];
        if (prof != 66u && prof != 77u && prof != 88u && prof != 100u) return NO;
    } else {
        NSData *av1C = [atoms[@"av1C"] isKindOfClass:[NSData class]] ? atoms[@"av1C"] : nil;
        if (!av1C || av1C.length < 3) return NO;
        uint8_t b2 = ((const uint8_t *)av1C.bytes)[2];
        if ((b2 & 0x7Cu) != 0x0Cu) return NO; /* 8-bit, non-mono, 4:2:0 */
    }

    CFPropertyListRef tr = CMFormatDescriptionGetExtension(desc, kCMFormatDescriptionExtension_TransferFunction);
    if (tr && !cfStrEq(tr, kCMFormatDescriptionTransferFunction_ITU_R_709_2) &&
        !cfStrEq(tr, kCMFormatDescriptionTransferFunction_sRGB)) {
        return NO;
    }
    CFPropertyListRef pr = CMFormatDescriptionGetExtension(desc, kCMFormatDescriptionExtension_ColorPrimaries);
    if (pr && !cfStrEq(pr, kCMFormatDescriptionColorPrimaries_ITU_R_709_2) &&
        !cfStrEq(pr, kCMFormatDescriptionColorPrimaries_SMPTE_C) &&
        !cfStrEq(pr, kCMFormatDescriptionColorPrimaries_EBU_3213)) {
        return NO;
    }
    CFPropertyListRef mx = CMFormatDescriptionGetExtension(desc, kCMFormatDescriptionExtension_YCbCrMatrix);
    if (mx) {
        if (cfStrEq(mx, kCMFormatDescriptionYCbCrMatrix_ITU_R_709_2)) {
            *outBt601 = NO;
        } else if (cfStrEq(mx, kCMFormatDescriptionYCbCrMatrix_ITU_R_601_4)) {
            *outBt601 = YES;
        } else {
            return NO;
        }
    } else {
        *outBt601 = (dim.width < 1280 && dim.height < 720);
    }
    return YES;
}

static NSDictionary *videoOutputSettings(BOOL nv12) {
    OSType fmt = nv12 ? kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange : kCVPixelFormatType_32BGRA;
    return @{
        (id)kCVPixelBufferPixelFormatTypeKey: @(fmt),
        (id)kCVPixelBufferIOSurfacePropertiesKey: @{},
        (id)kCVPixelBufferMetalCompatibilityKey: @YES
    };
}

static NSDictionary *audioOutputSettings(void) {
    return @{AVFormatIDKey: @(kAudioFormatLinearPCM), AVSampleRateKey: @48000,
        AVNumberOfChannelsKey: @2, AVLinearPCMIsFloatKey: @YES, AVLinearPCMBitDepthKey: @32,
        AVLinearPCMIsBigEndianKey: @NO, AVLinearPCMIsNonInterleaved: @NO};
}

static void clipRunJob(IsoClipJob *j) {
    @autoreleasepool {
        uint64_t t0 = clipNowUs();
        BOOL ok = NO;
        pthread_mutex_lock(&j->mu);
        BOOL cancelled = j->cancelled;
        IsoClipFile *f = j->jobFile;
        pthread_mutex_unlock(&j->mu);

        if (!cancelled && f && f->isMkv) {
            IsoVideoBudget budget = { clipVideoReserve, clipVideoRelease };
            if (j->isOpen) {
                IsoWebmOpenResult r = isoWebmOpen(f->fd, f->size, j->wantAudio, &f->cancelled, budget);
                j->videoBytes = r.videoBytes;
                j->oom = r.oom;
                if (r.ok) {
                    if (r.video) {
                        IsoTrack *v = [IsoTrack new];
                        v->file = f;
                        v->custom = r.video;
                        v->next = r.firstVideo;
                        v->minFrameDur = r.minFrameDur;
                        if (!r.firstVideo) v->eof = YES;
                        v->last = -1;
                        j->video = v;
                    } else if (r.firstVideo) {
                        CFRelease(r.firstVideo);
                    }
                    if (r.audio) {
                        IsoTrack *a = [IsoTrack new];
                        a->file = f;
                        a->custom = r.audio;
                        a->next = r.firstAudio;
                        if (!r.firstAudio) a->eof = YES;
                        a->last = -1;
                        j->audio = a;
                    } else if (r.firstAudio) {
                        CFRelease(r.firstAudio);
                    }
                    j->length = r.length;
                    j->fileHasAudio = r.fileHasAudio;
                    ok = YES;
                } else {
                    if (r.firstVideo) CFRelease(r.firstVideo);
                    if (r.firstAudio) CFRelease(r.firstAudio);
                }
            } else {
                CMSampleBufferRef firstSb = NULL;
                int64_t minDur = 0;
                BOOL rOom = NO, rBusy = NO;
                id<IsoSampleSource> src = isoWebmRestart(f->fd, f->size, j->restartAudio,
                                                         j->knownLength, j->heldImageBytes,
                                                         &f->cancelled, budget,
                                                         &firstSb, &minDur, &rOom, &rBusy);
                j->oom = rOom;
                j->busy = rBusy;
                if (src) {
                    IsoTrack *t = [IsoTrack new];
                    t->file = f;
                    t->custom = src;
                    t->next = firstSb;
                    t->minFrameDur = minDur;
                    if (!firstSb) t->eof = YES;
                    t->last = -1;
                    if (j->restartAudio) j->audio = t;
                    else j->video = t;
                    ok = YES;
                } else if (firstSb) {
                    CFRelease(firstSb);
                }
            }
        } else if (!cancelled && f) {
            AVURLAsset *asset = makeClipAsset(f);
            if (j->isOpen) {
                CMTime dur = asset.duration;
                int64_t len = CMTIME_IS_NUMERIC(dur)
                    ? CMTimeConvertScale(dur, 48000, kCMTimeRoundingMethod_Default).value
                    : 0;
                if (len > 0 && len <= INT64_MAX / 2) {
                    AVAssetTrack *vTrack = [asset tracksWithMediaType:AVMediaTypeVideo].firstObject;
                    AVAssetTrack *aTrack = [asset tracksWithMediaType:AVMediaTypeAudio].firstObject;
                    if (vTrack || aTrack) {
                        IsoTrack *v = nil;
                        BOOL vok = YES;
                        if (vTrack) {
#pragma clang diagnostic push
#pragma clang diagnostic ignored "-Wdeprecated-declarations"
                            CGSize sz = vTrack.naturalSize;
                            CGAffineTransform pref = vTrack.preferredTransform;
#pragma clang diagnostic pop
                            double fw = fabs(sz.width);
                            double fh = fabs(sz.height);
                            double resW = fw, resH = fh;
                            uint32_t rw = 0, rh = 0;
                            CGAffineTransform norm = CGAffineTransformIdentity;
                            if (clipDisplayTransform(sz, pref, &rw, &rh, &norm) &&
                                (double)rw * (double)rh > resW * resH) {
                                resW = (double)rw;
                                resH = (double)rh;
                            }
                            if (fw > 0.0 && fh > 0.0 && fw <= 8192.0 && fh <= 8192.0) {
                                BOOL bt601 = NO;
                                BOOL nv12 = trackCanUseNv12(vTrack, &bt601);
                                size_t px = (size_t)ceil(resW) * (size_t)ceil(resH);
                                size_t need = nv12 ? (px * 3u) : (px * 4u * 2u);
                                if (!clipVideoReserve(need)) {
                                    j->oom = YES;
                                    vok = NO;
                                } else {
                                    j->videoBytes = need;
                                    v = [IsoTrack new];
                                    v->asset = asset;
                                    v->file = f;
                                    v->track = vTrack;
                                    v->settings = videoOutputSettings(nv12);
                                    vok = trackStartWithJob(v, j);
                                    if (vok && nv12 && v->next) {
                                        CVPixelBufferRef pb = CMSampleBufferGetImageBuffer(v->next);
                                        OSType pfmt = pb ? CVPixelBufferGetPixelFormatType(pb) : 0;
                                        BOOL needBgra = NO;
                                        BOOL reopenBgra = NO;
                                        if (pb && pfmt == kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange) {
                                            CFTypeRef mx = CVBufferCopyAttachment(pb, kCVImageBufferYCbCrMatrixKey, NULL);
                                            if (mx) {
                                                if (cfStrEq(mx, kCVImageBufferYCbCrMatrix_ITU_R_601_4)) bt601 = YES;
                                                else if (cfStrEq(mx, kCVImageBufferYCbCrMatrix_ITU_R_709_2)) bt601 = NO;
                                                else { needBgra = YES; reopenBgra = YES; }
                                                CFRelease(mx);
                                            }
                                            CFTypeRef tr = CVBufferCopyAttachment(pb, kCVImageBufferTransferFunctionKey, NULL);
                                            if (tr) {
                                                if (!cfStrEq(tr, kCVImageBufferTransferFunction_ITU_R_709_2) &&
                                                    !cfStrEq(tr, kCVImageBufferTransferFunction_sRGB)) {
                                                    needBgra = YES; reopenBgra = YES;
                                                }
                                                CFRelease(tr);
                                            }
                                            CFTypeRef pr = CVBufferCopyAttachment(pb, kCVImageBufferColorPrimariesKey, NULL);
                                            if (pr) {
                                                if (!cfStrEq(pr, kCVImageBufferColorPrimaries_ITU_R_709_2) &&
                                                    !cfStrEq(pr, kCVImageBufferColorPrimaries_SMPTE_C) &&
                                                    !cfStrEq(pr, kCVImageBufferColorPrimaries_EBU_3213)) {
                                                    needBgra = YES; reopenBgra = YES;
                                                }
                                                CFRelease(pr);
                                            }
                                        } else if (pb && pfmt == kCVPixelFormatType_32BGRA) {
                                            needBgra = YES;
                                        } else if (pb) {
                                            needBgra = YES;
                                            reopenBgra = YES;
                                        }
                                        if (needBgra) {
                                            nv12 = NO;
                                            bt601 = NO;
                                            size_t bgraNeed = px * 4u * 2u;
                                            size_t extra = bgraNeed > need ? (bgraNeed - need) : 0u;
                                            if (!clipVideoReserve(extra)) {
                                                [v stop];
                                                v = nil;
                                                j->oom = YES;
                                                vok = NO;
                                            } else {
                                                j->videoBytes += extra;
                                                if (reopenBgra) {
                                                    [v stop];
                                                    v = [IsoTrack new];
                                                    v->asset = asset;
                                                    v->file = f;
                                                    v->track = vTrack;
                                                    v->settings = videoOutputSettings(NO);
                                                    vok = trackStartWithJob(v, j);
                                                }
                                            }
                                        }
                                    }
                                    j->videoNv12 = nv12;
                                    j->videoBt601 = nv12 && bt601;
                                }
                            } else {
                                vok = NO;
                            }
                        }
                        IsoTrack *a = nil;
                        BOOL aok = YES;
                        if (vok && j->wantAudio && aTrack) {
                            a = [IsoTrack new];
                            a->asset = asset;
                            a->file = f;
                            a->track = aTrack;
                            a->settings = audioOutputSettings();
                            aok = trackStartWithJob(a, j);
                        }
                        if (vok && aok) {
                            j->length = len;
                            j->fileHasAudio = (aTrack != nil);
                            j->video = v;
                            j->audio = a;
                            ok = YES;
                        }
                    }
                }
            } else {
                IsoTrack *t = [IsoTrack new];
                t->asset = asset;
                t->file = f;
                t->track = [asset tracksWithMediaType:(j->restartAudio ? AVMediaTypeAudio : AVMediaTypeVideo)].firstObject;
                t->settings = j->restartAudio ? audioOutputSettings() : videoOutputSettings(j->useNv12);
                if (t->track && trackStartWithJob(t, j)) {
                    if (j->restartAudio) j->audio = t;
                    else j->video = t;
                    ok = YES;
                }
            }
        }

        uint64_t t1 = clipNowUs();
        pthread_mutex_lock(&j->mu);
        if (j->cancelled || !ok) {
            ok = NO;
            j->video = nil;
            j->audio = nil;
        }
        j->jobFile = nil;
        j->ok = ok;
        j->elapsedUs = (t1 > t0) ? (t1 - t0) : 0u;
        j->done = YES;
        BOOL giveBack = j->countedRestart;
        j->countedRestart = NO;
        pthread_mutex_unlock(&j->mu);

        if (giveBack) {
            pthread_mutex_lock(&gBgLock);
            if (gBgRestartsInflight > 0) gBgRestartsInflight--;
            pthread_mutex_unlock(&gBgLock);
        }
    }
}
#pragma clang diagnostic pop

static IsoClipJob *clipSubmitRestart(IsoClip *c, BOOL restartAudio) {
    pthread_mutex_lock(&gBgLock);
    if (gBgRestartsInflight >= CLIP_BG_MAX_RESTARTS || gBgQLen >= CLIP_BG_QUEUE_CAP) {
        pthread_mutex_unlock(&gBgLock);
        return nil;
    }
    gBgRestartsInflight++;
    pthread_mutex_unlock(&gBgLock);
    IsoClipFile *f = dupClipFile(c);
    if (!f) {
        pthread_mutex_lock(&gBgLock);
        if (gBgRestartsInflight > 0) gBgRestartsInflight--;
        pthread_mutex_unlock(&gBgLock);
        return nil;
    }

    IsoClipJob *j = [IsoClipJob new];
    j->isOpen = NO;
    j->restartAudio = restartAudio;
    j->countedRestart = YES;
    j->useNv12 = c->videoNv12;
    j->knownLength = c->length;
    j->heldImageBytes = restartAudio ? 0u : c->videoBytes;
    j->jobFile = f;
    if (!clipBgEnqueue(j)) {
        pthread_mutex_lock(&gBgLock);
        if (gBgRestartsInflight > 0) gBgRestartsInflight--;
        pthread_mutex_unlock(&gBgLock);
        return nil;
    }
    return j;
}

// Give >1x clips the same wall-clock read-ahead cushion as 1x clips (capped at
// CLIP_TRACK_AHEAD_MAX) without enlarging 1x clips or stingers.
static unsigned clipAheadCap(double speed) {
    if (!(speed > 1.0)) return CLIP_TRACK_AHEAD;
    double want = ceil((double)CLIP_TRACK_AHEAD * speed);
    if (want >= (double)CLIP_TRACK_AHEAD_MAX) return CLIP_TRACK_AHEAD_MAX;
    return (unsigned)want;
}

static int clipPollOpen(IsoClip *c) {
    if (c->open) return 1;
    if (c->openFailed || !c->opening || !c->openJob) return -1;
    IsoClipJob *j = c->openJob;
    pthread_mutex_lock(&j->mu);
    BOOL done = j->done;
    BOOL ok = j->ok;
    pthread_mutex_unlock(&j->mu);
    if (!done) return 0;

    c->openJob = nil;
    c->opening = NO;
    if (!ok) {
        c->openOom = j->oom;
        c->openFailed = YES;
        return -1;
    }
    c->length = j->length;
    c->fileHasAudio = j->fileHasAudio;
    c->videoNv12 = j->videoNv12;
    c->videoBt601 = j->videoBt601;
    c->videoBytes = j->videoBytes;
    j->videoBytes = 0;
    c->video = j->video;
    c->audio = j->audio;
    j->video = nil;
    j->audio = nil;

    if (c->video) {
        if (c->loop && c->length <= CLIP_VLOOP_MAX_SAMPLES) c->vloopOk = YES;
        unsigned wantAhead = clipAheadCap(c->speed);
        c->video->aheadCap = c->video->custom ? isoWebmConfigureAhead(c->video->custom, wantAhead) : wantAhead;
        [c->video prime];
    }
    if (c->audio) {
        c->aEnded = (c->audio->next == NULL);
        c->aEpochDone = NO;
        c->aThrottled = NO;
        c->aPendingSlow = NO;
        c->aDiscarding = NO;
        c->hasAMaxEnd = NO;
        c->aMaxEnd = 0;
        c->aWaitSinceUs = 0;
        c->cache = calloc(CLIP_CACHE_SAMPLES, 2u * sizeof(float));
        if (!c->cache) { c->openFailed = YES; return -1; }
        if (c->loop && c->length <= CLIP_AUDIO_LOOP_MAX) {
            c->loopPcm = calloc((size_t)c->length, 2u * sizeof(float));
            if (!c->loopPcm) { c->openFailed = YES; return -1; }
        }
    }
    c->open = YES;
    return 1;
}

static bool bindImage(IsoClip *c, uint64_t token, uint32_t *w, uint32_t *h) {
    if (!c->image || blood_iosurf_bind_external(token, c->image)) return false;
    c->token = token;
    *w = (uint32_t)CVPixelBufferGetWidth(c->image);
    *h = (uint32_t)CVPixelBufferGetHeight(c->image);
    return true;
}

bool iso_clip_open(uint32_t i, const char *path, size_t n, double speed, bool loop, bool audio) {
    if (i >= MAX_CLIPS) return false;

    @autoreleasepool {
        clipBusy[i] = false;
        // Empty path explicitly closes one slot while leaving all other slots open.
        if (!path || n == 0) {
            if (clips[i]) { (void)CFBridgingRelease(clips[i]); clips[i] = NULL; }
            return false;
        }
        if (memchr(path, 0, n) || !(speed > 0 && speed <= 8)) return false;
        if (clips[i]) { (void)CFBridgingRelease(clips[i]); clips[i] = NULL; }
        pthread_once(&gBgOnce, clipBgInit);
        pthread_mutex_lock(&gBgLock);
        bool full = !gBgPoolOk || gBgQLen >= CLIP_BG_QUEUE_CAP;
        pthread_mutex_unlock(&gBgLock);
        if (full) { clipBusy[i] = true; return false; }
        NSString *name = [[NSString alloc] initWithBytes:path length:n encoding:NSUTF8StringEncoding];
        errno = 0;
        IsoClipFile *f = openClipFile(name);
        if (!f) {
            if (errno == EMFILE || errno == ENFILE || errno == ENOMEM || errno == EAGAIN) clipBusy[i] = true;
            return false;
        }
        int pinnedFd = fcntl(f->fd, F_DUPFD_CLOEXEC, 0);
        if (pinnedFd < 0) {
            if (errno == EMFILE || errno == ENFILE || errno == ENOMEM || errno == EAGAIN) clipBusy[i] = true;
            return false;
        }

        IsoClip *c = [IsoClip new];
        c->clipFd = pinnedFd;
        c->clipSize = f->size;
        c->fileType = f->type;
        c->fileExt = f->ext;
        c->isMkv = f->isMkv;
        c->speed = speed;
        c->loop = loop;
        c->wantAudio = audio;
        c->audioMax = -1;
        c->vloopCurIdx = -1;
        c->opening = YES;

        IsoClipJob *j = [IsoClipJob new];
        j->isOpen = YES;
        j->wantAudio = audio;
        j->jobFile = f;
        c->openJob = j;
        clips[i] = (__bridge_retained void *)c;

        if (!clipBgEnqueue(j)) {
            (void)CFBridgingRelease(clips[i]);
            clips[i] = NULL;
            clipBusy[i] = true;
            return false;
        }
        return true;
    }
}

int32_t iso_clip_info(uint32_t i, uint32_t *flags, uint64_t *length) {
    @autoreleasepool {
        if (i >= MAX_CLIPS || !flags || !length) return -1;
        if (clipBusy[i]) return -2;
        IsoClip *c = clip(i);
        if (!c) return -1;
        int openState = clipPollOpen(c);
        if (openState == 0) return 0;
        if (openState < 0) return c->openOom ? -3 : -1;
        uint32_t fl = 0u;
        if (c->video || c->vRestartDropped || c->vSingleFrame || c->vloopReady) fl |= 1u;
        if (c->audio || c->aRestartDropped || c->loopReady) fl |= 2u;
        if (c->fileHasAudio || c->audio || c->aRestartDropped || c->loopReady) fl |= 4u;
        if ((fl & 1u) && c->videoNv12) {
            fl |= 8u;
            if (c->videoBt601) fl |= 16u;
        }
        *flags = fl;
        *length = (c->length > 0) ? (uint64_t)c->length : 0u;
        return 1;
    }
}

void iso_clip_hold(uint32_t i) {
    @autoreleasepool {
        IsoClip *c = clip(i);
        if (!c || !c->open || !c->image) return;
        clipCancelJob(&c->vJob);
        clipCancelJob(&c->aJob);
        if (c->video) [c->video stop];
        if (c->audio) [c->audio stop];
        if (c->video && c->video->file) __atomic_store_n(&c->video->file->cancelled, 1, __ATOMIC_RELEASE);
        if (c->audio && c->audio->file) __atomic_store_n(&c->audio->file->cancelled, 1, __ATOMIC_RELEASE);
        c->video = nil;
        c->audio = nil;
        clipVLoopFree(c);
        free(c->cache);
        c->cache = NULL;
        free(c->loopPcm);
        c->loopPcm = NULL;
        c->loopReady = NO;
        c->aRestartDropped = NO;
        c->aEnded = NO;
        c->aEpochDone = NO;
        c->aWaitSinceUs = 0;
        c->aThrottled = NO;
        c->aPendingSlow = NO;
        c->aDiscarding = NO;
        c->aLoadAtUs = 0;
        c->aLoadPct = 0;
        c->aHeavyStreak = 0;
        if (c->clipFd >= 0) { close(c->clipFd); c->clipFd = -1; }
        // MKV/WebM videoBytes already holds only the 1-frame c->image charge;
        // the decoder/ring/reorder reservation drops when c->video deallocates.
        if (!c->isMkv && !c->vSingleFrame && c->videoBytes > 1u) {
            size_t drop = c->videoBytes / 2u;
            clipVideoRelease(drop);
            c->videoBytes -= drop;
        }
        c->vRestartDropped = NO;
        c->hasImagePts = NO;
        c->imagePts = 0;
        c->imageDur = 0;
        c->lastPollWinUs = 0;
        c->vSingleFrame = YES;
    }
}

static int64_t samplePos(CMSampleBufferRef sb) {
    return CMTimeConvertScale(CMSampleBufferGetPresentationTimeStamp(sb), 48000,
                              kCMTimeRoundingMethod_Default).value;
}

static void clipVLoopAppend(IsoClip *c, int64_t pts, CVPixelBufferRef pb, size_t bytes) {
    if (!c->vloopOk || c->vloopReady) return;
    if (c->vloopCount >= CLIP_VLOOP_MAX_FRAMES ||
        bytes > CLIP_VLOOP_MAX_BYTES ||
        c->vloopBytes + bytes > CLIP_VLOOP_MAX_BYTES ||
        !clipVLoopReserve(bytes)) {
        clipVLoopFree(c);
        return;
    }
    if (c->vloopCount == c->vloopCap) {
        size_t ncap = c->vloopCap ? c->vloopCap * 2u : 8u;
        if (ncap > CLIP_VLOOP_MAX_FRAMES) ncap = CLIP_VLOOP_MAX_FRAMES;
        ClipVLoopFrame *nf = realloc(c->vloopFrames, ncap * sizeof(ClipVLoopFrame));
        if (!nf) { clipVLoopRelease(bytes); clipVLoopFree(c); return; }
        c->vloopFrames = nf;
        c->vloopCap = ncap;
    }
    c->vloopFrames[c->vloopCount++] = (ClipVLoopFrame){
        .pts = pts, .pb = CVPixelBufferRetain(pb), .bytes = bytes
    };
    c->vloopBytes += bytes;
}

static void clipVLoopMaybeSeal(IsoClip *c) {
    IsoTrack *v = c->video;
    if (!v || v->pending || v->next || [v hasFailed]) return;
    if (!c->loop || !c->image || c->vPassIncomplete) return;
    if (c->vPassFrames == 1u) {
        c->vSingleFrame = YES;
        clipVLoopFree(c);
        clipCancelJob(&c->vJob);
        c->video = nil;
        return;
    }
    if (c->vloopOk && c->vloopCount >= 2u) {
        c->vloopReady = YES;
        c->vloopCurIdx = -1;
        clipCancelJob(&c->vJob);
        c->video = nil;
    }
}

static void clipVideoMaybePrefetch(IsoClip *c, int64_t due, bool subFrameLoop) {
    if (!c->loop || subFrameLoop || c->vSingleFrame || c->vloopReady || c->vloopOk) return;
    if (c->vJob || !c->video) return;
    if (clipNowUs() < c->vRestartNotBeforeUs) return;
    int64_t lead = c->length / 2;
    if (lead > CLIP_PREFETCH_LEAD_SAMPLES) lead = CLIP_PREFETCH_LEAD_SAMPLES;
    if ((c->video->pending || c->video->next) && due + lead < c->length) return;
    c->vJob = clipSubmitRestart(c, NO);
}

static int clipVideoTrySwapRestart(IsoClip *c) {
    if (!c->vJob) {
        if ((c->video || c->vRestartDropped) && clipNowUs() >= c->vRestartNotBeforeUs) {
            c->vJob = clipSubmitRestart(c, NO);
        }
        return 0;
    }
    IsoClipJob *j = c->vJob;
    pthread_mutex_lock(&j->mu);
    BOOL done = j->done;
    BOOL ok = j->ok;
    BOOL oom = j->oom;
    uint64_t elapsed = j->elapsedUs;
    pthread_mutex_unlock(&j->mu);
    if (!done) return 0;

    c->vJob = nil;
    if (elapsed > CLIP_SLOW_RESTART_US) {
        uint64_t cd = elapsed > CLIP_MAX_COOLDOWN_US ? CLIP_MAX_COOLDOWN_US : elapsed;
        c->vRestartNotBeforeUs = clipNowUs() + cd;
    }
    if (!ok) {
        if (oom && c->isMkv) {
            // Overlapping restart could not fit under the global video cap;
            // drop the finished decoder (keeping c->image and its 1-frame
            // charge) and restart without overlap so large loops never freeze.
            if (c->video) {
                [c->video stop];
                if (c->video->file && (!c->audio || c->video->file != c->audio->file)) {
                    __atomic_store_n(&c->video->file->cancelled, 1, __ATOMIC_RELEASE);
                }
                c->video = nil;
                c->vRestartDropped = YES;
                c->vRestartNotBeforeUs = 0;
                c->vJob = clipSubmitRestart(c, NO);
            } else {
                c->vRestartNotBeforeUs = clipNowUs() + 50000u;
            }
            return 0;
        }
        c->vRestartNotBeforeUs = clipNowUs() + 2000000u;
        return -1;
    }
    if (c->video) {
        [c->video stop];
        if (c->video->file && (!c->audio || c->video->file != c->audio->file)) {
            __atomic_store_n(&c->video->file->cancelled, 1, __ATOMIC_RELEASE);
        }
    }
    c->video = j->video;
    c->vRestartDropped = NO;
    j->video = nil;
    if (c->video) {
        unsigned wantAhead = clipAheadCap(c->speed);
        c->video->aheadCap = c->video->custom ? isoWebmConfigureAhead(c->video->custom, wantAhead) : wantAhead;
        [c->video prime];
    }
    if (c->vloopOk && !c->vloopReady) {
        clipVLoopFree(c);
        c->vloopOk = YES;
    }
    c->hasImagePts = NO;
    c->vWrapWaiting = NO;
    c->vPassFrames = 0;
    c->vPassIncomplete = NO;
    return 1;
}

static _Thread_local uint64_t gTickPollWinUs = 0;
static _Thread_local uint64_t gTickPollSpentUs = 0;

// Cap total wait time across all clips within one tick window so per-clip polls
// cannot accumulate and stall the recording loop. Split the remaining budget
// across this clip and any later dry clips so earlier slots cannot starve a
// later >1x clip, while a lone dry clip may use the full remaining budget.
static BOOL clipPollTrack(uint32_t slotIdx, IsoTrack *v, bool waitDue, uint32_t fps) {
    if (!v->pending) return YES;
    if (!waitDue) return [v poll:0];
    uint64_t now = clipNowUs();
    uint64_t winUs = fps > 0 ? (500000u / (uint64_t)fps) : 10000u;
    if (winUs < 4000u) winUs = 4000u;
    if (winUs > 16000u) winUs = 16000u;
    if (gTickPollWinUs == 0 || now < gTickPollWinUs || now - gTickPollWinUs >= winUs) {
        gTickPollWinUs = now ? now : 1u;
        gTickPollSpentUs = 0;
    }
    IsoClip *selfClip = clip(slotIdx);
    if (selfClip) selfClip->lastPollWinUs = gTickPollWinUs;
    int64_t ns = 0;
    if (gTickPollSpentUs < CLIP_TICK_POLL_BUDGET_US) {
        uint64_t rem = CLIP_TICK_POLL_BUDGET_US - gTickPollSpentUs;
        unsigned dry = 1u;
        // Scan all 72 slots (skipping slots already polled in this window and
        // frozen/cached/wrapping clips) because playlists can visit pair slots
        // 40..71 before lower-numbered primary slots.
        for (uint32_t k = 0; k < MAX_CLIPS; ++k) {
            if (k == slotIdx) continue;
            IsoClip *oc = clip(k);
            if (oc && oc->open && oc->video && !oc->vSingleFrame && !oc->vloopReady &&
                !oc->vWrapWaiting && oc->lastPollWinUs != gTickPollWinUs && [oc->video isDry]) {
                dry++;
            }
        }
        uint64_t use = rem / (uint64_t)dry;
        ns = (int64_t)(use * 1000u);
    }
    uint64_t t0 = clipNowUs();
    BOOL ok = [v poll:ns];
    uint64_t t1 = clipNowUs();
    if (t1 > t0) {
        gTickPollSpentUs += t1 - t0;
        // If timer coalescing or VM jitter overslept a full window, do not let
        // the very next clip on the same tick immediately reset the budget.
        if (gTickPollSpentUs >= CLIP_TICK_POLL_BUDGET_US && t1 - gTickPollWinUs >= winUs) {
            gTickPollWinUs = t1;
        }
    }
    return ok;
}

bool iso_clip_frame(uint32_t i, uint64_t token, uint64_t slot, uint32_t fps, uint32_t *w, uint32_t *h) {
    @autoreleasepool {
        IsoClip *c = clip(i);
        if (!c || !w || !h) return false;
        int openState = clipPollOpen(c);
        if (token == 0 && fps == 0) {
            if (openState == 0) { *w = 3u; return false; }
            if (openState < 0) { *w = 4u; return false; }
            // slot == 1 prefetches a background rewind while an outgoing clip finishes playing.
            if (slot == 1 && c->video && [c->video hasSource] && !c->vSingleFrame && !c->vloopReady &&
                !c->vJob && c->hasLastRawDue && c->lastSlot > 0 &&
                clipNowUs() >= c->vRestartNotBeforeUs) {
                c->vJob = clipSubmitRestart(c, NO);
            }
            *w = (c->video || c->vRestartDropped || c->vSingleFrame || c->vloopReady) ? 0u : 5u;
            *h = 0u;
            return true;
        }
        if (!fps) return false;
        if (openState == 0) { *w = 3u; return false; }
        if (openState < 0) { *w = 4u; return false; }
        if (c->vSingleFrame) return bindImage(c, token, w, h);

        double stepSamples = 48000.0 * c->speed / (double)fps;
        int64_t rawDue = (int64_t)(((double)slot + 0.5) * stepSamples);
        bool subFrameLoop = c->loop && (double)c->length < stepSamples;
        int64_t due = (c->loop && !subFrameLoop) ? (rawDue % c->length) : rawDue;
        bool rewind = c->hasLastRawDue && rawDue < c->lastRawDue;
        c->hasLastRawDue = YES;
        c->lastRawDue = rawDue;
        c->lastSlot = slot;

        if (c->vloopReady) {
            size_t pick = 0;
            for (size_t k = 0; k < c->vloopCount; ++k) {
                if (c->vloopFrames[k].pts <= due) pick = k;
                else break;
            }
            if ((int)pick != c->vloopCurIdx || !c->image) {
                if (c->image) CVPixelBufferRelease(c->image);
                c->image = CVPixelBufferRetain(c->vloopFrames[pick].pb);
                c->vloopCurIdx = (int)pick;
            }
            return bindImage(c, token, w, h);
        }

        IsoTrack *v = c->video;
        if ((!v || ![v hasSource]) && !c->vRestartDropped) { *w = 5u; return false; }

        // Forward loop wraps hold the last picture; explicit backward rewinds
        // drop it so a stale frame never shows while restarting or on a late pts.
        if (rewind && (c->vWrapWaiting || !v || due < v->last || c->vPassFrames == 0)) {
            if (c->image) { CVPixelBufferRelease(c->image); c->image = NULL; }
            c->hasImagePts = NO;
        }
        if (c->vWrapWaiting || !v || due < v->last) {
            c->vWrapWaiting = YES;
            int sr = clipVideoTrySwapRestart(c);
            if (sr <= 0) {
                if (c->image) return bindImage(c, token, w, h);
                *w = 3u;
                return false;
            }
            v = c->video;
        }
        v->last = due;
        bool initDue = !(c->image && c->hasImagePts && c->imageDur > 0 &&
            c->imagePts <= INT64_MAX - c->imageDur && c->imagePts + c->imageDur > due);
        if (!clipPollTrack(i, v, initDue, fps)) {
            if (c->image) return bindImage(c, token, w, h);
            *w = 3u;
            return false;
        }
        if (!v->pending && !v->next && [v hasFailed]) return false;

        // Let ordinary advancing catch-up run via non-blocking per-track requests;
        // cap non-advancing or dense pictures and hold the current picture when hit.
        unsigned excessSteps = 0;
        size_t excessBytes = 0;
        uint64_t excessUs = 0;
        bool hasMaxPts = false;
        int64_t maxPts = 0;

        while (v->next && (samplePos(v->next) <= due || !c->image)) {
            int64_t nextPos = samplePos(v->next);
            bool advancing = !hasMaxPts || nextPos >= maxPts + CLIP_VIDEO_MIN_STEP;
            if (!advancing && c->image &&
                (excessSteps >= CLIP_VIDEO_EXCESS_STEPS ||
                 excessBytes >= CLIP_VIDEO_EXCESS_BYTES ||
                 excessUs >= CLIP_VIDEO_EXCESS_US)) {
                c->vPassIncomplete = YES;
                clipVLoopFree(c);
                break;
            }
            CVPixelBufferRef pb = CMSampleBufferGetImageBuffer(v->next);
            if (!pb) return false;
            size_t frameBytes = CVPixelBufferIsPlanar(pb)
                ? (CVPixelBufferGetBytesPerRowOfPlane(pb, 0) * CVPixelBufferGetHeightOfPlane(pb, 0) +
                   (CVPixelBufferGetPlaneCount(pb) > 1
                       ? CVPixelBufferGetBytesPerRowOfPlane(pb, 1) * CVPixelBufferGetHeightOfPlane(pb, 1)
                       : 0u))
                : (CVPixelBufferGetBytesPerRow(pb) * CVPixelBufferGetHeight(pb));
            if (c->isMkv && frameBytes > c->videoBytes) {
                size_t took = isoWebmTakeImageBytes(v->custom, frameBytes - c->videoBytes);
                c->videoBytes += took;
                if (frameBytes > c->videoBytes) {
                    size_t rem = frameBytes - c->videoBytes;
                    if (!clipVideoReserve(rem)) return false;
                    c->videoBytes += rem;
                }
            }
            if (c->image) CVPixelBufferRelease(c->image);
            c->image = CVPixelBufferRetain(pb);
            if (c->vPassFrames < 2u) c->vPassFrames++;
            if (c->vloopOk) clipVLoopAppend(c, nextPos, pb, frameBytes);
            // Only spend shared poll budget when the following sample can
            // still be due on this tick; otherwise let the ring refill off-thread.
            CMTime durT = CMSampleBufferGetDuration(v->next);
            int64_t dur = v->minFrameDur;
            if (CMTIME_IS_NUMERIC(durT) && durT.value > 0) {
                CMTime sc = CMTimeConvertScale(durT, 48000, kCMTimeRoundingMethod_RoundTowardZero);
                if (CMTIME_IS_NUMERIC(sc) && sc.value > 0) dur = sc.value;
            }
            c->imagePts = nextPos;
            c->imageDur = dur;
            c->hasImagePts = YES;
            bool moreDue = !(dur > 0 && nextPos <= INT64_MAX - dur && nextPos + dur > due);
            uint64_t t0 = clipNowUs();
            [v request];
            BOOL landed = clipPollTrack(i, v, moreDue, fps);
            uint64_t t1 = clipNowUs();
            if (landed && !v->next && [v hasFailed]) return false;
            if (advancing) {
                maxPts = nextPos;
                hasMaxPts = true;
            } else {
                excessSteps++;
                excessBytes += frameBytes;
                if (t1 > t0) excessUs += t1 - t0;
            }
            if (!landed) break;
        }
        clipVLoopMaybeSeal(c);
        clipVideoMaybePrefetch(c, due, subFrameLoop);
        return bindImage(c, token, w, h);
    }
}

static void clipZeroRange(IsoClip *c, int64_t from, int64_t to) {
    if (!c->cache || to <= from) return;
    int64_t start = from;
    if (to - start > CLIP_CACHE_SAMPLES) start = to - CLIP_CACHE_SAMPLES;
    for (int64_t p = start; p < to; ++p) {
        size_t idx = (size_t)((uint64_t)p % CLIP_CACHE_SAMPLES) * 2u;
        c->cache[idx] = 0.0f;
        c->cache[idx + 1u] = 0.0f;
    }
    if (c->cachedEnd <= c->cachedFrom || start > c->cachedEnd) {
        c->cachedFrom = start;
        c->cachedEnd = to;
    } else {
        if (to > c->cachedEnd) c->cachedEnd = to;
        if (c->cachedEnd - c->cachedFrom > CLIP_CACHE_SAMPLES) {
            c->cachedFrom = c->cachedEnd - CLIP_CACHE_SAMPLES;
        }
    }
}

static bool clipAppendBlock(IsoClip *c, CMBlockBufferRef data, int64_t srcOffsetSamples,
                            int64_t uBase, int64_t count) {
    if (!c->cache || !data || count <= 0) return true;
    int64_t uEnd = uBase + count;
    if (c->cachedEnd > c->cachedFrom && uBase > c->cachedEnd) {
        if (uBase - c->cachedEnd <= CLIP_HISTORY_SAMPLES / 2) {
            clipZeroRange(c, c->cachedEnd, uBase);
        } else {
            c->cachedFrom = uBase;
            c->cachedEnd = uBase;
        }
    }
    int64_t start = uBase;
    if (uEnd - start > CLIP_CACHE_SAMPLES) {
        srcOffsetSamples += (uEnd - CLIP_CACHE_SAMPLES) - start;
        start = uEnd - CLIP_CACHE_SAMPLES;
    }
    int64_t total = uEnd - start;
    size_t idx = (size_t)((uint64_t)start % CLIP_CACHE_SAMPLES);
    size_t first = CLIP_CACHE_SAMPLES - idx;
    const size_t frameBytes = 2u * sizeof(float);
    if ((size_t)total <= first) {
        if (CMBlockBufferCopyDataBytes(data, (size_t)srcOffsetSamples * frameBytes,
                                       (size_t)total * frameBytes, c->cache + idx * 2u)) return false;
    } else {
        if (CMBlockBufferCopyDataBytes(data, (size_t)srcOffsetSamples * frameBytes,
                                       first * frameBytes, c->cache + idx * 2u)) return false;
        if (CMBlockBufferCopyDataBytes(data, ((size_t)srcOffsetSamples + first) * frameBytes,
                                       ((size_t)total - first) * frameBytes, c->cache)) return false;
    }
    if (c->cachedEnd <= c->cachedFrom) {
        c->cachedFrom = start;
        c->cachedEnd = uEnd;
    } else {
        if (start < c->cachedFrom) c->cachedFrom = start;
        if (uEnd > c->cachedEnd) c->cachedEnd = uEnd;
        if (c->cachedEnd - c->cachedFrom > CLIP_CACHE_SAMPLES) {
            c->cachedFrom = c->cachedEnd - CLIP_CACHE_SAMPLES;
        }
    }
    return true;
}

static void clipDropAudioTrack(IsoClip *c) {
    IsoTrack *oldA = c->audio;
    if (oldA) {
        [oldA stop];
        if (oldA->file && (!c->video || oldA->file != c->video->file)) {
            __atomic_store_n(&oldA->file->cancelled, 1, __ATOMIC_RELEASE);
        }
    }
    c->audio = nil;
    c->aEnded = NO;
    c->aEpochDone = NO;
    c->aWaitSinceUs = 0;
}

// Release the consumed audio sample and refill the lookahead ring off-thread
// without populating a->next directly, so the next sample always passes through
// clipAudioStepNonblock's rate and discard accounting.
static void clipAudioConsume(IsoTrack *a, BOOL prime) {
    if (a->next) { CFRelease(a->next); a->next = NULL; }
    if (prime) [a prime];
}

static void clipLoopSeal(IsoClip *c) {
    c->loopFilled = c->length;
    c->loopReady = YES;
    clipCancelJob(&c->aJob);
    clipDropAudioTrack(c);
}

static bool clipLoopRecordSample(IsoClip *c, CMSampleBufferRef sb) {
    if (!c->loopPcm || c->loopReady || c->loopDirty || !sb) return true;
    int64_t f0 = samplePos(sb);
    int64_t num = CMSampleBufferGetNumSamples(sb);
    if (f0 >= c->length) {
        clipLoopSeal(c);
        return true;
    }
    int64_t f1 = f0 + num;
    if (f1 <= 0 || num <= 0) return true;
    int64_t copyFrom = f0 < 0 ? 0 : f0;
    int64_t copyTo = f1 > c->length ? c->length : f1;
    if (copyTo <= c->loopFilled) return true;
    if (copyFrom < c->loopFilled) copyFrom = c->loopFilled;
    CMBlockBufferRef data = CMSampleBufferGetDataBuffer(sb);
    if (!data) return false;
    int64_t count = copyTo - copyFrom;
    const size_t frameBytes = 2u * sizeof(float);
    if (CMBlockBufferCopyDataBytes(data, (size_t)(copyFrom - f0) * frameBytes,
                                   (size_t)count * frameBytes, c->loopPcm + (size_t)copyFrom * 2u)) {
        return false;
    }
    for (int64_t p = copyFrom * 2; p < copyTo * 2; ++p) {
        if (!isfinite(c->loopPcm[p])) c->loopPcm[p] = 0.0f;
    }
    c->loopFilled = copyTo;
    if (c->loopFilled >= c->length) clipLoopSeal(c);
    return true;
}

static void clipLoopFinishOnEof(IsoClip *c, IsoTrack *a) {
    if (!c->loopPcm || c->loopReady || c->loopDirty || !a || a->pending || a->next || !c->aEnded) return;
    if ([a hasFailed]) return;
    clipLoopSeal(c);
}

static void clipAudioMaybePrefetch(IsoClip *c, int64_t rawPos) {
    if (!c->loop || c->loopReady || c->audioFailed || c->aJob || !c->audio) return;
    if (c->loopPcm && !c->loopDirty) return;
    if (clipNowUs() < c->aRestartNotBeforeUs) return;
    int64_t filePos = rawPos % c->length;
    int64_t lead = c->length / 2;
    if (lead > CLIP_PREFETCH_LEAD_SAMPLES) lead = CLIP_PREFETCH_LEAD_SAMPLES;
    if (!c->aEnded && !c->aEpochDone && filePos + lead < c->length) return;
    c->aJob = clipSubmitRestart(c, YES);
}

static int clipAudioTrySwapRestart(IsoClip *c, BOOL keepCache, int64_t newEpoch, int64_t resetPos) {
    if (!c->aJob) {
        if ((c->audio || c->aRestartDropped) && clipNowUs() >= c->aRestartNotBeforeUs) {
            c->aJob = clipSubmitRestart(c, YES);
        }
        return 0;
    }
    IsoClipJob *j = c->aJob;
    pthread_mutex_lock(&j->mu);
    BOOL done = j->done;
    BOOL ok = j->ok;
    BOOL busy = j->busy;
    uint64_t elapsed = j->elapsedUs;
    pthread_mutex_unlock(&j->mu);
    if (!done) return 0;

    c->aJob = nil;
    if (elapsed > CLIP_SLOW_RESTART_US) {
        uint64_t cd = elapsed > CLIP_MAX_COOLDOWN_US ? CLIP_MAX_COOLDOWN_US : elapsed;
        c->aRestartNotBeforeUs = clipNowUs() + cd;
    }
    if (!ok) {
        if (busy && c->isMkv) {
            // Transient Vorbis child-cap contention: keep cached PCM, drop the
            // old track to release its child slot, and retry without failing.
            if (c->audio) {
                clipDropAudioTrack(c);
                c->aRestartDropped = YES;
                c->aRestartNotBeforeUs = 0;
                c->aJob = clipSubmitRestart(c, YES);
            } else {
                c->aRestartNotBeforeUs = clipNowUs() + 20000u;
            }
            return 0;
        }
        c->aRestartDropped = NO;
        c->audioFailed = YES;
        clipDropAudioTrack(c);
        return -1;
    }
    if (keepCache) {
        if (c->cachedEnd > c->cachedFrom && newEpoch == c->audioEpoch + 1) {
            int64_t boundary = newEpoch * c->length;
            if (boundary > c->cachedEnd && boundary - c->cachedEnd <= CLIP_HISTORY_SAMPLES / 2) {
                clipZeroRange(c, c->cachedEnd, boundary);
            }
        }
    } else {
        c->cachedFrom = resetPos;
        c->cachedEnd = resetPos;
        c->audioMax = resetPos;
    }
    c->audioEpoch = newEpoch;
    if (c->loopPcm && !c->loopReady) {
        memset(c->loopPcm, 0, (size_t)c->length * 2u * sizeof(float));
        c->loopFilled = 0;
        c->loopDirty = NO;
    }
    clipDropAudioTrack(c);
    c->audio = j->audio;
    c->aRestartDropped = NO;
    j->audio = nil;
    c->aEnded = (c->audio && c->audio->next == NULL);
    c->aPendingSlow = NO;
    c->aDiscarding = NO;
    c->hasAMaxEnd = NO;
    c->aMaxEnd = 0;
    c->aObsSteps = 0;
    c->aObsFrames = 0;
    c->aObsUs = 0;
    c->aObsOutUs = 0;
    c->aObsBadBytes = 0;
    c->aSlowUs = 0;
    c->aSlowOutUs = 0;
    c->aLoadAtUs = 0;
    c->aLoadPct = 0;
    c->aHeavyStreak = 0;
    c->aResetPending = NO;
    return 1;
}

static void clipAudioObsClear(IsoClip *c) {
    c->aObsSteps = 0;
    c->aObsFrames = 0;
    c->aObsUs = 0;
    c->aObsOutUs = 0;
    c->aObsBadBytes = 0;
}

static void clipAudioMarkThrottled(IsoClip *c) {
    c->aThrottled = YES;
    c->aSlowUs = 0;
    c->aSlowOutUs = 0;
    c->aLoadAtUs = 0;
    c->aLoadPct = 0;
    c->aHeavyStreak = 0;
    clipAudioObsClear(c);
}

static unsigned clipAudioRatioPct(uint64_t us, uint64_t outUs) {
    if (outUs == 0) return 1000u;
    if (us / 10u >= outUs) return 1000u;
    return (unsigned)((us * 100u) / outUs);
}

static unsigned clipAudioOtherLoadPct(IsoClip *c, uint64_t now) {
    unsigned sum = 0;
    for (unsigned k = 0; k < MAX_CLIPS; ++k) {
        IsoClip *x = (__bridge IsoClip *)clips[k];
        if (!x || x == c || x->aThrottled || x->audioFailed || x->loopReady ||
            x->aLoadAtUs == 0 || now < x->aLoadAtUs ||
            now - x->aLoadAtUs > CLIP_AUDIO_LOAD_TTL_US) {
            continue;
        }
        sum += x->aLoadPct;
    }
    return sum;
}

static uint64_t clipAudioAdvOutUs(uint64_t advFrames, double speed) {
    if (advFrames == 0 || !(speed > 0.0)) return 0;
    double us = ((double)advFrames / speed) * (1000000.0 / 48000.0);
    if (!(us > 0.0)) return 0;
    if (us >= 10000000.0) return 10000000u;
    return (uint64_t)us;
}

static void clipAudioWinBegin(IsoClip *c, uint64_t now) {
    if (gAudioThrottle.winStartUs == 0 || now < gAudioThrottle.winStartUs ||
        now - gAudioThrottle.winStartUs >= CLIP_AUDIO_WIN_US) {
        gAudioThrottle.winStartUs = now ? now : 1u;
        gAudioThrottle.steps = 0;
        gAudioThrottle.us = 0;
        gAudioThrottle.bytes = 0;
    }
    if (c->audioWinStart != gAudioThrottle.winStartUs) {
        c->audioWinStart = gAudioThrottle.winStartUs;
        c->aThSteps = 0;
        c->aThUs = 0;
        c->aThBytes = 0;
        c->aDiscSteps = 0;
        c->aDiscUs = 0;
        c->aDiscBytes = 0;
    }
}

static bool clipAudioThrottleExhausted(IsoClip *c) {
    if (c->aThSteps >= CLIP_AUDIO_TH_CLIP_STEPS ||
        c->aThUs >= CLIP_AUDIO_TH_CLIP_US ||
        c->aThBytes >= CLIP_AUDIO_TH_CLIP_BYTES) {
        return true;
    }
    return c->aThSteps >= 1u &&
           (gAudioThrottle.steps >= CLIP_AUDIO_TH_SHARED_STEPS ||
            gAudioThrottle.us >= CLIP_AUDIO_TH_SHARED_US ||
            gAudioThrottle.bytes >= CLIP_AUDIO_TH_SHARED_BYTES);
}

static bool clipAudioDiscardExhausted(IsoClip *c) {
    return c->aDiscSteps >= CLIP_AUDIO_DISC_MAX_STEPS ||
           c->aDiscUs >= CLIP_AUDIO_DISC_MAX_US ||
           c->aDiscBytes >= CLIP_AUDIO_DISC_MAX_BYTES;
}

// Leave ordinary clips unrestricted; throttle only clips whose sustained reads
// average fewer than 15 frames, exceed real-time mixer cost, or stay >= 15%
// of real time while active clips together exceed 70%.
static bool clipAudioStepAllow(IsoClip *c, bool checkDiscard, uint64_t *waitOut) {
    *waitOut = 0;
    if (!c->aThrottled) {
        if (c->aPendingSlow) return true;
        if (checkDiscard && clipAudioDiscardExhausted(c)) return false;
        *waitOut = CLIP_AUDIO_NORMAL_WAIT_US;
        return true;
    }
    if (clipAudioThrottleExhausted(c)) return false;
    if (c->aPendingSlow) return true;
    uint64_t remC = CLIP_AUDIO_TH_CLIP_US > c->aThUs ? (CLIP_AUDIO_TH_CLIP_US - c->aThUs) : 0u;
    uint64_t remG = CLIP_AUDIO_TH_SHARED_US > gAudioThrottle.us ? (CLIP_AUDIO_TH_SHARED_US - gAudioThrottle.us) : 0u;
    *waitOut = remC < remG ? remC : remG;
    return true;
}

static void clipAudioObserveRead(IsoClip *c, bool wasTh, bool wasPs,
                                 uint64_t adv, uint64_t dt, size_t bytes,
                                 bool caughtUp, uint64_t now) {
    if (adv > 1000000u) adv = 1000000u;
    uint64_t outUs = clipAudioAdvOutUs(adv, c->speed);
    if (wasTh) {
        if (wasPs) return;
        if (c->aThSteps < 2u && !caughtUp) return;
        c->aObsSteps++;
        c->aObsFrames += adv;
        c->aObsUs += dt;
        c->aObsOutUs += outUs;
        unsigned obsPct = clipAudioRatioPct(c->aObsUs, c->aObsOutUs);
        unsigned other = (obsPct < CLIP_AUDIO_HEAVY_PCT) ? 0u : clipAudioOtherLoadPct(c, now);
        bool fits = obsPct < CLIP_AUDIO_HEAVY_PCT || other == 0u ||
                    other + obsPct <= CLIP_AUDIO_TOTAL_PCT;
        if (fits &&
            c->aObsFrames >= (uint64_t)c->aObsSteps * CLIP_AUDIO_MIN_AVG_FRAMES &&
            c->aObsUs <= c->aObsOutUs / 2u &&
            (c->aObsSteps >= CLIP_AUDIO_OBS_STEPS ||
             (c->aObsSteps >= CLIP_AUDIO_UNMARK_STEPS &&
              c->aObsFrames >= CLIP_AUDIO_UNMARK_FRAMES))) {
            c->aThrottled = NO;
            c->aSlowUs = 0;
            c->aSlowOutUs = 0;
            c->aLoadPct = obsPct;
            c->aLoadAtUs = now ? now : 1u;
            c->aHeavyStreak = 0;
            clipAudioObsClear(c);
        } else if (c->aObsSteps >= CLIP_AUDIO_OBS_STEPS) {
            clipAudioObsClear(c);
        }
        return;
    }
    c->aObsSteps++;
    c->aObsFrames += adv;
    if (adv < CLIP_AUDIO_MIN_AVG_FRAMES) c->aObsBadBytes += bytes;
    if (c->aObsBadBytes >= CLIP_AUDIO_OBS_BAD_BYTES) {
        clipAudioMarkThrottled(c);
        return;
    }
    if (c->aObsSteps >= CLIP_AUDIO_OBS_STEPS) {
        bool low = c->aObsFrames < (uint64_t)CLIP_AUDIO_OBS_STEPS * CLIP_AUDIO_MIN_AVG_FRAMES;
        clipAudioObsClear(c);
        if (low) {
            clipAudioMarkThrottled(c);
            return;
        }
    }
    c->aSlowUs += dt;
    c->aSlowOutUs += outUs;
    if (c->aSlowUs >= CLIP_AUDIO_SLOW_WIN_US ||
        c->aSlowOutUs >= CLIP_AUDIO_SLOW_WIN_US) {
        unsigned pct = clipAudioRatioPct(c->aSlowUs, c->aSlowOutUs);
        unsigned other = (pct < CLIP_AUDIO_HEAVY_PCT) ? 0u : clipAudioOtherLoadPct(c, now);
        if (c->aSlowUs >= CLIP_AUDIO_SLOW_WIN_US && c->aSlowUs > c->aSlowOutUs) {
            clipAudioMarkThrottled(c);
            return;
        }
        if (pct >= CLIP_AUDIO_HEAVY_PCT && other > 0u &&
            other + pct > CLIP_AUDIO_TOTAL_PCT) {
            if (++c->aHeavyStreak >= 2u) {
                clipAudioMarkThrottled(c);
                return;
            }
        } else {
            c->aHeavyStreak = 0;
        }
        c->aLoadPct = pct;
        c->aLoadAtUs = now ? now : 1u;
        c->aSlowUs = 0;
        c->aSlowOutUs = 0;
    }
}

// Poll one off-mixer AVAssetReader audio step. Returns 1 when a sample or EOF
// landed, 0 when throttled or still pending, -1 on reader failure or stall.
static int clipAudioStepNonblock(IsoClip *c, IsoTrack *a, int64_t rawPos, bool checkDiscard) {
    if (!a) return -1;
    if (c->aEnded || c->aEpochDone) return 1;
    uint64_t waitUs = 0;
    if (!clipAudioStepAllow(c, checkDiscard, &waitUs)) return 0;
    bool wasTh = c->aThrottled ? true : false;
    bool wasPs = c->aPendingSlow ? true : false;
    uint64_t t0 = clipNowUs();
    if (!a->pending && !a->next) [a request];
    BOOL landed = [a poll:(int64_t)(waitUs * 1000u)];
    uint64_t t1 = clipNowUs();
    uint64_t dt = (t1 > t0) ? (t1 - t0) : 0u;
    if (!landed) {
        c->aPendingSlow = YES;
        if (wasTh) {
            c->aThSteps++;
            gAudioThrottle.steps++;
            c->aThUs += dt;
            gAudioThrottle.us += dt;
            if (waitUs >= CLIP_AUDIO_TH_CLIP_US) {
                clipAudioObsClear(c);
            } else if (!wasPs) {
                c->aObsUs += dt;
            }
        } else if (!wasPs) {
            c->aSlowUs += dt;
            if (c->aSlowUs >= CLIP_AUDIO_SLOW_WIN_US) {
                if (c->aSlowUs > c->aSlowOutUs) {
                    clipAudioMarkThrottled(c);
                } else {
                    c->aSlowUs = 0;
                    c->aSlowOutUs = 0;
                }
            }
        }
        if (c->aWaitSinceUs == 0) {
            c->aWaitSinceUs = t1 ? t1 : 1u;
        } else if (t1 >= c->aWaitSinceUs && t1 - c->aWaitSinceUs >= CLIP_AUDIO_STALL_US) {
            return -1;
        }
        return 0;
    }
    c->aWaitSinceUs = 0;
    c->aPendingSlow = NO;
    if (!a->next) {
        if ([a hasFailed]) return -1;
        c->aEnded = YES;
        return 1;
    }
    size_t stepBytes = CMSampleBufferGetTotalSampleSize(a->next);
    if (wasTh) {
        c->aThSteps++;
        gAudioThrottle.steps++;
        c->aThUs += dt;
        gAudioThrottle.us += dt;
        c->aThBytes += stepBytes;
        gAudioThrottle.bytes += stepBytes;
    }
    int64_t pktFrames = (int64_t)CMSampleBufferGetNumSamples(a->next);
    int64_t newEnd = c->audioEpoch * c->length + samplePos(a->next) + pktFrames;
    if (c->loop) {
        int64_t epochEnd = (c->audioEpoch + 1) * c->length;
        if (newEnd > epochEnd) newEnd = epochEnd;
    }
    uint64_t adv = 0;
    if (c->hasAMaxEnd) {
        if (newEnd > c->aMaxEnd) adv = (uint64_t)(newEnd - c->aMaxEnd);
    } else if (pktFrames > 0) {
        adv = (uint64_t)pktFrames;
    }
    if (!c->hasAMaxEnd || newEnd > c->aMaxEnd) {
        c->aMaxEnd = newEnd;
        c->hasAMaxEnd = YES;
    }
    if (checkDiscard && !wasTh && newEnd <= rawPos) {
        c->aDiscSteps++;
        c->aDiscUs += dt;
        c->aDiscBytes += stepBytes;
    }
    clipAudioObserveRead(c, wasTh, wasPs, adv, dt, stepBytes, newEnd > rawPos, t1);
    return 1;
}

static inline void clipWriteStereo(float *dst, size_t j, float l, float r) {
    dst[j] = isfinite(l) ? l : 0.0f;
    dst[128u + j] = isfinite(r) ? r : 0.0f;
}

static inline void clipWriteLoop(const IsoClip *c, float *dst, size_t j, int64_t rawPos) {
    size_t idx = (size_t)((uint64_t)rawPos % (uint64_t)c->length) * 2u;
    clipWriteStereo(dst, j, c->loopPcm[idx], c->loopPcm[idx + 1u]);
}

// The graph uses two 128-sample planes (L then R); the decoder produces interleaved stereo.
bool iso_clip_pcm(uint32_t i, uint64_t start, float *dst, size_t n) {
    @autoreleasepool {
        IsoClip *c = clip(i);
        if (!c || !dst || n != 256 || start > UINT64_C(1000000000000)) return false;
        int openState = clipPollOpen(c);
        if (openState == 0) {
            memset(dst, 0, n * sizeof(float));
            return true;
        }
        if (openState < 0 || c->audioFailed || (!c->audio && !c->aRestartDropped && !c->loopReady) || (!c->cache && !c->loopReady)) {
            return false;
        }
        if (c->loopReady) {
            for (size_t j = 0; j < 128; ++j) {
                int64_t rawPos = (int64_t)(((double)(start + j)) * c->speed);
                if (rawPos < 0) rawPos = 0;
                clipWriteLoop(c, dst, j, rawPos);
            }
            return true;
        }
        IsoTrack *a = c->audio;
        clipAudioWinBegin(c, clipNowUs());
        bool readBlocked = false;
        int64_t lastRawPos = 0;

        for (size_t j = 0; j < 128; ++j) {
            int64_t rawPos = (int64_t)(((double)(start + j)) * c->speed);
            if (rawPos < 0) rawPos = 0;
            lastRawPos = rawPos;
            if (!c->loop && rawPos >= c->length) {
                clipWriteStereo(dst, j, 0.0f, 0.0f);
                continue;
            }
            if (c->loopReady) {
                clipWriteLoop(c, dst, j, rawPos);
                continue;
            }
            if (c->aResetPending) {
                a = nil;
                int sr = clipAudioTrySwapRestart(c, NO, c->aResetEpoch, c->aResetPos);
                a = c->audio;
                if (sr < 0) return false;
                if (sr == 0) { clipWriteStereo(dst, j, 0.0f, 0.0f); continue; }
                a = c->audio;
                clipLoopFinishOnEof(c, a);
                if (c->loopReady) {
                    clipWriteLoop(c, dst, j, rawPos);
                    continue;
                }
            }
            if (rawPos >= c->cachedFrom && rawPos < c->cachedEnd) {
                if (rawPos > c->audioMax) c->audioMax = rawPos;
                size_t idx = (size_t)((uint64_t)rawPos % CLIP_CACHE_SAMPLES) * 2u;
                clipWriteStereo(dst, j, c->cache[idx], c->cache[idx + 1u]);
                continue;
            }
            int64_t targetEpoch = c->loop ? (rawPos / c->length) : 0;
            if (!c->audioStarted) {
                c->audioStarted = YES;
                c->audioEpoch = targetEpoch;
                c->audioMax = rawPos;
                clipLoopFinishOnEof(c, a);
                if (c->loopReady) {
                    clipWriteLoop(c, dst, j, rawPos);
                    continue;
                }
            }
            if (c->audioMax >= 0 && rawPos < c->audioMax) {
                if (c->audioMax - rawPos <= CLIP_HISTORY_SAMPLES) {
                    clipWriteStereo(dst, j, 0.0f, 0.0f);
                    continue;
                }
                if (c->aThrottled && clipAudioThrottleExhausted(c)) { clipWriteStereo(dst, j, 0.0f, 0.0f); continue; }
                c->aResetPending = YES;
                c->aResetPos = rawPos;
                c->aResetEpoch = targetEpoch;
                a = nil;
                int sr = clipAudioTrySwapRestart(c, NO, targetEpoch, rawPos);
                a = c->audio;
                if (sr < 0) return false;
                if (sr == 0) { clipWriteStereo(dst, j, 0.0f, 0.0f); continue; }
                a = c->audio;
                clipLoopFinishOnEof(c, a);
                if (c->loopReady) {
                    clipWriteLoop(c, dst, j, rawPos);
                    continue;
                }
            }
            if (rawPos > c->audioMax) c->audioMax = rawPos;

            if (targetEpoch > c->audioEpoch) {
                if (a && c->loopPcm && !c->loopReady && !c->loopDirty) {
                    while (!c->loopReady && !readBlocked) {
                        if (!a->next) {
                            if (c->aEnded || c->aEpochDone) break;
                            int pr = clipAudioStepNonblock(c, a, rawPos, true);
                            if (pr < 0) {
                                c->audioFailed = YES;
                                clipDropAudioTrack(c);
                                return false;
                            }
                            if (pr == 0) { readBlocked = true; break; }
                            if (!a->next) break;
                        }
                        if (!clipLoopRecordSample(c, a->next)) {
                            c->audioFailed = YES;
                            clipDropAudioTrack(c);
                            return false;
                        }
                        if (c->loopReady) break;
                        clipAudioConsume(a, !c->aThrottled);
                    }
                    if (!c->loopReady) clipLoopFinishOnEof(c, a);
                    if (c->loopReady) {
                        clipWriteLoop(c, dst, j, rawPos);
                        continue;
                    }
                    if (readBlocked) { clipWriteStereo(dst, j, 0.0f, 0.0f); continue; }
                }
                if (c->aThrottled && clipAudioThrottleExhausted(c)) { clipWriteStereo(dst, j, 0.0f, 0.0f); continue; }
                a = nil;
                int sr = clipAudioTrySwapRestart(c, YES, targetEpoch, rawPos);
                a = c->audio;
                if (sr < 0) return false;
                if (sr == 0) { clipWriteStereo(dst, j, 0.0f, 0.0f); continue; }
                a = c->audio;
                clipLoopFinishOnEof(c, a);
                if (c->loopReady) {
                    clipWriteLoop(c, dst, j, rawPos);
                    continue;
                }
            }

            if (!a) {
                int sr = clipAudioTrySwapRestart(c, YES, targetEpoch, rawPos);
                a = c->audio;
                if (sr < 0) return false;
                if (sr == 0 || !a) { clipWriteStereo(dst, j, 0.0f, 0.0f); continue; }
            }
            while (!readBlocked) {
                if (!a->next) {
                    if (c->aEnded || c->aEpochDone) break;
                    int pr = clipAudioStepNonblock(c, a, rawPos, c->aDiscarding ? true : false);
                    if (pr < 0) {
                        c->audioFailed = YES;
                        clipDropAudioTrack(c);
                        return false;
                    }
                    if (pr == 0) { readBlocked = true; break; }
                    if (!a->next) break;
                }
                if (c->loopPcm && !c->loopReady && !c->loopDirty) {
                    if (!clipLoopRecordSample(c, a->next)) {
                        c->audioFailed = YES;
                        clipDropAudioTrack(c);
                        return false;
                    }
                    if (c->loopReady) break;
                }
                int64_t base = samplePos(a->next);
                int64_t num = CMSampleBufferGetNumSamples(a->next);
                int64_t uBase = c->audioEpoch * c->length + base;
                int64_t uEnd = uBase + num;
                if (c->loop) {
                    int64_t epochEnd = (c->audioEpoch + 1) * c->length;
                    if (uBase >= epochEnd) {
                        CFRelease(a->next);
                        a->next = NULL;
                        c->aEpochDone = YES;
                        break;
                    }
                    if (uEnd > epochEnd) uEnd = epochEnd;
                }
                if (rawPos >= uEnd) {
                    if (uEnd > c->cachedEnd && rawPos - uEnd < CLIP_CACHE_SAMPLES) {
                        CMBlockBufferRef data = CMSampleBufferGetDataBuffer(a->next);
                        if (data) {
                            int64_t sliceFrom = (c->cachedEnd > uBase && c->cachedEnd < uEnd) ? c->cachedEnd : uBase;
                            if (uEnd - sliceFrom > CLIP_HISTORY_SAMPLES / 2) sliceFrom = uEnd - CLIP_HISTORY_SAMPLES / 2;
                            if (!clipAppendBlock(c, data, sliceFrom - uBase, sliceFrom, uEnd - sliceFrom)) {
                                c->audioFailed = YES;
                                clipDropAudioTrack(c);
                                return false;
                            }
                        }
                    }
                    c->aDiscarding = YES;
                    clipAudioConsume(a, !c->aThrottled);
                    continue;
                }
                c->aDiscarding = NO;
                if (rawPos < uBase) {
                    if (uBase - rawPos <= CLIP_HISTORY_SAMPLES / 2) {
                        int64_t fillTo = rawPos + (int64_t)(128u - j);
                        if (fillTo > uBase) fillTo = uBase;
                        int64_t fillFrom = (c->cachedEnd > c->cachedFrom && c->cachedEnd <= rawPos) ? c->cachedEnd : rawPos;
                        clipZeroRange(c, fillFrom, fillTo);
                    }
                    break;
                }
                CMBlockBufferRef data = CMSampleBufferGetDataBuffer(a->next);
                if (!data) {
                    c->audioFailed = YES;
                    clipDropAudioTrack(c);
                    return false;
                }
                int64_t fillFrom = (c->cachedEnd > c->cachedFrom && c->cachedEnd > uBase && c->cachedEnd <= rawPos)
                    ? c->cachedEnd : uBase;
                int64_t fillTo = uEnd;
                if (fillTo - fillFrom > CLIP_HISTORY_SAMPLES / 2) {
                    fillTo = rawPos + 16384;
                    if (fillTo > uEnd) fillTo = uEnd;
                    if (fillTo - fillFrom > CLIP_HISTORY_SAMPLES / 2) fillFrom = fillTo - CLIP_HISTORY_SAMPLES / 2;
                }
                if (!clipAppendBlock(c, data, fillFrom - uBase, fillFrom, fillTo - fillFrom)) {
                    c->audioFailed = YES;
                    clipDropAudioTrack(c);
                    return false;
                }
                if (fillTo >= uEnd) {
                    clipAudioConsume(a, !c->aThrottled);
                }
                break;
            }
            if (!c->loopReady && c->aEnded && !a->pending && !a->next && [a hasFailed]) {
                c->audioFailed = YES;
                clipDropAudioTrack(c);
                return false;
            }
            if (!c->loopReady) clipLoopFinishOnEof(c, a);
            if (c->loopReady) {
                clipWriteLoop(c, dst, j, rawPos);
                continue;
            }
            if ((c->aEnded || c->aEpochDone) && !a->pending && !a->next && rawPos >= c->cachedEnd) {
                int64_t fillTo = rawPos + (int64_t)(128u - j);
                if (c->loop) {
                    int64_t epochEnd = (c->audioEpoch + 1) * c->length;
                    if (fillTo > epochEnd) fillTo = epochEnd;
                } else if (fillTo > c->length) {
                    fillTo = c->length;
                }
                if (fillTo > rawPos) {
                    int64_t fillFrom = (c->cachedEnd > c->cachedFrom && c->cachedEnd <= rawPos) ? c->cachedEnd : rawPos;
                    clipZeroRange(c, fillFrom, fillTo);
                }
            }
            if (rawPos >= c->cachedFrom && rawPos < c->cachedEnd) {
                size_t idx = (size_t)((uint64_t)rawPos % CLIP_CACHE_SAMPLES) * 2u;
                clipWriteStereo(dst, j, c->cache[idx], c->cache[idx + 1u]);
            } else {
                clipWriteStereo(dst, j, 0.0f, 0.0f);
            }
        }
        clipAudioMaybePrefetch(c, lastRawPos);
        return true;
    }
}

// Scope latency-sensitive framework work to active recording / streaming.
// Blocking encoder IPC stays off the realtime deadline thread.
void iso_lift_nonui_task_role(void) {
    struct task_category_policy pol = {0};
    mach_msg_type_number_t count = TASK_CATEGORY_POLICY_COUNT;
    boolean_t get_default = 0;
    kern_return_t got = task_policy_get(mach_task_self(), TASK_CATEGORY_POLICY,
                                        (task_policy_t)&pol, &count, &get_default);
    if (got != KERN_SUCCESS || pol.role != TASK_NONUI_APPLICATION) return;
    pol.role = TASK_BACKGROUND_APPLICATION;
    (void)task_policy_set(mach_task_self(), TASK_CATEGORY_POLICY,
                          (task_policy_t)&pol, TASK_CATEGORY_POLICY_COUNT);
}

static _Thread_local void *activity;
void iso_activity(bool start) {
    @autoreleasepool {
        if (start && !activity) {
            iso_lift_nonui_task_role();
            pthread_set_qos_class_self_np(QOS_CLASS_USER_INTERACTIVE, 0);
            id token = [[NSProcessInfo processInfo]
                beginActivityWithOptions:NSActivityUserInitiatedAllowingIdleSystemSleep | NSActivityLatencyCritical
                reason:@"Real-time video encoding"];
            activity = (__bridge_retained void *)token;
        } else if (!start && activity) {
            [[NSProcessInfo processInfo] endActivity:CFBridgingRelease(activity)];
            activity = NULL;
            pthread_set_qos_class_self_np(QOS_CLASS_DEFAULT, 0);
        }
    }
}

// Publish a complete local file without replacing an existing destination.
bool iso_publish(const char *from, size_t n, const char *to, size_t m) {
    if (!n || !m || memchr(from, 0, n) || memchr(to, 0, m)) return false;
    @autoreleasepool {
        NSString *src = [[NSString alloc] initWithBytes:from length:n encoding:NSUTF8StringEncoding];
        NSString *dst = [[NSString alloc] initWithBytes:to length:m encoding:NSUTF8StringEncoding];
        if (!src || !dst || link(src.fileSystemRepresentation, dst.fileSystemRepresentation)) return false;
        unlink(src.fileSystemRepresentation);
        return true;
    }
}

#include <errno.h>
#include <fcntl.h>

bool iso_save_png(const char *path, size_t size, const uint8_t *data, size_t count) {
    @autoreleasepool {
        if (!size || memchr(path, 0, size)) return false;
        NSString *name = [[NSString alloc] initWithBytes:path length:size encoding:NSUTF8StringEncoding];
        if (!name.isAbsolutePath || ![name.pathExtension.lowercaseString isEqual:@"png"]) return false;
        NSData *png = [[NSData alloc] initWithBase64EncodedData:[NSData dataWithBytes:data length:count] options:0];
        if (!png.length) return false;
        const char *cpath = name.fileSystemRepresentation;
        int fd;
        do fd = open(cpath, O_WRONLY | O_CREAT | O_EXCL | O_NOFOLLOW_ANY | O_CLOEXEC, 0600);
        while (fd < 0 && errno == EINTR);
        if (fd < 0) return false;
        const uint8_t *p = (const uint8_t *)png.bytes;
        size_t rem = png.length;
        bool ok = true;
        while (rem) {
            ssize_t w = write(fd, p, rem);
            if (w < 0 && errno == EINTR) continue;
            if (w <= 0) { ok = false; break; }
            p += (size_t)w;
            rem -= (size_t)w;
        }
        if (close(fd) != 0) ok = false;
        if (!ok) (void)unlink(cpath);
        return ok;
    }
}

// The input is a borrowed, top-down, premultiplied BGRA bitmap.
static uint64_t encode_image_b64(const uint8_t *pixels, size_t count, uint32_t w, uint32_t h,
                                 bool jpeg, double quality, uint8_t *output, size_t capacity) {
    @autoreleasepool {
        if (!w || !h || (uint64_t)w * h > 16777216 || count != (size_t)w * h * 4) return 0;
        CGColorSpaceRef space = CGColorSpaceCreateDeviceRGB();
        CGDataProviderRef provider = CGDataProviderCreateWithData(NULL, pixels, count, NULL);
        CGImageRef image = CGImageCreate(w, h, 8, 32, w * 4, space,
            kCGBitmapByteOrder32Little | kCGImageAlphaPremultipliedFirst, provider,
            NULL, false, kCGRenderingIntentDefault);
        CGDataProviderRelease(provider);
        CGColorSpaceRelease(space);
        if (!image) return 0;
        NSMutableData *data = [NSMutableData data];
        CGImageDestinationRef dst = CGImageDestinationCreateWithData(
            (__bridge CFMutableDataRef)data, jpeg ? CFSTR("public.jpeg") : CFSTR("public.png"), 1, NULL);
        if (dst) {
            NSDictionary *props = nil;
            if (jpeg) {
                double q = isfinite(quality) ? quality : 0.75;
                if (q < 0.0) q = 0.0;
                if (q > 1.0) q = 1.0;
                props = @{ (__bridge NSString *)kCGImageDestinationLossyCompressionQuality: @(q) };
            }
            CGImageDestinationAddImage(dst, image, (__bridge CFDictionaryRef)props);
        }
        CGImageRelease(image);
        bool ok = dst && CGImageDestinationFinalize(dst);
        if (dst) CFRelease(dst);
        if (!ok || data.length > capacity) return 0;
        NSData *encoded = [data base64EncodedDataWithOptions:0];
        if (encoded.length > capacity) return 0;
        memcpy(output, encoded.bytes, encoded.length);
        return encoded.length;
    }
}

uint64_t iso_png(const uint8_t *pixels, size_t count, uint32_t w, uint32_t h, bool jpeg,
                 uint8_t *output, size_t capacity) {
    return encode_image_b64(pixels, count, w, h, jpeg, 0.75, output, capacity);
}

uint64_t iso_jpeg(const uint8_t *pixels, size_t count, uint32_t w, uint32_t h, double quality,
                  uint8_t *output, size_t capacity) {
    return encode_image_b64(pixels, count, w, h, true, quality, output, capacity);
}

// --- Atomic no-follow picture file handles & immutable still surfaces ---
enum { PIC_FILE_SLOTS = 16, STILL_POOL_SLOTS = 384, STILL_BIND_SLOTS = 256 };
_Static_assert(STILL_POOL_SLOTS < 65535, "still id slot bits");

static pthread_mutex_t pic_file_lock = PTHREAD_MUTEX_INITIALIZER;
static int pic_fds[PIC_FILE_SLOTS];
static bool pic_fds_ready = false;

int64_t iso_picture_open(const uint8_t *path, size_t n, uint64_t max_bytes, uint64_t *size) {
    if (!path || !n || n >= PATH_MAX || memchr(path, 0, n) || path[0] != '/' || !size) return -1;
    char cpath[PATH_MAX];
    memcpy(cpath, path, n);
    cpath[n] = '\0';
    int fd = open(cpath, O_RDONLY | O_CLOEXEC | O_NONBLOCK | O_NOFOLLOW_ANY);
    if (fd < 0) return -1;
    struct stat st;
    char actual[MAXPATHLEN], canonical[PATH_MAX];
    if (fstat(fd, &st) || !S_ISREG(st.st_mode) || st.st_size < 0 || (uint64_t)st.st_size > max_bytes ||
        fcntl(fd, F_GETPATH, actual) || !realpath(cpath, canonical) || strcmp(canonical, actual)) {
        close(fd);
        return -1;
    }
    pthread_mutex_lock(&pic_file_lock);
    if (!pic_fds_ready) {
        for (unsigned i = 0; i < PIC_FILE_SLOTS; ++i) pic_fds[i] = -1;
        pic_fds_ready = true;
    }
    int64_t handle = -1;
    for (unsigned i = 0; i < PIC_FILE_SLOTS; ++i) {
        if (pic_fds[i] < 0) {
            pic_fds[i] = fd;
            handle = (int64_t)(i + 1u);
            break;
        }
    }
    pthread_mutex_unlock(&pic_file_lock);
    if (handle < 0) { close(fd); return -1; }
    *size = (uint64_t)st.st_size;
    return handle;
}

int64_t iso_picture_read(int64_t handle, uint8_t *dst, size_t n) {
    if (handle < 1 || handle > PIC_FILE_SLOTS || (!dst && n)) return -1;
    pthread_mutex_lock(&pic_file_lock);
    int fd = pic_fds_ready ? pic_fds[handle - 1] : -1;
    pthread_mutex_unlock(&pic_file_lock);
    if (fd < 0) return -1;
    if (!n) return 0;
    ssize_t got;
    do { got = read(fd, dst, n); } while (got < 0 && errno == EINTR);
    return got < 0 ? -1 : (int64_t)got;
}

void iso_picture_close(int64_t handle) {
    if (handle < 1 || handle > PIC_FILE_SLOTS) return;
    pthread_mutex_lock(&pic_file_lock);
    int fd = -1;
    if (pic_fds_ready) {
        fd = pic_fds[handle - 1];
        pic_fds[handle - 1] = -1;
    }
    pthread_mutex_unlock(&pic_file_lock);
    if (fd >= 0) close(fd);
}

typedef struct {
    uint64_t id;
    CVPixelBufferRef pb;
    uint32_t w, h;
} StillSlot;

static pthread_mutex_t still_lock = PTHREAD_MUTEX_INITIALIZER;
static StillSlot still_pool[STILL_POOL_SLOTS];
static uint64_t still_seq = 0;
static _Thread_local uint64_t still_bound[STILL_BIND_SLOTS];

uint64_t iso_still_stage(const uint8_t *pixels, size_t count, uint32_t w, uint32_t h, bool cacheable) {
    (void)cacheable;
    if (!pixels || !w || !h || w > 8192 || h > 8192 || (uint64_t)w * h > 67108864 ||
        count != (size_t)w * h * 4u) return 0;
    @autoreleasepool {
        NSDictionary *attrs = @{(id)kCVPixelBufferIOSurfacePropertiesKey: @{},
                                (id)kCVPixelBufferMetalCompatibilityKey: @YES};
        CVPixelBufferRef pb = NULL;
        if (CVPixelBufferCreate(NULL, w, h, kCVPixelFormatType_32BGRA,
                                (__bridge CFDictionaryRef)attrs, &pb) || !pb) return 0;
        if (CVPixelBufferLockBaseAddress(pb, 0)) { CVPixelBufferRelease(pb); return 0; }
        uint8_t *base = CVPixelBufferGetBaseAddress(pb);
        size_t stride = CVPixelBufferGetBytesPerRow(pb);
        size_t row = (size_t)w * 4u;
        bool ok = base && stride >= row;
        if (ok) {
            for (uint32_t y = 0; y < h; ++y) {
                memcpy(base + (size_t)y * stride, pixels + (size_t)y * row, row);
            }
        }
        if (CVPixelBufferUnlockBaseAddress(pb, 0) || !ok) { CVPixelBufferRelease(pb); return 0; }
        uint64_t id = 0;
        pthread_mutex_lock(&still_lock);
        for (unsigned i = 0; i < STILL_POOL_SLOTS; ++i) {
            if (!still_pool[i].id) {
                still_seq += 1u;
                id = (still_seq << 16) | (uint64_t)(i + 1u);
                still_pool[i] = (StillSlot){ id, pb, w, h };
                break;
            }
        }
        pthread_mutex_unlock(&still_lock);
        if (!id) CVPixelBufferRelease(pb);
        return id;
    }
}

bool iso_still_bind(uint32_t slot, uint64_t still_id, uint64_t token, uint32_t *w, uint32_t *h) {
    if (slot == UINT32_MAX) {
        for (unsigned i = 0; i < STILL_BIND_SLOTS; ++i) {
            if (still_bound[i]) {
                (void)blood_iosurf_unbind(still_bound[i]);
                still_bound[i] = 0;
            }
        }
        (void)blood_iosurf_free_bank(19170);
        (void)blood_iosurf_free_bank(19200);
        (void)blood_iosurf_free_bank(19201);
        return true;
    }
    if (slot >= STILL_BIND_SLOTS) return false;
    if (still_bound[slot]) {
        (void)blood_iosurf_unbind(still_bound[slot]);
        still_bound[slot] = 0;
    }
    if (!still_id) return true;
    if (!token || !w || !h) return false;
    unsigned idx = (unsigned)((still_id & 0xffffu) - 1u);
    if (idx >= STILL_POOL_SLOTS) return false;
    CVPixelBufferRef pb = NULL;
    uint32_t sw = 0, sh = 0;
    pthread_mutex_lock(&still_lock);
    if (still_pool[idx].id == still_id && still_pool[idx].pb) {
        pb = CVPixelBufferRetain(still_pool[idx].pb);
        sw = still_pool[idx].w;
        sh = still_pool[idx].h;
    }
    pthread_mutex_unlock(&still_lock);
    if (!pb) return false;
    int32_t rc = blood_iosurf_bind_external(token, pb);
    CVPixelBufferRelease(pb);
    if (rc != 0) return false;
    still_bound[slot] = token;
    *w = sw;
    *h = sh;
    return true;
}

void iso_still_drop(uint64_t still_id) {
    if (!still_id) return;
    unsigned idx = (unsigned)((still_id & 0xffffu) - 1u);
    if (idx >= STILL_POOL_SLOTS) return;
    CVPixelBufferRef pb = NULL;
    pthread_mutex_lock(&still_lock);
    if (still_pool[idx].id == still_id) {
        pb = still_pool[idx].pb;
        still_pool[idx] = (StillSlot){0};
    }
    pthread_mutex_unlock(&still_lock);
    if (pb) CVPixelBufferRelease(pb);
}

// --- Out-of-process `--svg-render` child runner (macOS) ---

void iso_svg_child_limit(void) {
    struct rlimit rl = { 10, 10 };
    (void)setrlimit(RLIMIT_CPU, &rl);
}
// Wall-clock cap (5 s), physical RSS cap (768 MiB via proc_pidinfo), instant SIGKILL on Stop.

enum {
    SVG_PROC_SLOTS = 8,
    // 16 MiB SVG/SVGZ + up to 4 MiB parent-supplied bundled fonts + ISV2 framing.
    SVG_MAX_INPUT = 20u * 1024u * 1024u + 4096u,
    SVG_WALL_MS = 5000ULL,
    SVG_MAX_RSS = 768ULL * 1024ULL * 1024ULL,
};

typedef struct {
    bool in_use;
    pid_t pid;
    int in_fd;
    int out_fd;
    uint8_t *in_buf;
    size_t in_len;
    size_t in_off;
    uint64_t deadline_ns;
} SvgProcSlot;

static pthread_mutex_t svg_proc_lock = PTHREAD_MUTEX_INITIALIZER;
static SvgProcSlot svg_procs[SVG_PROC_SLOTS];

static uint64_t svg_mono_ns(void) {
    struct timespec ts;
    clock_gettime(CLOCK_MONOTONIC, &ts);
    return (uint64_t)ts.tv_sec * 1000000000ULL + (uint64_t)ts.tv_nsec;
}

static void svg_slot_kill_reap(SvgProcSlot *s) {
    if (s->in_fd >= 0) { close(s->in_fd); s->in_fd = -1; }
    if (s->out_fd >= 0) { close(s->out_fd); s->out_fd = -1; }
    if (s->in_buf) { free(s->in_buf); s->in_buf = NULL; }
    s->in_len = 0;
    s->in_off = 0;
    if (s->pid > 0) {
        (void)kill(s->pid, SIGKILL);
        int st = 0;
        while (waitpid(s->pid, &st, 0) < 0 && errno == EINTR) {}
        s->pid = 0;
    }
}

int64_t iso_svg_spawn(const uint8_t *exe, size_t exe_len, uint32_t req_w, uint32_t req_h,
                      const uint8_t *data, size_t data_len) {
    if (!exe || exe_len == 0 || exe_len >= PATH_MAX || !data || data_len == 0 || data_len > SVG_MAX_INPUT) {
        return -1;
    }
    char exe_c[PATH_MAX];
    memcpy(exe_c, exe, exe_len);
    exe_c[exe_len] = '\0';
    if (memchr(exe_c, '\0', exe_len) != NULL) return -1;

    uint8_t *buf = (uint8_t *)malloc(16 + data_len);
    if (!buf) return -1;
    buf[0] = 'I'; buf[1] = 'S'; buf[2] = 'V'; buf[3] = 'G';
    buf[4] = (uint8_t)(req_w & 0xffu);
    buf[5] = (uint8_t)((req_w >> 8) & 0xffu);
    buf[6] = (uint8_t)((req_w >> 16) & 0xffu);
    buf[7] = (uint8_t)((req_w >> 24) & 0xffu);
    buf[8] = (uint8_t)(req_h & 0xffu);
    buf[9] = (uint8_t)((req_h >> 8) & 0xffu);
    buf[10] = (uint8_t)((req_h >> 16) & 0xffu);
    buf[11] = (uint8_t)((req_h >> 24) & 0xffu);
    uint32_t dlen = (uint32_t)data_len;
    buf[12] = (uint8_t)(dlen & 0xffu);
    buf[13] = (uint8_t)((dlen >> 8) & 0xffu);
    buf[14] = (uint8_t)((dlen >> 16) & 0xffu);
    buf[15] = (uint8_t)((dlen >> 24) & 0xffu);
    memcpy(buf + 16, data, data_len);

    int in_p[2] = { -1, -1 };
    int out_p[2] = { -1, -1 };
    int devnull = -1;
    if (pipe(in_p) != 0 || pipe(out_p) != 0) {
        free(buf);
        if (in_p[0] >= 0) close(in_p[0]);
        if (in_p[1] >= 0) close(in_p[1]);
        if (out_p[0] >= 0) close(out_p[0]);
        if (out_p[1] >= 0) close(out_p[1]);
        return -1;
    }
    (void)fcntl(in_p[0], F_SETFD, FD_CLOEXEC);
    (void)fcntl(in_p[1], F_SETFD, FD_CLOEXEC);
    (void)fcntl(out_p[0], F_SETFD, FD_CLOEXEC);
    (void)fcntl(out_p[1], F_SETFD, FD_CLOEXEC);
    (void)fcntl(in_p[1], F_SETNOSIGPIPE, 1);
    devnull = open("/dev/null", O_WRONLY | O_CLOEXEC);
    if (devnull < 0) {
        free(buf);
        close(in_p[0]); close(in_p[1]); close(out_p[0]); close(out_p[1]);
        return -1;
    }

    posix_spawn_file_actions_t fa;
    posix_spawnattr_t attr;
    posix_spawn_file_actions_init(&fa);
    posix_spawnattr_init(&attr);
    (void)posix_spawnattr_setflags(&attr, POSIX_SPAWN_CLOEXEC_DEFAULT);
    posix_spawn_file_actions_adddup2(&fa, in_p[0], STDIN_FILENO);
    posix_spawn_file_actions_adddup2(&fa, out_p[1], STDOUT_FILENO);
    posix_spawn_file_actions_adddup2(&fa, devnull, STDERR_FILENO);

    char *argv[] = { exe_c, (char *)"--svg-render", NULL };
    char *envp[] = { NULL };
    pid_t pid = 0;
    int rc = posix_spawn(&pid, exe_c, &fa, &attr, argv, envp);
    posix_spawn_file_actions_destroy(&fa);
    posix_spawnattr_destroy(&attr);
    close(in_p[0]);
    close(out_p[1]);
    close(devnull);
    if (rc != 0 || pid <= 0) {
        free(buf);
        close(in_p[1]);
        close(out_p[0]);
        return -1;
    }
    (void)fcntl(in_p[1], F_SETFL, O_NONBLOCK);
    (void)fcntl(out_p[0], F_SETFL, O_NONBLOCK);

    int64_t slot_id = -1;
    pthread_mutex_lock(&svg_proc_lock);
    for (int i = 0; i < SVG_PROC_SLOTS; ++i) {
        if (!svg_procs[i].in_use) {
            svg_procs[i].in_use = true;
            svg_procs[i].pid = pid;
            svg_procs[i].in_fd = in_p[1];
            svg_procs[i].out_fd = out_p[0];
            svg_procs[i].in_buf = buf;
            svg_procs[i].in_len = 16 + data_len;
            svg_procs[i].in_off = 0;
            svg_procs[i].deadline_ns = svg_mono_ns() + SVG_WALL_MS * 1000000ULL;
            slot_id = i;
            break;
        }
    }
    pthread_mutex_unlock(&svg_proc_lock);
    if (slot_id < 0) {
        free(buf);
        close(in_p[1]);
        close(out_p[0]);
        (void)kill(pid, SIGKILL);
        int st = 0;
        while (waitpid(pid, &st, 0) < 0 && errno == EINTR) {}
    }
    return slot_id;
}

int64_t iso_svg_poll(int64_t handle, uint8_t *dst, size_t cap) {
    if (handle < 0 || handle >= SVG_PROC_SLOTS || !dst || cap == 0) return -2;
    SvgProcSlot *s = &svg_procs[handle];
    if (!s->in_use || s->pid <= 0) return -2;

    if (svg_mono_ns() >= s->deadline_ns) {
        svg_slot_kill_reap(s);
        return -2;
    }
    struct proc_taskinfo ti;
    if (proc_pidinfo(s->pid, PROC_PIDTASKINFO, 0, &ti, (int)sizeof ti) == (int)sizeof ti) {
        if (ti.pti_resident_size > SVG_MAX_RSS) {
            svg_slot_kill_reap(s);
            return -3;
        }
    }

    struct pollfd fds[2];
    nfds_t nfds = 0;
    int out_idx = -1, in_idx = -1;
    if (s->out_fd >= 0) {
        out_idx = (int)nfds;
        fds[nfds].fd = s->out_fd;
        fds[nfds].events = POLLIN;
        fds[nfds].revents = 0;
        nfds++;
    }
    if (s->in_fd >= 0 && s->in_off < s->in_len) {
        in_idx = (int)nfds;
        fds[nfds].fd = s->in_fd;
        fds[nfds].events = POLLOUT;
        fds[nfds].revents = 0;
        nfds++;
    }
    if (nfds == 0) return -2;

    int prc = poll(fds, nfds, 10);
    if (prc < 0) {
        if (errno == EINTR) return 0;
        svg_slot_kill_reap(s);
        return -2;
    }
    if (in_idx >= 0 && (fds[in_idx].revents & (POLLOUT | POLLERR | POLLHUP))) {
        if (fds[in_idx].revents & (POLLERR | POLLHUP)) {
            close(s->in_fd); s->in_fd = -1;
            free(s->in_buf); s->in_buf = NULL; s->in_len = 0; s->in_off = 0;
        } else {
            size_t rem = s->in_len - s->in_off;
            size_t want = rem > 65536u ? 65536u : rem;
            ssize_t nw = write(s->in_fd, s->in_buf + s->in_off, want);
            if (nw > 0) {
                s->in_off += (size_t)nw;
                if (s->in_off >= s->in_len) {
                    close(s->in_fd); s->in_fd = -1;
                    free(s->in_buf); s->in_buf = NULL; s->in_len = 0; s->in_off = 0;
                }
            } else if (nw < 0 && errno != EAGAIN && errno != EWOULDBLOCK && errno != EINTR) {
                close(s->in_fd); s->in_fd = -1;
                free(s->in_buf); s->in_buf = NULL; s->in_len = 0; s->in_off = 0;
            }
        }
    }
    if (out_idx >= 0 && (fds[out_idx].revents & (POLLIN | POLLHUP | POLLERR))) {
        ssize_t nr = read(s->out_fd, dst, cap);
        if (nr > 0) return (int64_t)nr;
        if (nr == 0) {
            if (s->in_fd >= 0) { close(s->in_fd); s->in_fd = -1; }
            if (s->in_buf) { free(s->in_buf); s->in_buf = NULL; s->in_len = 0; s->in_off = 0; }
            close(s->out_fd); s->out_fd = -1;
            int st = 0;
            pid_t w = 0;
            for (int tries = 0; tries < 50; ++tries) {
                w = waitpid(s->pid, &st, WNOHANG);
                if (w != 0) break;
                usleep(1000);
            }
            if (w <= 0) {
                (void)kill(s->pid, SIGKILL);
                while (waitpid(s->pid, &st, 0) < 0 && errno == EINTR) {}
                s->pid = 0;
                return -2;
            }
            s->pid = 0;
            return (WIFEXITED(st) && WEXITSTATUS(st) == 0) ? -1 : -2;
        }
        if (errno != EAGAIN && errno != EWOULDBLOCK && errno != EINTR) {
            svg_slot_kill_reap(s);
            return -2;
        }
    }
    return 0;
}

void iso_svg_close(int64_t handle) {
    if (handle < 0 || handle >= SVG_PROC_SLOTS) return;
    pthread_mutex_lock(&svg_proc_lock);
    if (svg_procs[handle].in_use) {
        svg_slot_kill_reap(&svg_procs[handle]);
        svg_procs[handle].in_use = false;
    }
    pthread_mutex_unlock(&svg_proc_lock);
}

// --- Out-of-process `--machine-calibration-worker` child runner (macOS) ---
// Single-purpose killable helper: minimal env (no secrets), stdin kept open as
// a parent-death pipe, 28 s self-exit watchdog, 29 s parent kill+reap deadline.

enum {
    CAL_PROC_SLOTS = 2,
    CAL_MAX_INPUT = 16384u,
    CAL_WALL_MS = 29000ULL,
    CAL_CHILD_MS = 28000ULL,
};

typedef struct {
    bool in_use;
    uint32_t gen;
    pid_t pid;
    int in_fd;
    int out_fd;
    uint8_t *in_buf;
    size_t in_len;
    size_t in_off;
    uint64_t deadline_ns;
} CalProcSlot;

static pthread_mutex_t cal_proc_lock = PTHREAD_MUTEX_INITIALIZER;
static CalProcSlot cal_procs[CAL_PROC_SLOTS];
static uint32_t cal_next_gen = 1;
static pthread_once_t cal_guard_once = PTHREAD_ONCE_INIT;
static pid_t cal_orig_ppid = 0;

static void *cal_watchdog_thread(void *arg) {
    (void)arg;
    uint64_t deadline = svg_mono_ns() + CAL_CHILD_MS * 1000000ULL;
    for (;;) {
        if (svg_mono_ns() >= deadline) _exit(2);
        if (cal_orig_ppid > 1 && getppid() != cal_orig_ppid) _exit(2);
        struct pollfd pfd;
        pfd.fd = STDIN_FILENO;
        pfd.events = 0;
        pfd.revents = 0;
        int r = poll(&pfd, 1, 200);
        if (r > 0 && (pfd.revents & (POLLHUP | POLLERR | POLLNVAL))) _exit(2);
    }
    return NULL;
}

static void cal_guard_start(void) {
    (void)setpriority(PRIO_PROCESS, 0, 10);
    cal_orig_ppid = getppid();
    if (cal_orig_ppid <= 1) _exit(2);
    pthread_t th;
    if (pthread_create(&th, NULL, cal_watchdog_thread, NULL) == 0) {
        (void)pthread_detach(th);
    } else {
        (void)alarm(28);
    }
}

void iso_cal_child_guard(void) {
    (void)pthread_once(&cal_guard_once, cal_guard_start);
}

bool iso_pid_dead(uint32_t pid) {
    if (pid == 0 || pid > 0x7fffffffu) return false;
    return kill((pid_t)pid, 0) != 0 && errno == ESRCH;
}

static void cal_slot_kill_reap(CalProcSlot *s) {
    if (s->in_fd >= 0) { close(s->in_fd); s->in_fd = -1; }
    if (s->out_fd >= 0) { close(s->out_fd); s->out_fd = -1; }
    if (s->in_buf) { free(s->in_buf); s->in_buf = NULL; }
    s->in_len = 0;
    s->in_off = 0;
    if (s->pid > 0) {
        (void)kill(s->pid, SIGKILL);
        int st = 0;
        while (waitpid(s->pid, &st, 0) < 0 && errno == EINTR) {}
        s->pid = 0;
    }
}

static CalProcSlot *cal_lookup_locked(int64_t handle) {
    if (handle <= 0) return NULL;
    int idx = (int)(handle & 0xff);
    uint32_t gen = (uint32_t)((uint64_t)handle >> 8);
    if (idx < 0 || idx >= CAL_PROC_SLOTS || gen == 0) return NULL;
    CalProcSlot *s = &cal_procs[idx];
    return (s->in_use && s->gen == gen) ? s : NULL;
}

int64_t iso_cal_spawn(const uint8_t *exe, size_t exe_len, const uint8_t *data, size_t data_len) {
    if (!exe || exe_len == 0 || exe_len >= PATH_MAX || !data || data_len == 0 || data_len > CAL_MAX_INPUT) {
        return -1;
    }
    char exe_c[PATH_MAX];
    memcpy(exe_c, exe, exe_len);
    exe_c[exe_len] = '\0';
    if (memchr(exe_c, '\0', exe_len) != NULL) return -1;

    uint8_t *buf = (uint8_t *)malloc(8u + data_len);
    if (!buf) return -1;
    buf[0] = 'I'; buf[1] = 'C'; buf[2] = 'A'; buf[3] = 'L';
    uint32_t dlen = (uint32_t)data_len;
    buf[4] = (uint8_t)(dlen & 0xffu);
    buf[5] = (uint8_t)((dlen >> 8) & 0xffu);
    buf[6] = (uint8_t)((dlen >> 16) & 0xffu);
    buf[7] = (uint8_t)((dlen >> 24) & 0xffu);
    memcpy(buf + 8, data, data_len);

    int in_p[2] = { -1, -1 };
    int out_p[2] = { -1, -1 };
    if (pipe(in_p) != 0 || pipe(out_p) != 0) {
        free(buf);
        if (in_p[0] >= 0) close(in_p[0]);
        if (in_p[1] >= 0) close(in_p[1]);
        if (out_p[0] >= 0) close(out_p[0]);
        if (out_p[1] >= 0) close(out_p[1]);
        return -1;
    }
    (void)fcntl(in_p[0], F_SETFD, FD_CLOEXEC);
    (void)fcntl(in_p[1], F_SETFD, FD_CLOEXEC);
    (void)fcntl(out_p[0], F_SETFD, FD_CLOEXEC);
    (void)fcntl(out_p[1], F_SETFD, FD_CLOEXEC);
    (void)fcntl(in_p[1], F_SETNOSIGPIPE, 1);
    int devnull = open("/dev/null", O_WRONLY | O_CLOEXEC);
    if (devnull < 0) {
        free(buf);
        close(in_p[0]); close(in_p[1]); close(out_p[0]); close(out_p[1]);
        return -1;
    }

    static const char *const allow[] = {
        "BLOOD_REQUIRE_HW_VT", "BLOOD_COMPOSITOR_METALLIB", "TMPDIR",
    };
    char env_store[3][PATH_MAX + 64];
    char *envp[4] = { NULL, NULL, NULL, NULL };
    size_t nenv = 0;
    for (size_t i = 0; i < 3; ++i) {
        const char *v = getenv(allow[i]);
        if (!v || !v[0]) continue;
        size_t kl = strlen(allow[i]), vl = strlen(v);
        if (kl + 1 + vl + 1 <= sizeof env_store[nenv]) {
            memcpy(env_store[nenv], allow[i], kl);
            env_store[nenv][kl] = '=';
            memcpy(env_store[nenv] + kl + 1, v, vl + 1);
            envp[nenv] = env_store[nenv];
            nenv++;
        }
    }

    posix_spawn_file_actions_t fa;
    posix_spawnattr_t attr;
    posix_spawn_file_actions_init(&fa);
    posix_spawnattr_init(&attr);
    (void)posix_spawnattr_setflags(&attr, POSIX_SPAWN_CLOEXEC_DEFAULT);
    posix_spawn_file_actions_adddup2(&fa, in_p[0], STDIN_FILENO);
    posix_spawn_file_actions_adddup2(&fa, out_p[1], STDOUT_FILENO);
    posix_spawn_file_actions_adddup2(&fa, devnull, STDERR_FILENO);

    char *argv[] = { exe_c, (char *)"--machine-calibration-worker", NULL };
    pid_t pid = 0;
    int rc = posix_spawn(&pid, exe_c, &fa, &attr, argv, envp);
    posix_spawn_file_actions_destroy(&fa);
    posix_spawnattr_destroy(&attr);
    close(in_p[0]);
    close(out_p[1]);
    close(devnull);
    if (rc != 0 || pid <= 0) {
        free(buf);
        close(in_p[1]);
        close(out_p[0]);
        return -1;
    }
    (void)fcntl(in_p[1], F_SETFL, O_NONBLOCK);
    (void)fcntl(out_p[0], F_SETFL, O_NONBLOCK);

    size_t total = 8u + data_len;
    size_t off = 0;
    ssize_t nw = write(in_p[1], buf, total);
    if (nw > 0) off = (size_t)nw;
    if (off >= total) { free(buf); buf = NULL; total = 0; off = 0; }

    int64_t handle = -1;
    pthread_mutex_lock(&cal_proc_lock);
    for (int i = 0; i < CAL_PROC_SLOTS; ++i) {
        if (!cal_procs[i].in_use) {
            uint32_t gen = cal_next_gen++;
            if (cal_next_gen == 0 || cal_next_gen > 0x007fffffu) cal_next_gen = 1;
            cal_procs[i].in_use = true;
            cal_procs[i].gen = gen;
            cal_procs[i].pid = pid;
            cal_procs[i].in_fd = in_p[1];
            cal_procs[i].out_fd = out_p[0];
            cal_procs[i].in_buf = buf;
            cal_procs[i].in_len = total;
            cal_procs[i].in_off = off;
            cal_procs[i].deadline_ns = svg_mono_ns() + CAL_WALL_MS * 1000000ULL;
            handle = ((int64_t)gen << 8) | (int64_t)i;
            break;
        }
    }
    pthread_mutex_unlock(&cal_proc_lock);
    if (handle < 0) {
        free(buf);
        close(in_p[1]);
        close(out_p[0]);
        (void)kill(pid, SIGKILL);
        int st = 0;
        while (waitpid(pid, &st, 0) < 0 && errno == EINTR) {}
    }
    return handle;
}

int64_t iso_cal_poll(int64_t handle, uint8_t *dst, size_t cap) {
    if (!dst || cap == 0) return -2;
    pthread_mutex_lock(&cal_proc_lock);
    CalProcSlot *s = cal_lookup_locked(handle);
    if (!s || s->pid <= 0) { pthread_mutex_unlock(&cal_proc_lock); return -2; }
    if (svg_mono_ns() >= s->deadline_ns) {
        cal_slot_kill_reap(s);
        pthread_mutex_unlock(&cal_proc_lock);
        return -3;
    }
    if (s->in_fd >= 0 && s->in_buf && s->in_off < s->in_len) {
        struct pollfd wf = { s->in_fd, POLLOUT, 0 };
        if (poll(&wf, 1, 0) > 0) {
            if (wf.revents & (POLLERR | POLLHUP)) {
                free(s->in_buf); s->in_buf = NULL; s->in_len = 0; s->in_off = 0;
            } else if (wf.revents & POLLOUT) {
                ssize_t nw = write(s->in_fd, s->in_buf + s->in_off, s->in_len - s->in_off);
                if (nw > 0) {
                    s->in_off += (size_t)nw;
                    if (s->in_off >= s->in_len) {
                        // Keep in_fd open as the parent-liveness pipe.
                        free(s->in_buf); s->in_buf = NULL; s->in_len = 0; s->in_off = 0;
                    }
                } else if (nw < 0 && errno != EAGAIN && errno != EWOULDBLOCK && errno != EINTR) {
                    cal_slot_kill_reap(s);
                    pthread_mutex_unlock(&cal_proc_lock);
                    return -2;
                }
            }
        }
    }
    if (s->out_fd >= 0) {
        struct pollfd rf = { s->out_fd, POLLIN, 0 };
        int prc = poll(&rf, 1, 0);
        if (prc < 0 && errno != EINTR) {
            cal_slot_kill_reap(s);
            pthread_mutex_unlock(&cal_proc_lock);
            return -2;
        }
        if (prc > 0 && (rf.revents & (POLLIN | POLLHUP | POLLERR))) {
            ssize_t nr = read(s->out_fd, dst, cap);
            if (nr > 0) {
                pthread_mutex_unlock(&cal_proc_lock);
                return (int64_t)nr;
            }
            if (nr == 0) {
                close(s->out_fd);
                s->out_fd = -1;
            } else if (errno != EAGAIN && errno != EWOULDBLOCK && errno != EINTR) {
                cal_slot_kill_reap(s);
                pthread_mutex_unlock(&cal_proc_lock);
                return -2;
            }
        }
    }
    if (s->out_fd < 0) {
        int st = 0;
        pid_t w = waitpid(s->pid, &st, WNOHANG);
        if (w == 0) { pthread_mutex_unlock(&cal_proc_lock); return 0; }
        if (w < 0 && errno == EINTR) { pthread_mutex_unlock(&cal_proc_lock); return 0; }
        if (w < 0) {
            cal_slot_kill_reap(s);
            pthread_mutex_unlock(&cal_proc_lock);
            return -2;
        }
        s->pid = 0;
        if (s->in_fd >= 0) { close(s->in_fd); s->in_fd = -1; }
        if (s->in_buf) { free(s->in_buf); s->in_buf = NULL; s->in_len = 0; s->in_off = 0; }
        int64_t res = (WIFEXITED(st) && WEXITSTATUS(st) == 0) ? -1 : -2;
        pthread_mutex_unlock(&cal_proc_lock);
        return res;
    }
    pthread_mutex_unlock(&cal_proc_lock);
    return 0;
}

void iso_cal_close(int64_t handle) {
    pthread_mutex_lock(&cal_proc_lock);
    CalProcSlot *s = cal_lookup_locked(handle);
    if (s) {
        cal_slot_kill_reap(s);
        s->in_use = false;
    }
    pthread_mutex_unlock(&cal_proc_lock);
}
