// Developer stand-in: a local still image, optional window rectangles and
// per-source crop/mask. No screen enumeration or pointer API is involved.
#import <Foundation/Foundation.h>
#import <ImageIO/ImageIO.h>
#import <CoreVideo/CoreVideo.h>
#import <CoreGraphics/CoreGraphics.h>
#include <stdbool.h>
extern int32_t blood_iosurf_bind_external(uint64_t, CVPixelBufferRef);

static double number(id value, double fallback) {
    return [value isKindOfClass:NSNumber.class] ? [value doubleValue] : fallback;
}
static NSArray *array(id value) {
    return [value isKindOfClass:NSArray.class] ? value : @[];
}
static NSDictionary *dict(id value) {
    return [value isKindOfClass:NSDictionary.class] ? value : @{};
}
bool iso_screen_bind(uint64_t token, const uint8_t *bytes, size_t len,
                     uint32_t *width, uint32_t *height) {
    @autoreleasepool {
        NSData *data = [NSData dataWithBytes:bytes length:len];
        NSDictionary *obj = dict([NSJSONSerialization JSONObjectWithData:data options:0 error:nil]);
        NSString *mode = obj[@"mode"];
        bool appMode = [mode isKindOfClass:NSString.class] && [mode isEqual:@"application"];
        CGImageRef cg = NULL;
        int64_t w = (int64_t)number(obj[@"width"], 0), h = (int64_t)number(obj[@"height"], 0);
        if (!appMode || w <= 0 || h <= 0) {
            NSString *file = obj[@"picture"];
            if (![file isKindOfClass:NSString.class] || !file.isAbsolutePath) return false;
            NSURL *url = [NSURL fileURLWithPath:file];
            CGImageSourceRef image = CGImageSourceCreateWithURL((__bridge CFURLRef)url, NULL);
            if (!image) return false;
            cg = CGImageSourceCreateImageAtIndex(image, 0, NULL);
            CFRelease(image);
            if (!cg) return false;
            if (w <= 0) w = CGImageGetWidth(cg);
            if (h <= 0) h = CGImageGetHeight(cg);
        }
        double left = 0, top = 0, right = 0, bottom = 0, rx = 0, ry = 0;
        for (id entry in array(obj[@"filters"])) {
            NSDictionary *f = dict(entry);
            if ([f[@"kind"] isEqual:@"crop_pad"]) {
                left = number(f[@"left"], 0);
                right = number(f[@"right"], 0);
                top = number(f[@"top"], 0);
                bottom = number(f[@"bottom"], 0);
            } else if ([f[@"kind"] isEqual:@"shape_mask"] && [f[@"shape"] isEqual:@"ellipse"]) {
                rx = number(f[@"width"], 1) * .5;
                ry = number(f[@"height"], 1) * .5;
            }
        }
        if (w <= 0 || h <= 0 || w > 8192 || h > 8192 || left < 0 || top < 0 || right < 0 || bottom < 0 ||
            w <= left + right || h <= top + bottom) { if (cg) CGImageRelease(cg); return false; }
        size_t cw = w - left - right, ch = h - top - bottom;
        CVPixelBufferRef pb = NULL;
        NSDictionary *opts = @{(id)kCVPixelBufferIOSurfacePropertiesKey:@{},
                               (id)kCVPixelBufferMetalCompatibilityKey:@YES};
        if (CVPixelBufferCreate(NULL, cw, ch, kCVPixelFormatType_32BGRA, (__bridge CFDictionaryRef)opts, &pb)) {
            if (cg) CGImageRelease(cg);
            return false;
        }
        if (CVPixelBufferLockBaseAddress(pb, 0)) { if (cg) CGImageRelease(cg); CVPixelBufferRelease(pb); return false; }
        CGColorSpaceRef cs = CGColorSpaceCreateDeviceRGB();
        CGContextRef c = CGBitmapContextCreate(CVPixelBufferGetBaseAddress(pb), cw, ch, 8,
            CVPixelBufferGetBytesPerRow(pb), cs, kCGBitmapByteOrder32Little | kCGImageAlphaPremultipliedFirst);
        CGColorSpaceRelease(cs);
        bool ok = c != NULL;
        if (c) {
            CGContextClearRect(c, CGRectMake(0, 0, cw, ch));
            if (rx > 0 && ry > 0) {
                CGContextAddEllipseInRect(c, CGRectMake((.5-rx)*cw, (.5-ry)*ch, 2*rx*cw, 2*ry*ch));
                CGContextClip(c);
            }
            if (appMode) {
                CGContextSetRGBFillColor(c, 0, 0, 0, 1);
                CGContextFillRect(c, CGRectMake(0, 0, cw, ch));
            } else if (cg) {
                CGContextDrawImage(c, CGRectMake(-left, -bottom, w, h), cg);
            }
            CGContextSetRGBFillColor(c, 1, 0, 1, 1);
            for (id raw in array(obj[@"windows"])) {
                NSArray *win = array(raw);
                if (win.count < 2 || ![win[0] isKindOfClass:NSString.class]) continue;
                bool hidden = false;
                for (id app in array(obj[@"hidden_apps"])) {
                    NSString *key = dict(app)[@"id"];
                    NSString *target = win[0];
                    if ([key isKindOfClass:NSString.class] && key.length && target.length >= key.length &&
                        [target compare:key options:NSCaseInsensitiveSearch range:NSMakeRange(0, key.length)] == NSOrderedSame &&
                        (target.length == key.length || [target characterAtIndex:key.length] == '.'))
                        hidden = true;
                }
                NSArray *p = array(win[1]);
                if (hidden || p.count != 4) continue;
                double x = number(p[0],0), y = number(p[1],0), r = number(p[2],0), b = number(p[3],0);
                CGContextFillRect(c, CGRectMake(x*w-left,(1-b)*h-bottom,(r-x)*w,(b-y)*h));
            }
            CGContextRelease(c);
        }
        if (cg) CGImageRelease(cg);
        CVPixelBufferUnlockBaseAddress(pb, 0);
        if (ok) ok = blood_iosurf_bind_external(token, pb) == 0;
        CVPixelBufferRelease(pb);
        *width = (uint32_t)cw;
        *height = (uint32_t)ch;
        return ok;
    }
}
