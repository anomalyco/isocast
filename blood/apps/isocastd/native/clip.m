// Local, self-contained file input. The media thread owns every reader.
// Decode in presentation order, retaining at most one lookahead sample.
// AVAssetReader has no playback device and never asks for capture access.
#import <AVFoundation/AVFoundation.h>
#import <CoreVideo/CoreVideo.h>
#import <ImageIO/ImageIO.h>
#include "../../isocastd-core/native/still.h"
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

extern int32_t blood_iosurf_bind_external(uint64_t, CVPixelBufferRef);
extern int32_t blood_iosurf_unbind(uint64_t);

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
    float cache[16384];
    int64_t cachedFrom, cachedEnd;
}
@end
@implementation IsoClip
- (void)dealloc {
    if (token) blood_iosurf_unbind(token);
    if (image) CVPixelBufferRelease(image);
}
@end

enum { MAX_CLIPS = 8 };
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
    if (i >= MAX_CLIPS || !path || !n || memchr(path, 0, n) || !(speed > 0 && speed <= 8)) return false;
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
        while (v->next && CMTimeCompare(CMSampleBufferGetPresentationTimeStamp(v->next), CMTimeMake(due, 48000)) <= 0) {
            CVPixelBufferRef pb = CMSampleBufferGetImageBuffer(v->next);
            if (!pb) return false;
            if (c->image) CVPixelBufferRelease(c->image);
            c->image = CVPixelBufferRetain(pb);
            if (![v step] && v->reader.status == AVAssetReaderStatusFailed) return false;
        }
        return bindImage(c, token, w, h);
    }
}

bool iso_clip_pcm(uint32_t i, uint64_t start, float *dst, size_t n) {
    @autoreleasepool {
        IsoClip *c = clip(i);
        if (!c || !c->audio) return false;
        IsoTrack *a = c->audio;
        // A short decoded window lets simultaneous program, stream and
        // archive readers share PCM even when their blocks are out of phase.
        for (size_t j = 0; j < n; ++j) {
            int64_t pos = (int64_t)((start+j)*c->speed);
            if (c->loop) pos %= c->length;
            if (pos < c->cachedFrom || pos >= c->cachedEnd) {
                if (pos < a->last && ![a restart]) return false;
                a->last = pos;
                while (a->next) {
                    int64_t base = CMTimeConvertScale(CMSampleBufferGetPresentationTimeStamp(a->next), 48000,
                                                     kCMTimeRoundingMethod_Default).value;
                    int64_t end = base + CMSampleBufferGetNumSamples(a->next);
                    if (pos >= end) { [a step]; continue; }
                    if (pos < base) break;
                    int64_t from = MAX(base, pos-2048);
                    int64_t count = MIN(16384, end-from);
                    CMBlockBufferRef data = CMSampleBufferGetDataBuffer(a->next);
                    if (!data || CMBlockBufferCopyDataBytes(data, (from-base)*sizeof(float), count*sizeof(float), c->cache)) return false;
                    c->cachedFrom = from;
                    c->cachedEnd = from+count;
                    break;
                }
                if (!a->next && a->reader.status == AVAssetReaderStatusFailed) return false;
            }
            dst[j] = pos >= c->cachedFrom && pos < c->cachedEnd ? c->cache[pos-c->cachedFrom] : 0;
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
