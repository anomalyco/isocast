#import "browser.h"
#include <errno.h>
#include <fcntl.h>
#include <unistd.h>

uint64_t nowUS(void) {
    return clock_gettime_nsec_np(CLOCK_UPTIME_RAW) / 1000;
}

// Supported macOS targets are little-endian. Fields at offsets 13 and 21
// are unaligned, so keep all loads/stores byte-safe.
NSMutableData *record(const char tag[4], size_t length) {
    NSMutableData *data = [NSMutableData dataWithLength:8 + length];
    uint8_t *bytes = data.mutableBytes;
    uint32_t n = (uint32_t)length;
    memcpy(bytes, tag, 4);
    memcpy(bytes + 4, &n, 4);
    return data;
}

static BOOL getDecimal(const char **cursor, uint64_t *out) {
    const char *p = *cursor;
    uint64_t value = 0;
    while (*p >= '0' && *p <= '9') {
        unsigned digit = *p++ - '0';
        if (value > (UINT64_MAX - digit) / 10) return NO;
        value = value * 10 + digit;
    }
    if (p == *cursor) return NO;
    *cursor = p;
    *out = value;
    return YES;
}

// RATE[(@|+)END_US]:BASE64. Empty audio is an ordered document reset.
// Do not resample, stitch runs or infer silence from pipe arrival times.
NSData *audioRecord(NSString *message) {
    if (message.length > 32 + 2048000 || ![message canBeConvertedToEncoding:NSASCIIStringEncoding]) return nil;
    const char *start = message.UTF8String, *p = start;
    uint64_t rate, end = 0;
    if (!p || !getDecimal(&p, &rate) || rate < 8000 || rate > 192000) return nil;
    BOOL resumed = *p == '+', timed = resumed || *p == '@';
    if (timed) {
        p++;
        if (!getDecimal(&p, &end)) return nil;
    }
    if (*p != ':') return nil;
    NSUInteger off = p + 1 - start;
    if (message.length - off > (8 * rate + 2) / 3 * 4) return nil;
    NSData *pcm = [[NSData alloc] initWithBase64EncodedString:[message substringFromIndex:off] options:0];
    if (!pcm || pcm.length % 8 || pcm.length > 8 * rate) return nil;
    timed = timed && pcm.length;
    size_t meta = timed ? 13 : 4;
    NSMutableData *result = record(timed ? "AUDT" : "AUDI", meta + pcm.length);
    uint8_t *fields = (uint8_t *)result.mutableBytes + 8;
    uint32_t hz = (uint32_t)rate;
    memcpy(fields, &hz, 4);
    if (timed) {
        fields[4] = resumed;
        memcpy(fields + 5, &end, 8);
    }
    if (pcm.length) memcpy(fields + meta, pcm.bytes, pcm.length);
    return result;
}

// WKWebView snapshots flatten alpha onto white. For an overlay, WebKit's
// transparent PDF viewport is the public macOS 14 path to an alpha channel.
NSMutableData *picture(uint32_t w, uint32_t h, CGImageRef image, NSData *pdf) {
    NSMutableData *data = record("FRMT", 12 + (size_t)w * h * 4);
    uint8_t *bytes = data.mutableBytes;
    memcpy(bytes + 8, &w, 4);
    memcpy(bytes + 12, &h, 4);
    uint8_t *pixels = bytes + 20;
    if (!image && !pdf) return data; // unload: clear the final picture
    CGColorSpaceRef space = CGColorSpaceCreateWithName(kCGColorSpaceSRGB);
    CGContextRef ctx = CGBitmapContextCreate(pixels, w, h, 8, w * 4, space,
                                             kCGImageAlphaPremultipliedFirst | kCGBitmapByteOrder32Little);
    CGColorSpaceRelease(space);
    if (!ctx) return nil;
    CGRect rect = CGRectMake(0, 0, w, h);
    CGContextSetBlendMode(ctx, kCGBlendModeCopy);
    if (image) {
        CGContextDrawImage(ctx, rect, image);
    } else {
        CGDataProviderRef provider = CGDataProviderCreateWithCFData((__bridge CFDataRef)pdf);
        CGPDFDocumentRef doc = provider ? CGPDFDocumentCreateWithProvider(provider) : NULL;
        CGPDFPageRef page = doc ? CGPDFDocumentGetPage(doc, 1) : NULL;
        if (page) {
            CGContextConcatCTM(ctx, CGPDFPageGetDrawingTransform(page, kCGPDFMediaBox, rect, 0, false));
            CGContextSetBlendMode(ctx, kCGBlendModeNormal);
            CGContextDrawPDFPage(ctx, page);
        }
        if (doc) CGPDFDocumentRelease(doc);
        if (provider) CGDataProviderRelease(provider);
        if (!page) { CGContextRelease(ctx); return nil; }
    }
    CGContextRelease(ctx);
    for (size_t i = 0; i < (size_t)w * h * 4; i += 4) {
        unsigned a = pixels[i + 3];
        if (!a || a == 255) continue;
        for (unsigned k = 0; k < 3; k++)
            pixels[i + k] = MIN(255u, (pixels[i + k] * 255u + a / 2) / a);
    }
    return data;
}

static BOOL writeAll(int fd, NSData *record) {
    const uint8_t *p = record.bytes;
    for (size_t n = record.length; n;) {
        ssize_t count = write(fd, p, n);
        if (count < 0 && errno == EINTR) continue;
        if (count <= 0) return NO;
        p += count;
        n -= count;
    }
    return YES;
}

// One blocking writer, one waiting frame. The main run loop always remains
// available to handle stdin EOF and SIGTERM even when stdout is full.
@implementation Records {
    int _fd;
    BOOL _writing;
    NSMutableArray<NSData *> *_messages;
    size_t _queued;
    NSMutableData *_frame;
    uint64_t _captured;
    NSData *_failure;
}

- (instancetype)init {
    if (!(self = [super init])) return nil;
    _fd = fcntl(STDOUT_FILENO, F_DUPFD_CLOEXEC, 3);
    if (_fd < 0 || dup2(STDERR_FILENO, STDOUT_FILENO) < 0) return nil;
    _messages = [NSMutableArray array];
    return self;
}

- (BOOL)pendingFrame { return _frame != nil; }

- (void)drain {
    if (_writing) return;
    NSData *next = _failure;
    BOOL terminal = next != nil;
    uint64_t captured = 0;
    if (!terminal && _messages.count) {
        next = _messages.firstObject;
        _queued -= next.length;
        [_messages removeObjectAtIndex:0];
    } else if (!terminal && _frame) {
        next = _frame;
        _frame = nil;
        captured = _captured;
    }
    if (!next) return;
    _writing = YES;
    dispatch_async(dispatch_get_global_queue(QOS_CLASS_USER_INITIATED, 0), ^{
        if (captured) {
            uint32_t age = (uint32_t)MIN(500000ull, nowUS() - captured);
            memcpy((uint8_t *)[(NSMutableData *)next mutableBytes] + 16, &age, 4);
        }
        BOOL ok = writeAll(self->_fd, next);
        dispatch_async(dispatch_get_main_queue(), ^{
            self->_writing = NO;
            if (!ok || terminal) {
                self->_finished = YES;
                endInput();
            } else [self drain];
        });
    });
}

- (void)send:(NSData *)data {
    if (!data || _failed) return;
    if (_messages.count >= 128 || _queued + data.length > (4 << 20)) {
        [self fail:@"browser output queue full"];
        return;
    }
    [_messages addObject:data];
    _queued += data.length;
    [self drain];
}

- (void)frame:(NSMutableData *)data captured:(uint64_t)when {
    _frame = data;
    _captured = when;
    [self drain];
}

- (void)clearFrame {
    _frame = nil;
    _captured = 0;
}

- (void)fail:(NSString *)reason {
    if (_failed) return;
    _failed = YES;
    NSData *text = [reason dataUsingEncoding:NSUTF8StringEncoding];
    NSMutableData *data = record("FAIL", text.length);
    memcpy((uint8_t *)data.mutableBytes + 8, text.bytes, text.length);
    _failure = data;
    [self drain];
    endInput();
}

- (void)dealloc {
    if (_fd >= 0) close(_fd);
}
@end
