// Local, self-contained file input. The media thread owns every reader.
// Decode in presentation order, retaining at most one lookahead sample.
// AVAssetReader has no playback device and never asks for capture access.
#import <AVFoundation/AVFoundation.h>
#import <CoreVideo/CoreVideo.h>
#import <ImageIO/ImageIO.h>
#include "../../isocastd-core/native/still.h"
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

enum {
    CLIP_CACHE_SAMPLES = 65536,
    CLIP_VIDEO_MIN_STEP = 200,
    CLIP_VIDEO_EXCESS_STEPS = 16,
    CLIP_VIDEO_EXCESS_BYTES = 32 * 1024 * 1024,
    CLIP_VIDEO_EXCESS_US = 8000,
    CLIP_AUDIO_WIN_US = 30000,
    CLIP_AUDIO_WIN_MAX_US = 12000,
    CLIP_AUDIO_WIN_MAX_STEPS = 64,
    CLIP_AUDIO_WIN_MAX_BYTES = 4 * 1024 * 1024,
};

static uint64_t clipNowUs(void) {
    return clock_gettime_nsec_np(CLOCK_UPTIME_RAW) / 1000u;
}

extern int32_t blood_iosurf_bind_external(uint64_t, CVPixelBufferRef);
extern int32_t blood_iosurf_unbind(uint64_t);
extern int32_t blood_iosurf_free_bank(uint16_t);

@interface IsoTrack : NSObject {
@public
    AVAssetReader *reader;
    AVAssetReaderTrackOutput *output;
    CMSampleBufferRef next;
    AVAssetTrack *track;
    NSDictionary *settings;
    int64_t last;
}
- (BOOL)restart;
- (BOOL)step;
@end

@implementation IsoTrack
- (BOOL)restart {
    if (next) { CFRelease(next); next = NULL; }
    [reader cancelReading];
    reader = [[AVAssetReader alloc] initWithAsset:track.asset error:NULL];
    output = [AVAssetReaderTrackOutput assetReaderTrackOutputWithTrack:track outputSettings:settings];
    output.alwaysCopiesSampleData = NO;
    if (![reader canAddOutput:output]) return NO;
    [reader addOutput:output];
    last = -1;
    return [reader startReading] && [self step];
}
- (BOOL)step {
    if (next) CFRelease(next);
    next = [output copyNextSampleBuffer];
    return next != NULL;
}
- (void)dealloc {
    if (next) CFRelease(next);
    [reader cancelReading];
}
@end

// Keep AVFoundation on the exact file we checked. It can seek or restart
// much later, when a directory entry may have been replaced.
@interface IsoClipFile : NSObject <AVAssetResourceLoaderDelegate> {
@public
    int fd;
    off_t size;
    NSURL *url;
    NSString *type;
}
@end

@implementation IsoClipFile
- (void)dealloc { close(fd); }
- (BOOL)resourceLoader:(AVAssetResourceLoader *)loader
        shouldWaitForLoadingOfRequestedResource:(AVAssetResourceLoadingRequest *)request {
    (void)loader;
    if (![request.request.URL isEqual:url]) return NO;
    AVAssetResourceLoadingContentInformationRequest *info = request.contentInformationRequest;
    info.contentType = type;
    info.contentLength = size;
    info.byteRangeAccessSupported = YES;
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
            @autoreleasepool {
                uint8_t bytes[65536];
                size_t n = (size_t)MIN(end-pos, (off_t)sizeof(bytes));
                ssize_t got = pread(fd, bytes, n, pos);
                if (got < 0 && errno == EINTR) continue;
                if (got <= 0) {
                    [request finishLoadingWithError:[NSError errorWithDomain:NSPOSIXErrorDomain
                        code:got < 0 ? errno : EIO userInfo:nil]];
                    return YES;
                }
                [data respondWithData:[NSData dataWithBytes:bytes length:(NSUInteger)got]];
                pos += got;
            }
        }
    }
    if (!request.cancelled) [request finishLoading];
    return YES;
}
@end

static IsoClipFile *openClipFile(NSString *name) {
    NSString *ext = name.pathExtension.lowercaseString;
    NSString *type = @{@"mov": AVFileTypeQuickTimeMovie, @"mp4": AVFileTypeMPEG4,
                       @"m4v": AVFileTypeAppleM4V, @"wav": AVFileTypeWAVE,
                       @"png": @"public.png", @"jpg": @"public.jpeg", @"jpeg": @"public.jpeg"}[ext];
    if (!name.isAbsolutePath || !type) return nil;
    // Only the installer may resolve links. Open the checked spelling
    // atomically; never open a path obtained by following it a second time.
    const char *path = name.fileSystemRepresentation;
    if (!path) return nil;
    int fd = open(path, O_RDONLY | O_CLOEXEC | O_NONBLOCK | O_NOFOLLOW_ANY);
    if (fd < 0) return nil;
    struct stat st;
    char actual[MAXPATHLEN], canonical[PATH_MAX];
    if (fstat(fd, &st) || !S_ISREG(st.st_mode) || fcntl(fd, F_GETPATH, actual) ||
        !realpath(path, canonical) || strcmp(canonical, actual)) {
        close(fd);
        return nil;
    }
    IsoClipFile *file = [IsoClipFile new];
    file->fd = fd;
    file->size = st.st_size;
    file->type = type;
    file->url = [NSURL URLWithString:[NSString stringWithFormat:@"isocast-clip://local/%@.%@",
        NSUUID.UUID.UUIDString, ext]];
    return file;
}

@interface IsoClip : NSObject {
@public
    AVURLAsset *asset;
    IsoClipFile *file;
    IsoTrack *video, *audio;
    CVPixelBufferRef image;
    uint64_t token;
    double speed;
    int64_t length;
    BOOL loop;
    float *cache;
    int64_t cachedFrom, cachedEnd;
    int64_t audioEpoch, audioMax;
    uint64_t audioWinStart, audioWinUs;
    unsigned audioWinSteps;
    size_t audioWinBytes;
}
@end
@implementation IsoClip
- (void)dealloc {
    if (token) blood_iosurf_unbind(token);
    if (image) CVPixelBufferRelease(image);
    free(cache);
}
@end

enum { MAX_CLIPS = 16 };
static _Thread_local void *clips[MAX_CLIPS];
static IsoClip *clip(uint32_t i) {
    return i < MAX_CLIPS ? (__bridge IsoClip *)clips[i] : nil;
}

void iso_clips_close(void) {
    @autoreleasepool {
        for (unsigned i = 0; i < MAX_CLIPS; ++i) {
            if (clips[i]) { (void)CFBridgingRelease(clips[i]); clips[i] = NULL; }
        }
    }
}

static bool drawStill(IsoClip *c, CGImageRef image, uint32_t w, uint32_t h) {
    NSDictionary *attrs = @{(id)kCVPixelBufferIOSurfacePropertiesKey: @{},
                            (id)kCVPixelBufferMetalCompatibilityKey: @YES};
    if (CVPixelBufferCreate(NULL, w, h, kCVPixelFormatType_32BGRA,
                            (__bridge CFDictionaryRef)attrs, &c->image)) return false;
    if (CVPixelBufferLockBaseAddress(c->image, 0)) return false;
    uint8_t *base = CVPixelBufferGetBaseAddress(c->image);
    size_t stride = CVPixelBufferGetBytesPerRow(c->image);
    CGColorSpaceRef space = CGColorSpaceCreateWithName(kCGColorSpaceSRGB);
    CGContextRef ctx = base && space ? CGBitmapContextCreate(base, w, h, 8, stride, space,
        kCGBitmapByteOrder32Little | kCGImageAlphaPremultipliedFirst) : NULL;
    if (space) CGColorSpaceRelease(space);
    bool ok = ctx != NULL;
    if (ok) {
        CGContextClearRect(ctx, CGRectMake(0, 0, w, h));
        CGContextSetBlendMode(ctx, kCGBlendModeCopy);
        CGContextDrawImage(ctx, CGRectMake(0, 0, w, h), image);
        CGContextRelease(ctx);
        for (uint32_t y = 0; y < h; ++y) still_straight(base + y * stride, w);
    }
    return !CVPixelBufferUnlockBaseAddress(c->image, 0) && ok;
}

static bool openStill(IsoClip *c, bool png) {
    IsoClipFile *file = c->file;
    if (file->size <= 0 || file->size > STILL_MAX_BYTES) return false;
    NSMutableData *data = [NSMutableData dataWithLength:(NSUInteger)file->size];
    uint8_t *bytes = data.mutableBytes;
    if (!bytes) return false;
    for (size_t off = 0; off < data.length;) {
        ssize_t got = read(file->fd, bytes + off, data.length - off);
        if (got < 0 && errno == EINTR) continue;
        if (got <= 0) return false;
        off += (size_t)got;
    }
    c->file = nil;
    uint32_t w, h;
    if (!still_dimensions(bytes, data.length, png, &w, &h)) return false;
    NSDictionary *options = @{(id)kCGImageSourceShouldCache: @NO};
    CGImageSourceRef src = CGImageSourceCreateWithData((__bridge CFDataRef)data, (__bridge CFDictionaryRef)options);
    if (!src) return false;
    // Use stored pixel orientation on every platform, including EXIF JPEG.
    NSDictionary *props = CFBridgingRelease(CGImageSourceCopyPropertiesAtIndex(src, 0, NULL));
    CGImageRef image = NULL;
    if ([(__bridge NSString *)CGImageSourceGetType(src) isEqual:file->type] &&
        [props[(id)kCGImagePropertyPixelWidth] unsignedLongLongValue] == w &&
        [props[(id)kCGImagePropertyPixelHeight] unsignedLongLongValue] == h) {
        image = CGImageSourceCreateImageAtIndex(src, 0, (__bridge CFDictionaryRef)options);
    }
    bool ok = image && CGImageGetWidth(image) == w && CGImageGetHeight(image) == h &&
              drawStill(c, image, w, h) && CGImageSourceGetStatusAtIndex(src, 0) == kCGImageStatusComplete;
    if (image) CGImageRelease(image);
    CFRelease(src);
    return ok;
}

static bool bindImage(IsoClip *c, uint64_t token, uint32_t *w, uint32_t *h) {
    if (!c->image || blood_iosurf_bind_external(token, c->image)) return false;
    c->token = token;
    *w = (uint32_t)CVPixelBufferGetWidth(c->image);
    *h = (uint32_t)CVPixelBufferGetHeight(c->image);
    return true;
}

// Open once on the media worker. A dedicated queue serves descriptor reads.
#pragma clang diagnostic push
#pragma clang diagnostic ignored "-Wdeprecated-declarations"
bool iso_clip_open(uint32_t i, const char *path, size_t n, double speed, bool loop, bool audio) {
    if (i >= MAX_CLIPS) return false;
    if (n == 0) {
        @autoreleasepool { if (clips[i]) { (void)CFBridgingRelease(clips[i]); clips[i] = NULL; } }
        return false;
    }
    if (!path || memchr(path, 0, n) || !(speed > 0 && speed <= 8)) return false;
    @autoreleasepool {
        if (clips[i]) { (void)CFBridgingRelease(clips[i]); clips[i] = NULL; }
        NSString *name = [[NSString alloc] initWithBytes:path length:n encoding:NSUTF8StringEncoding];
        IsoClip *c = [IsoClip new];
        c->file = openClipFile(name);
        if (!c->file) return false;
        bool png = [c->file->type isEqual:@"public.png"];
        if (png || [c->file->type isEqual:@"public.jpeg"]) {
            if (audio || !openStill(c, png)) return false;
            clips[i] = (__bridge_retained void *)c;
            return true;
        }
        c->speed = speed;
        c->loop = loop;
        c->audioMax = -1;
        c->asset = [AVURLAsset URLAssetWithURL:c->file->url options:@{
            AVURLAssetReferenceRestrictionsKey: @(AVAssetReferenceRestrictionForbidAll),
            AVURLAssetPreferPreciseDurationAndTimingKey: @YES
        }];
        [c->asset.resourceLoader setDelegate:c->file queue:dispatch_queue_create("isocast.clip", DISPATCH_QUEUE_SERIAL)];
        CMTime length = c->asset.duration;
        if (!CMTIME_IS_NUMERIC(length)) return false;
        c->length = CMTimeConvertScale(length, 48000, kCMTimeRoundingMethod_Default).value;
        if (c->length <= 0) return false;
        c->video = [IsoTrack new];
        c->video->track = [c->asset tracksWithMediaType:AVMediaTypeVideo].firstObject;
        c->video->settings = @{
            (id)kCVPixelBufferPixelFormatTypeKey: @(kCVPixelFormatType_32BGRA),
            (id)kCVPixelBufferIOSurfacePropertiesKey: @{},
            (id)kCVPixelBufferMetalCompatibilityKey: @YES
        };
        if (c->video->track) {
            if (![c->video restart]) return false;
        } else if (!audio || ![name.pathExtension.lowercaseString isEqual:@"wav"]) return false;
        if (audio) {
            c->cache = calloc(CLIP_CACHE_SAMPLES, sizeof(float));
            if (!c->cache) return false;
            c->audio = [IsoTrack new];
            c->audio->track = [c->asset tracksWithMediaType:AVMediaTypeAudio].firstObject;
            c->audio->settings = @{AVFormatIDKey: @(kAudioFormatLinearPCM), AVSampleRateKey: @48000,
                AVNumberOfChannelsKey: @1, AVLinearPCMIsFloatKey: @YES, AVLinearPCMBitDepthKey: @32,
                AVLinearPCMIsBigEndianKey: @NO, AVLinearPCMIsNonInterleaved: @NO};
            if (!c->audio->track || ![c->audio restart]) return false;
        }
        clips[i] = (__bridge_retained void *)c;
        return true;
    }
}
#pragma clang diagnostic pop

static int64_t samplePos(CMSampleBufferRef sb) {
    return CMTimeConvertScale(CMSampleBufferGetPresentationTimeStamp(sb), 48000,
                              kCMTimeRoundingMethod_Default).value;
}

bool iso_clip_frame(uint32_t i, uint64_t token, uint64_t slot, uint32_t fps, uint32_t *w, uint32_t *h) {
    @autoreleasepool {
        IsoClip *c = clip(i);
        if (!c || !fps || !w || !h) return false;
        IsoTrack *v = c->video;
        if (!v) return bindImage(c, token, w, h);
        int64_t due = (int64_t)((slot+0.5)*48000.0*c->speed/fps);
        if (c->loop) due %= c->length;
        if (due < v->last && ![v restart]) return false;
        v->last = due;

        // Let ordinary advancing catch-up behave as in base; cap only non-advancing
        // or overly dense pictures and hold the current picture when hit.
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
                break;
            }
            CVPixelBufferRef pb = CMSampleBufferGetImageBuffer(v->next);
            if (!pb) return false;
            size_t frameBytes = CVPixelBufferGetBytesPerRow(pb) * CVPixelBufferGetHeight(pb);
            if (c->image) CVPixelBufferRelease(c->image);
            c->image = CVPixelBufferRetain(pb);
            uint64_t t0 = clipNowUs();
            if (![v step] && v->reader.status == AVAssetReaderStatusFailed) return false;
            uint64_t t1 = clipNowUs();
            if (advancing) {
                maxPts = nextPos;
                hasMaxPts = true;
            } else {
                excessSteps++;
                excessBytes += frameBytes;
                if (t1 > t0) excessUs += t1 - t0;
            }
        }
        return bindImage(c, token, w, h);
    }
}

static void clipZeroRange(IsoClip *c, int64_t from, int64_t to) {
    if (!c->cache || to <= from) return;
    int64_t start = from;
    if (to - start > CLIP_CACHE_SAMPLES) start = to - CLIP_CACHE_SAMPLES;
    for (int64_t p = start; p < to; ++p) {
        c->cache[(uint64_t)p % CLIP_CACHE_SAMPLES] = 0.0f;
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
        if (uBase - c->cachedEnd <= CLIP_CACHE_SAMPLES / 2) {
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
    if ((size_t)total <= first) {
        if (CMBlockBufferCopyDataBytes(data, (size_t)srcOffsetSamples * sizeof(float),
                                       (size_t)total * sizeof(float), c->cache + idx)) return false;
    } else {
        if (CMBlockBufferCopyDataBytes(data, (size_t)srcOffsetSamples * sizeof(float),
                                       first * sizeof(float), c->cache + idx)) return false;
        if (CMBlockBufferCopyDataBytes(data, ((size_t)srcOffsetSamples + first) * sizeof(float),
                                       ((size_t)total - first) * sizeof(float), c->cache)) return false;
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

bool iso_clip_pcm(uint32_t i, uint64_t start, float *dst, size_t n) {
    @autoreleasepool {
        IsoClip *c = clip(i);
        if (!c || !c->audio || !c->cache) return false;
        IsoTrack *a = c->audio;
        // Charge the discard budget only for packets wholly before the requested sample.
        uint64_t callStart = clipNowUs();
        if (c->audioWinStart == 0 || callStart < c->audioWinStart ||
            callStart - c->audioWinStart >= CLIP_AUDIO_WIN_US) {
            c->audioWinStart = callStart;
            c->audioWinUs = 0;
            c->audioWinSteps = 0;
            c->audioWinBytes = 0;
        }
        bool discardExhausted = (c->audioWinSteps >= CLIP_AUDIO_WIN_MAX_STEPS ||
                                 c->audioWinBytes >= CLIP_AUDIO_WIN_MAX_BYTES ||
                                 c->audioWinUs >= CLIP_AUDIO_WIN_MAX_US);
        // A 65,536-sample unwrapped ring lets simultaneous program, stream,
        // archive and monitor readers share PCM without restarting the reader.
        for (size_t j = 0; j < n; ++j) {
            int64_t rawPos = (int64_t)((start+j)*c->speed);
            if (!c->loop && rawPos >= c->length) {
                dst[j] = 0;
                continue;
            }
            if (rawPos >= c->cachedFrom && rawPos < c->cachedEnd) {
                dst[j] = c->cache[(uint64_t)rawPos % CLIP_CACHE_SAMPLES];
                continue;
            }
            if (c->audioMax >= 0 && rawPos < c->audioMax) {
                if (c->audioMax - rawPos <= CLIP_CACHE_SAMPLES) {
                    dst[j] = 0;
                    continue;
                }
                int64_t targetEpoch = c->loop ? (rawPos / c->length) : 0;
                c->cachedFrom = rawPos;
                c->cachedEnd = rawPos;
                c->audioEpoch = targetEpoch;
                c->audioMax = rawPos;
                if (![a restart]) return false;
            }
            if (rawPos > c->audioMax) c->audioMax = rawPos;

            int64_t targetEpoch = c->loop ? (rawPos / c->length) : 0;

            if (targetEpoch > c->audioEpoch) {
                if (c->cachedEnd > c->cachedFrom && targetEpoch == c->audioEpoch + 1) {
                    int64_t boundary = targetEpoch * c->length;
                    if (boundary > c->cachedEnd && boundary - c->cachedEnd <= CLIP_CACHE_SAMPLES / 2) {
                        clipZeroRange(c, c->cachedEnd, boundary);
                    }
                }
                c->audioEpoch = targetEpoch;
                if (![a restart]) return false;
            }

            while (a->next) {
                int64_t base = samplePos(a->next);
                int64_t num = CMSampleBufferGetNumSamples(a->next);
                int64_t uBase = c->audioEpoch * c->length + base;
                int64_t uEnd = uBase + num;
                if (c->loop) {
                    int64_t epochEnd = (c->audioEpoch + 1) * c->length;
                    if (uBase >= epochEnd) { break; }
                    if (uEnd > epochEnd) uEnd = epochEnd;
                }
                if (rawPos >= uEnd) {
                    if (uEnd > c->cachedEnd && rawPos - uEnd < CLIP_CACHE_SAMPLES) {
                        CMBlockBufferRef data = CMSampleBufferGetDataBuffer(a->next);
                        if (data) {
                            int64_t sliceFrom = (c->cachedEnd > uBase && c->cachedEnd < uEnd) ? c->cachedEnd : uBase;
                            if (uEnd - sliceFrom > CLIP_CACHE_SAMPLES / 2) sliceFrom = uEnd - CLIP_CACHE_SAMPLES / 2;
                            if (!clipAppendBlock(c, data, sliceFrom - uBase, sliceFrom, uEnd - sliceFrom)) return false;
                        }
                    }
                    if (discardExhausted ||
                        c->audioWinSteps >= CLIP_AUDIO_WIN_MAX_STEPS ||
                        c->audioWinBytes >= CLIP_AUDIO_WIN_MAX_BYTES ||
                        c->audioWinUs >= CLIP_AUDIO_WIN_MAX_US) {
                        discardExhausted = true;
                        break;
                    }
                    uint64_t t0 = clipNowUs();
                    [a step];
                    uint64_t t1 = clipNowUs();
                    if (!a->next && a->reader.status == AVAssetReaderStatusFailed) return false;
                    int64_t newEnd = a->next
                        ? (c->audioEpoch * c->length + samplePos(a->next) + CMSampleBufferGetNumSamples(a->next))
                        : (rawPos + 1);
                    if (c->loop && newEnd > (c->audioEpoch + 1) * c->length) newEnd = (c->audioEpoch + 1) * c->length;
                    if (rawPos >= newEnd) {
                        size_t stepBytes = a->next ? CMSampleBufferGetTotalSampleSize(a->next) : 0;
                        if (t1 > t0) c->audioWinUs += t1 - t0;
                        c->audioWinSteps++;
                        c->audioWinBytes += stepBytes;
                    }
                    continue;
                }
                if (rawPos < uBase) {
                    if (uBase - rawPos <= CLIP_CACHE_SAMPLES / 2) {
                        int64_t fillTo = rawPos + (int64_t)(n - j);
                        if (fillTo > uBase) fillTo = uBase;
                        int64_t fillFrom = (c->cachedEnd > c->cachedFrom && c->cachedEnd <= rawPos) ? c->cachedEnd : rawPos;
                        clipZeroRange(c, fillFrom, fillTo);
                    }
                    break;
                }
                CMBlockBufferRef data = CMSampleBufferGetDataBuffer(a->next);
                if (!data) return false;
                int64_t fillFrom = (c->cachedEnd > c->cachedFrom && c->cachedEnd > uBase && c->cachedEnd <= rawPos)
                    ? c->cachedEnd : uBase;
                int64_t fillTo = uEnd;
                if (fillTo - fillFrom > CLIP_CACHE_SAMPLES / 2) {
                    fillTo = rawPos + 16384;
                    if (fillTo > uEnd) fillTo = uEnd;
                    if (fillTo - fillFrom > CLIP_CACHE_SAMPLES / 2) fillFrom = fillTo - CLIP_CACHE_SAMPLES / 2;
                }
                if (!clipAppendBlock(c, data, fillFrom - uBase, fillFrom, fillTo - fillFrom)) return false;
                break;
            }
            if (!a->next && a->reader.status == AVAssetReaderStatusFailed) return false;
            if (!a->next && rawPos >= c->cachedEnd) {
                int64_t fillTo = rawPos + (int64_t)(n - j);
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
            dst[j] = rawPos >= c->cachedFrom && rawPos < c->cachedEnd
                ? c->cache[(uint64_t)rawPos % CLIP_CACHE_SAMPLES] : 0;
        }
        return true;
    }
}

// Scope latency-sensitive framework work to active recording / streaming.
// Blocking encoder IPC stays off the realtime deadline thread.
static _Thread_local void *activity;
void iso_activity(bool start) {
    @autoreleasepool {
        if (start && !activity) {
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
uint64_t iso_png(const uint8_t *pixels, size_t count, uint32_t w, uint32_t h, bool jpeg,
                 uint8_t *output, size_t capacity) {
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
        if (dst) CGImageDestinationAddImage(dst, image, NULL);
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

// --- Atomic no-follow picture file handles & immutable still surfaces ---
enum { PIC_FILE_SLOTS = 16, STILL_POOL_SLOTS = 384, STILL_BIND_SLOTS = 256 };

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
                id = (still_seq << 8) | (uint64_t)(i + 1u);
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
    unsigned idx = (unsigned)((still_id & 0xffu) - 1u);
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
    unsigned idx = (unsigned)((still_id & 0xffu) - 1u);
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
    SVG_MAX_INPUT = 16u * 1024u * 1024u,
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
