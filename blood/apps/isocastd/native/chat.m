// The FFI boundary carries complete UTF-8 WebSocket frames. Parse providers,
// apply moderation and own cursors on the control thread.
#import <Foundation/Foundation.h>
#import <CoreVideo/CoreVideo.h>
#include <stdint.h>
#include <stdbool.h>

extern int32_t blood_iosurf_bind_external(uint64_t, CVPixelBufferRef);
extern int32_t blood_iosurf_unbind(uint64_t);

@interface IsoChat : NSObject <NSURLSessionTaskDelegate> {
@public
    NSURLSession *session;
    NSURLSessionWebSocketTask *socket;
    NSMutableArray<NSData *> *messages;
    BOOL failed;
    NSUInteger total;
}
- (void)receive;
@end

@implementation IsoChat
- (void)URLSession:(NSURLSession *)s task:(NSURLSessionTask *)task
    willPerformHTTPRedirection:(NSHTTPURLResponse *)response newRequest:(NSURLRequest *)request
    completionHandler:(void (^)(NSURLRequest *))complete {
    (void)s; (void)task; (void)response; (void)request;
    complete(nil);
}
- (void)receive {
    [socket receiveMessageWithCompletionHandler:^(NSURLSessionWebSocketMessage *message, NSError *error) {
        NSData *data = message.string ? [message.string dataUsingEncoding:NSUTF8StringEncoding] : message.data;
        @synchronized(self) {
            if (error || !data || data.length > 65536 || self->messages.count >= 4096 ||
                self->total + data.length > 4194304) { self->failed = YES; return; }
            [self->messages addObject:data];
            self->total += data.length;
        }
        [self receive];
    }];
}
@end

static IsoChat *feed;
static CVPixelBufferRef picture;
static _Thread_local uint64_t bound;
void iso_chat_stop(void) {
    @autoreleasepool {
        if (feed) [feed->session invalidateAndCancel];
        feed = nil;
    }
}
bool iso_chat_begin(const char *data, size_t len) {
    if (!data || !len) return false;
    @autoreleasepool {
        NSString *address = [[NSString alloc] initWithBytes:data length:len encoding:NSUTF8StringEncoding];
        NSURL *url = [NSURL URLWithString:address];
        if (![url.scheme isEqual:@"ws"] || ![url.host isEqual:@"127.0.0.1"] ||
            !url.port || url.user || url.password || url.port.integerValue <= 0 || url.port.integerValue > 65535) return false;
        iso_chat_stop();
        feed = [IsoChat new];
        feed->messages = [NSMutableArray array];
        NSURLSessionConfiguration *cfg = NSURLSessionConfiguration.ephemeralSessionConfiguration;
        cfg.connectionProxyDictionary = @{};
        cfg.HTTPShouldSetCookies = NO;
        feed->session = [NSURLSession sessionWithConfiguration:cfg delegate:feed delegateQueue:nil];
        feed->socket = [feed->session webSocketTaskWithURL:url];
        feed->socket.maximumMessageSize = 65536;
        [feed->socket resume];
        [feed receive];
        return true;
    }
}
void iso_chat_send(const char *data, size_t len) {
    @autoreleasepool {
        IsoChat *f = feed;
        if (!f || !len) return;
        NSString *line = [[NSString alloc] initWithBytes:data length:len encoding:NSUTF8StringEncoding];
        if (!line) return;
        [f->socket sendMessage:[[NSURLSessionWebSocketMessage alloc] initWithString:line] completionHandler:^(NSError *e) {
            if (e) { @synchronized(f) { f->failed = YES; } }
        }];
    }
}
int32_t iso_chat_read(uint8_t *dst, size_t cap) {
    @autoreleasepool {
        if (!feed) return -1;
        @synchronized(feed) {
            NSData *data = feed->messages.firstObject;
            if (!data) return feed->failed ? -1 : 0;
            if (data.length > cap || (data.length && !dst)) return -1;
            if (data.length) memcpy(dst, data.bytes, data.length);
            feed->total -= data.length;
            [feed->messages removeObjectAtIndex:0];
            return (int32_t)data.length;
        }
    }
}
void iso_chat_paint(const uint8_t *pixels, size_t n, uint32_t w, uint32_t h) {
    @autoreleasepool {
        CVPixelBufferRef pb = NULL;
        if (pixels && n && w && h && w <= 8192 && h <= 8192 && n == (uint64_t)w*h*4) {
            NSDictionary *attrs = @{(id)kCVPixelBufferIOSurfacePropertiesKey: @{},
                                    (id)kCVPixelBufferMetalCompatibilityKey: @YES};
            if (CVPixelBufferCreate(NULL, w, h, kCVPixelFormatType_32BGRA, (__bridge CFDictionaryRef)attrs, &pb)) return;
            if (CVPixelBufferLockBaseAddress(pb, 0)) { CVPixelBufferRelease(pb); return; }
            uint8_t *dst = CVPixelBufferGetBaseAddress(pb);
            size_t bpr = CVPixelBufferGetBytesPerRow(pb);
            size_t row = (size_t)w * 4;
            for (uint32_t y = 0; y < h; y++) memcpy(dst + (size_t)y * bpr, pixels + (size_t)y * row, row);
            CVPixelBufferUnlockBaseAddress(pb, 0);
        }
        @synchronized([IsoChat class]) {
            if (picture) CVPixelBufferRelease(picture);
            picture = pb;
        }
    }
}
bool iso_chat_frame(uint64_t token) {
    @synchronized([IsoChat class]) {
        if (bound) { blood_iosurf_unbind(bound); bound = 0; }
        if (!token || !picture || blood_iosurf_bind_external(token, picture)) return false;
        bound = token;
        return true;
    }
}

// Local collector only. No redirects, cookies, credential store or proxy.
bool iso_send_report(const char *data, size_t len, const uint8_t *bytes, size_t n) {
    @autoreleasepool {
        if (!len || !n) return false;
        NSURL *url = [NSURL URLWithString:[[NSString alloc] initWithBytes:data length:len encoding:NSUTF8StringEncoding]];
        if (![url.scheme isEqual:@"http"] || ![url.host isEqual:@"127.0.0.1"] ||
            url.user || url.password || !url.port || url.port.integerValue <= 0 || url.port.integerValue > 65535) return false;
        NSURLSessionConfiguration *cfg = NSURLSessionConfiguration.ephemeralSessionConfiguration;
        cfg.connectionProxyDictionary = @{};
        cfg.HTTPShouldSetCookies = NO;
        cfg.URLCredentialStorage = nil;
        NSURLSession *client = [NSURLSession sessionWithConfiguration:cfg delegate:[IsoChat new] delegateQueue:nil];
        NSMutableURLRequest *req = [NSMutableURLRequest requestWithURL:url];
        req.HTTPMethod = @"POST";
        req.timeoutInterval = 2;
        [req setValue:@"application/zip" forHTTPHeaderField:@"Content-Type"];
        req.HTTPBody = [NSData dataWithBytes:bytes length:n];
        __block BOOL ok = NO;
        dispatch_semaphore_t done = dispatch_semaphore_create(0);
        [[client dataTaskWithRequest:req completionHandler:^(NSData *d, NSURLResponse *resp, NSError *err) {
            (void)d;
            NSInteger code = [(NSHTTPURLResponse *)resp statusCode];
            ok = !err && code >= 200 && code < 300;
            dispatch_semaphore_signal(done);
        }] resume];
        long timeout = dispatch_semaphore_wait(done, dispatch_time(DISPATCH_TIME_NOW, 3 * NSEC_PER_SEC));
        [client invalidateAndCancel];
        return !timeout && ok;
    }
}
