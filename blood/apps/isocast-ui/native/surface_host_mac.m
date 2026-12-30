// Native surfaces for the Isocast window: IOSurface video monitors, AGM1 audio
// meters and the recording clock, as CALayers over the pkg/ui Metal chrome. The
// chrome lays out the holes; this file fills them, so meters and the clock never
// make the chrome draw a frame.
#import <AppKit/AppKit.h>
#import <QuartzCore/QuartzCore.h>
#import <IOSurface/IOSurface.h>
#import <CoreVideo/CoreVideo.h>
#import <CoreText/CoreText.h>
#include <fcntl.h>
#include <math.h>
#include <stdatomic.h>
#include <string.h>
#include <sys/mman.h>
#include <sys/stat.h>
#include <unistd.h>

extern void *blood_mac_nswindow(uint64_t host);

enum { KIND_VIDEO = 1, KIND_METER = 2, KIND_TIMER = 3 };
enum { SHM_MAGIC = 0x314d4853, AGM_MAGIC = 0x314d4741, AGM_ROW = 44, AGM_ROWS = 192, SHM_HEAD = 64 };
enum { VIDEO_W = 1280, VIDEO_H = 720 };

static CGColorRef ish_rgb(uint32_t rgb, CGFloat a) {
    return [NSColor colorWithSRGBRed:((rgb >> 16) & 255) / 255.0 green:((rgb >> 8) & 255) / 255.0
                                blue:(rgb & 255) / 255.0 alpha:a].CGColor;
}

@interface IshView : NSView
@end
@implementation IshView
- (NSView *)hitTest:(NSPoint)p { (void)p; return nil; }
@end

@interface IshSlot : NSObject
@property(nonatomic) uint32_t kind, row, muted, seen, visible;
@property(nonatomic, strong) CALayer *layer;
@property(nonatomic, strong) NSArray<CALayer *> *parts;
@end
@implementation IshSlot
@end

@interface IshTicker : NSObject
@end

static IshView *g_view;
static CALayer *g_root;
static NSMutableDictionary<NSNumber *, IshSlot *> *g_slots;
static IshTicker *g_ticker;
static CADisplayLink *g_link;
static NSMutableArray *g_surfaces;
static CTFontRef g_mono;
static uint32_t g_hidden;
static const uint8_t *g_shm;
static size_t g_shm_size;
static uint64_t g_ticks;
static uint32_t g_synth;
static uint32_t g_timer_running;
static uint64_t g_timer_base_ms, g_timer_since_ms, g_timer_shown = UINT64_MAX;
static float g_rows[AGM_ROWS][4];
static uint64_t g_clips[AGM_ROWS];
static double g_clip_until[AGM_ROWS];

static double ish_now(void) { return CACurrentMediaTime(); }
static uint64_t ish_wall_ms(void) { return (uint64_t)([[NSDate date] timeIntervalSince1970] * 1000.0); }

// --- Demo pictures: a 420v bar chart, an x420 ramp and a BGRA cover slate. ---

static void ish_yuv(double r, double g, double b, double *y, double *cb, double *cr) {
    double l = 0.2126 * r + 0.7152 * g + 0.0722 * b;
    *y = 16.0 + 219.0 * l;
    *cb = 128.0 + 224.0 * (b - l) / 1.8556;
    *cr = 128.0 + 224.0 * (r - l) / 1.5748;
}

static IOSurfaceRef ish_planar(OSType fmt) {
    CVPixelBufferRef pb = NULL;
    NSDictionary *attrs = @{ (id)kCVPixelBufferIOSurfacePropertiesKey: @{} };
    if (CVPixelBufferCreate(kCFAllocatorDefault, VIDEO_W, VIDEO_H, fmt, (__bridge CFDictionaryRef)attrs, &pb) != kCVReturnSuccess) return NULL;
    IOSurfaceRef s = CVPixelBufferGetIOSurface(pb);
    if (s) CFRetain(s);
    CVPixelBufferRelease(pb);
    return s;
}

static IOSurfaceRef ish_bars_420v(void) {
    IOSurfaceRef s = ish_planar(kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange);
    if (!s) return NULL;
    static const double bars[7][3] = { {.75, .75, .75}, {.75, .75, 0}, {0, .75, .75}, {0, .75, 0}, {.75, 0, .75}, {.75, 0, 0}, {0, 0, .75} };
    IOSurfaceLock(s, 0, NULL);
    uint8_t *yp = IOSurfaceGetBaseAddressOfPlane(s, 0), *uv = IOSurfaceGetBaseAddressOfPlane(s, 1);
    size_t ys = IOSurfaceGetBytesPerRowOfPlane(s, 0), us = IOSurfaceGetBytesPerRowOfPlane(s, 1);
    for (size_t r = 0; r < VIDEO_H; r++) {
        for (size_t c = 0; c < VIDEO_W; c++) {
            double y, cb, cr;
            if (r < VIDEO_H * 3 / 4) { const double *k = bars[c * 7 / VIDEO_W]; ish_yuv(k[0], k[1], k[2], &y, &cb, &cr); }
            else { double v = 0.08 + 0.5 * (double)c / VIDEO_W; ish_yuv(v, v, v, &y, &cb, &cr); }
            yp[r * ys + c] = (uint8_t)lround(y);
            if (!(r & 1) && !(c & 1)) { uv[(r / 2) * us + c] = (uint8_t)lround(cb); uv[(r / 2) * us + c + 1] = (uint8_t)lround(cr); }
        }
    }
    IOSurfaceUnlock(s, 0, NULL);
    return s;
}

static IOSurfaceRef ish_ramp_x420(void) {
    IOSurfaceRef s = ish_planar(kCVPixelFormatType_420YpCbCr10BiPlanarVideoRange);
    if (!s) return NULL;
    IOSurfaceLock(s, 0, NULL);
    uint8_t *yp = IOSurfaceGetBaseAddressOfPlane(s, 0), *uv = IOSurfaceGetBaseAddressOfPlane(s, 1);
    size_t ys = IOSurfaceGetBytesPerRowOfPlane(s, 0), us = IOSurfaceGetBytesPerRowOfPlane(s, 1);
    for (size_t r = 0; r < VIDEO_H; r++) {
        uint16_t *row = (uint16_t *)(yp + r * ys);
        for (size_t c = 0; c < VIDEO_W; c++) {
            double v = 0.06 + 0.34 * (double)c / VIDEO_W + 0.12 * (double)r / VIDEO_H;
            row[c] = (uint16_t)(lround(64.0 + 876.0 * v) << 6);
        }
    }
    for (size_t r = 0; r < VIDEO_H / 2; r++) {
        uint16_t *row = (uint16_t *)(uv + r * us);
        for (size_t c = 0; c < VIDEO_W / 2; c++) {
            row[2 * c] = (uint16_t)(540 << 6);
            row[2 * c + 1] = (uint16_t)(500 << 6);
        }
    }
    IOSurfaceUnlock(s, 0, NULL);
    return s;
}

static IOSurfaceRef ish_slate_bgra(void) {
    NSDictionary *props = @{ (id)kIOSurfaceWidth: @(VIDEO_W), (id)kIOSurfaceHeight: @(VIDEO_H),
        (id)kIOSurfacePixelFormat: @((uint32_t)kCVPixelFormatType_32BGRA), (id)kIOSurfaceBytesPerElement: @4,
        (id)kIOSurfaceBytesPerRow: @(VIDEO_W * 4) };
    IOSurfaceRef s = IOSurfaceCreate((__bridge CFDictionaryRef)props);
    if (!s) return NULL;
    IOSurfaceLock(s, 0, NULL);
    CGColorSpaceRef cs = CGColorSpaceCreateWithName(kCGColorSpaceSRGB);
    CGContextRef cg = CGBitmapContextCreate(IOSurfaceGetBaseAddress(s), VIDEO_W, VIDEO_H, 8, IOSurfaceGetBytesPerRow(s), cs,
                                            kCGImageAlphaPremultipliedFirst | kCGBitmapByteOrder32Little);
    if (cg) {
        CGContextSetFillColorWithColor(cg, ish_rgb(0x121212, 1));
        CGContextFillRect(cg, CGRectMake(0, 0, VIDEO_W, VIDEO_H));
        CTFontRef f = CTFontCreateUIFontForLanguage(kCTFontUIFontSystem, 44, NULL);
        NSDictionary *a = @{ (id)kCTFontAttributeName: (__bridge id)f, (id)kCTForegroundColorAttributeName: (__bridge id)ish_rgb(0xbbbbbb, 1) };
        CTLineRef line = CTLineCreateWithAttributedString((__bridge CFAttributedStringRef)[[NSAttributedString alloc] initWithString:@"We'll be right back" attributes:a]);
        CGRect b = CTLineGetImageBounds(line, cg);
        CGContextSetTextPosition(cg, (VIDEO_W - b.size.width) / 2, (VIDEO_H - b.size.height) / 2);
        CTLineDraw(line, cg);
        CFRelease(line);
        if (f) CFRelease(f);
        CGContextRelease(cg);
    }
    CGColorSpaceRelease(cs);
    IOSurfaceUnlock(s, 0, NULL);
    return s;
}

static void ish_make_surfaces(void) {
    if (g_surfaces) return;
    g_surfaces = [NSMutableArray array];
    IOSurfaceRef made[3] = { ish_bars_420v(), ish_ramp_x420(), ish_slate_bgra() };
    for (int i = 0; i < 3; i++) [g_surfaces addObject:made[i] ? (__bridge_transfer id)made[i] : [NSNull null]];
}

// --- AGM1 meters, read straight from the daemon's shared-memory seqlock. ---

static int ish_read_agm(uint8_t *dst, size_t cap, uint32_t *len) {
    if (!g_shm || g_shm_size < SHM_HEAD) return 0;
    const _Atomic uint32_t *magic = (const _Atomic uint32_t *)g_shm;
    const _Atomic uint32_t *n_at = (const _Atomic uint32_t *)(g_shm + 12);
    const _Atomic uint64_t *seq_at = (const _Atomic uint64_t *)(g_shm + 16);
    if (atomic_load_explicit(magic, memory_order_acquire) != SHM_MAGIC) return 0;
    for (int attempt = 0; attempt < 4; attempt++) {
        uint64_t a = atomic_load_explicit(seq_at, memory_order_acquire);
        if (a == 0 || (a & 1)) continue;
        uint32_t n = atomic_load_explicit(n_at, memory_order_relaxed);
        if (n > cap || SHM_HEAD + (size_t)n > g_shm_size) return 0;
        const _Atomic uint64_t *words = (const _Atomic uint64_t *)(g_shm + SHM_HEAD);
        for (size_t i = 0; i < n; i += 8) {
            uint64_t w = atomic_load_explicit(&words[i / 8], memory_order_relaxed);
            memcpy(dst + i, &w, n - i >= 8 ? 8 : n - i);
        }
        atomic_thread_fence(memory_order_acquire);
        if (a != atomic_load_explicit(seq_at, memory_order_relaxed)) continue;
        *len = n;
        return 1;
    }
    return 0;
}

static float ish_f32(const uint8_t *p) { float f; memcpy(&f, p, 4); return isfinite(f) ? f : 0.0f; }
static float ish_db(float amp) { return amp > 0.000001f ? 20.0f * log10f(amp) : -120.0f; }

static void ish_sample_meters(double t) {
    static uint8_t buf[32 + AGM_ROW * AGM_ROWS];
    uint32_t len = 0;
    if (ish_read_agm(buf, sizeof buf, &len) && len >= 32) {
        uint32_t magic, inputs, buses;
        memcpy(&magic, buf, 4); memcpy(&inputs, buf + 24, 4); memcpy(&buses, buf + 28, 4);
        size_t rows = (size_t)inputs + buses;
        if (magic != AGM_MAGIC || rows > AGM_ROWS || 32 + rows * AGM_ROW > len) return;
        for (size_t i = 0; i < rows; i++) {
            const uint8_t *r = buf + 32 + i * AGM_ROW;
            for (int k = 0; k < 4; k++) g_rows[i][k] = ish_db(ish_f32(r + 4 * k));
            uint64_t clips; memcpy(&clips, r + 36, 8);
            if (clips > g_clips[i]) g_clip_until[i] = t + 1.5;
            g_clips[i] = clips;
        }
        return;
    }
    if (!g_synth) return;
    static const float base[8] = { -16, -24, -30, -11, -20, -26, -18, -22 };
    for (int i = 0; i < 8; i++) {
        float rms = base[i] + 3.0f * sinf((float)t * 1.3f + i) + 2.0f * sinf((float)t * 3.7f + 2.0f * i);
        float peak = rms + 6.0f + 2.0f * fabsf(sinf((float)t * 5.1f + i));
        g_rows[i][0] = peak; g_rows[i][1] = peak - 1.0f; g_rows[i][2] = rms; g_rows[i][3] = rms - 0.8f;
    }
}

static CALayer *ish_plain(uint32_t rgb, CGFloat a) {
    CALayer *l = [CALayer layer];
    l.backgroundColor = ish_rgb(rgb, a);
    l.anchorPoint = CGPointZero;
    return l;
}

static NSArray<CALayer *> *ish_meter_parts(CALayer *host) {
    NSMutableArray *parts = [NSMutableArray array];
    for (int ch = 0; ch < 2; ch++) {
        CALayer *track = ish_plain(0x0b0b0b, 1);
        [host addSublayer:track];
        [parts addObject:track];
        for (int z = 0; z < 6; z++) {
            uint32_t zone = (z % 3) == 0 ? 0x3dcb63 : (z % 3) == 1 ? 0xf2c14e : 0xff4d43;
            CALayer *fill = ish_plain(zone, z < 3 ? 1.0 : 0.35);
            [host addSublayer:fill];
            [parts addObject:fill];
        }
    }
    CALayer *dot = ish_plain(0x242424, 1);
    [host addSublayer:dot];
    [parts addObject:dot];
    return parts;
}

static void ish_meter_layout(IshSlot *s, double t) {
    CGSize sz = s.layer.bounds.size;
    CGFloat bar_h = floor((sz.height - 2) / 2), dot = 6, w = sz.width - dot - 4;
    if (w <= 0 || bar_h <= 0) return;
    float *v = g_rows[s.row < AGM_ROWS ? s.row : 0];
    static const float edge[2] = { -12.0f, -3.0f };
    for (int ch = 0; ch < 2; ch++) {
        CGFloat y = ch * (bar_h + 2);
        s.parts[ch * 7].frame = CGRectMake(0, y, w, bar_h);
        float levels[2] = { v[2 + ch], v[ch] };
        for (int pass = 0; pass < 2; pass++) {
            CGFloat to = w * fmin(fmax((levels[pass] + 60.0) / 60.0, 0.0), 1.0);
            CGFloat from = pass == 0 ? 0 : w * fmin(fmax((levels[0] + 60.0) / 60.0, 0.0), 1.0);
            CGFloat cut[4] = { 0, w * (edge[0] + 60) / 60, w * (edge[1] + 60) / 60, w };
            for (int z = 0; z < 3; z++) {
                CGFloat a = fmax(cut[z], from), b = fmin(cut[z + 1], to);
                CALayer *fill = s.parts[ch * 7 + 1 + pass * 3 + z];
                fill.frame = CGRectMake(a, y, fmax(b - a, 0), bar_h);
                if (s.muted) fill.backgroundColor = ish_rgb(0x555555, pass == 0 ? 1.0 : 0.35);
                else fill.backgroundColor = ish_rgb(z == 0 ? 0x3dcb63 : z == 1 ? 0xf2c14e : 0xff4d43, pass == 0 ? 1.0 : 0.35);
            }
        }
    }
    CALayer *d = s.parts[14];
    d.frame = CGRectMake(sz.width - dot, (sz.height - dot) / 2, dot, dot);
    d.cornerRadius = dot / 2;
    d.backgroundColor = ish_rgb(t < g_clip_until[s.row < AGM_ROWS ? s.row : 0] ? 0xff4d43 : 0x242424, 1);
}

// The clock is drawn once a second into a bitmap with its digits centred on the
// hole (CATextLayer's own baseline drifts under a flipped root).
static void ish_timer_text(IshSlot *s) {
    uint64_t now = ish_wall_ms();
    uint64_t ms = g_timer_base_ms + (g_timer_running ? now - (g_timer_since_ms < now ? g_timer_since_ms : now) : 0);
    uint64_t sec = ms / 1000;
    if (sec == g_timer_shown) return;
    CGSize sz = s.layer.bounds.size;
    CGFloat scale = s.layer.contentsScale;
    size_t pw = (size_t)ceil(sz.width * scale), ph = (size_t)ceil(sz.height * scale);
    if (!g_mono || pw == 0 || ph == 0) return;
    g_timer_shown = sec;
    CGColorSpaceRef cs = CGColorSpaceCreateWithName(kCGColorSpaceSRGB);
    CGContextRef cg = CGBitmapContextCreate(NULL, pw, ph, 8, 0, cs, kCGImageAlphaPremultipliedFirst | kCGBitmapByteOrder32Little);
    CGColorSpaceRelease(cs);
    if (!cg) return;
    CGContextScaleCTM(cg, scale, scale);
    NSString *text = [NSString stringWithFormat:@"%02llu:%02llu:%02llu", sec / 3600, sec / 60 % 60, sec % 60];
    NSDictionary *a = @{ (id)kCTFontAttributeName: (__bridge id)g_mono, (id)kCTForegroundColorAttributeName: (__bridge id)ish_rgb(0xff6f67, 1) };
    CTLineRef line = CTLineCreateWithAttributedString((__bridge CFAttributedStringRef)[[NSAttributedString alloc] initWithString:text attributes:a]);
    CGContextSetTextPosition(cg, 0, round((sz.height - CTFontGetCapHeight(g_mono)) / 2 * scale) / scale);
    CTLineDraw(line, cg);
    CFRelease(line);
    CGImageRef img = CGBitmapContextCreateImage(cg);
    CGContextRelease(cg);
    s.layer.contents = (__bridge id)img;
    CGImageRelease(img);
}

static void ish_tick(void) {
    g_ticks++;
    double t = ish_now();
    ish_sample_meters(t);
    [CATransaction begin];
    [CATransaction setDisableActions:YES];
    for (IshSlot *s in g_slots.allValues) {
        if (s.layer.hidden) continue;
        if (s.kind == KIND_METER) ish_meter_layout(s, t);
        else if (s.kind == KIND_TIMER) ish_timer_text(s);
    }
    [CATransaction commit];
}

@implementation IshTicker
- (void)tick:(CADisplayLink *)link { (void)link; ish_tick(); }
@end

static void ish_update_link(void) {
    BOOL want = NO;
    for (IshSlot *s in g_slots.allValues) if (!s.layer.hidden && (s.kind == KIND_METER || s.kind == KIND_TIMER)) want = YES;
    g_link.paused = !want;
}

static IshSlot *ish_slot(uint32_t slot, uint32_t kind) {
    if (!g_root) return nil;
    IshSlot *s = g_slots[@(slot)];
    if (s && s.kind == kind) return s;
    if (s) [s.layer removeFromSuperlayer];
    s = [IshSlot new];
    s.kind = kind;
    if (kind == KIND_TIMER) {
        s.layer = [CALayer layer];
        s.layer.contentsScale = g_view.window.backingScaleFactor ?: 2.0;
        s.layer.contentsGravity = kCAGravityTopLeft;
    } else {
        s.layer = [CALayer layer];
        s.layer.anchorPoint = CGPointZero;
        if (kind == KIND_VIDEO) {
            s.layer.opaque = YES;
            s.layer.backgroundColor = ish_rgb(0x000000, 1);
            s.layer.contentsGravity = kCAGravityResizeAspect;
        } else {
            s.parts = ish_meter_parts(s.layer);
        }
    }
    s.layer.anchorPoint = CGPointZero;
    s.layer.hidden = YES;
    [g_root addSublayer:s.layer];
    g_slots[@(slot)] = s;
    return s;
}

// --- Exports for isocast_ui.MacSurfaces. ---

uint32_t ish_attach(uint64_t host, const uint8_t *fonts, size_t fonts_len) {
    if (g_view) return 1;
    NSWindow *w = (__bridge NSWindow *)blood_mac_nswindow(host);
    if (!w) return 0;
    NSView *cv = w.contentView;
    g_view = [[IshView alloc] initWithFrame:cv.bounds];
    g_view.autoresizingMask = NSViewWidthSizable | NSViewHeightSizable;
    g_root = [CALayer layer];
    g_root.geometryFlipped = YES;
    g_view.layer = g_root;
    g_view.wantsLayer = YES;
    [cv addSubview:g_view positioned:NSWindowAbove relativeTo:nil];
    g_slots = [NSMutableDictionary dictionary];
    for (int i = 0; i < AGM_ROWS; i++) for (int k = 0; k < 4; k++) g_rows[i][k] = -120.0f;
    if (fonts_len > 0 && fonts_len < 1024) {
        NSString *dir = [[NSString alloc] initWithBytes:fonts length:fonts_len encoding:NSUTF8StringEncoding];
        NSURL *url = dir ? [NSURL fileURLWithPath:[dir stringByAppendingPathComponent:@"MartianMono-ExtraLight.ttf"]] : nil;
        CFArrayRef descs = url ? CTFontManagerCreateFontDescriptorsFromURL((__bridge CFURLRef)url) : NULL;
        if (descs && CFArrayGetCount(descs) > 0) g_mono = CTFontCreateWithFontDescriptor(CFArrayGetValueAtIndex(descs, 0), 11, NULL);
        if (descs) CFRelease(descs);
    }
    if (!g_mono) g_mono = CTFontCreateWithName(CFSTR("Menlo"), 11, NULL);
    ish_make_surfaces();
    g_ticker = [IshTicker new];
    g_link = [g_view displayLinkWithTarget:g_ticker selector:@selector(tick:)];
    g_link.paused = YES;
    [g_link addToRunLoop:NSRunLoop.mainRunLoop forMode:NSRunLoopCommonModes];
    return 1;
}

void ish_detach(void) {
    [g_link invalidate];
    g_link = nil;
    [g_view removeFromSuperview];
    g_view = nil;
    g_root = nil;
    g_slots = nil;
    if (g_shm) munmap((void *)g_shm, g_shm_size);
    g_shm = NULL;
    if (g_mono) CFRelease(g_mono);
    g_mono = NULL;
}

uint32_t ish_meter_source(const uint8_t *name, size_t len) {
    if (g_shm) { munmap((void *)g_shm, g_shm_size); g_shm = NULL; g_shm_size = 0; }
    g_synth = len == 0;
    if (len == 0) return 1;
    char path[32];
    if (len >= sizeof path || name[0] != '/') return 0;
    memcpy(path, name, len);
    path[len] = 0;
    int fd = shm_open(path, O_RDONLY, 0);
    if (fd < 0) return 0;
    struct stat st;
    uint32_t ok = !fstat(fd, &st) && st.st_uid == geteuid() && (st.st_mode & 0777) == 0600 && st.st_size >= SHM_HEAD;
    if (ok) {
        void *p = mmap(NULL, (size_t)st.st_size, PROT_READ, MAP_SHARED, fd, 0);
        if (p == MAP_FAILED) ok = 0;
        else { g_shm = p; g_shm_size = (size_t)st.st_size; }
    }
    close(fd);
    return ok;
}

void ish_video(uint32_t slot, uint32_t picture) {
    IshSlot *s = ish_slot(slot, KIND_VIDEO);
    if (!s || s.row == picture) return;
    s.row = picture;
    id surface = picture >= 1 && picture <= g_surfaces.count ? g_surfaces[picture - 1] : nil;
    [CATransaction begin];
    [CATransaction setDisableActions:YES];
    s.layer.contents = surface == [NSNull null] ? nil : surface;
    [CATransaction commit];
}

void ish_meter(uint32_t slot, uint32_t row, uint32_t muted) {
    IshSlot *s = ish_slot(slot, KIND_METER);
    if (!s) return;
    s.row = row;
    s.muted = muted;
}

void ish_timer(uint32_t slot, uint32_t running, uint64_t base_ms, uint64_t since_ms) {
    IshSlot *s = ish_slot(slot, KIND_TIMER);
    if (!s) return;
    g_timer_running = running;
    g_timer_base_ms = base_ms;
    g_timer_since_ms = since_ms;
    g_timer_shown = UINT64_MAX;
    [CATransaction begin];
    [CATransaction setDisableActions:YES];
    ish_timer_text(s);
    [CATransaction commit];
}

void ish_sync_begin(void) {
    for (IshSlot *s in g_slots.allValues) s.seen = 0;
}

void ish_place(uint32_t slot, float x, float y, float w, float h, float radius, uint32_t visible) {
    IshSlot *s = g_slots[@(slot)];
    if (!s) return;
    s.seen = 1;
    s.visible = visible;
    [CATransaction begin];
    [CATransaction setDisableActions:YES];
    BOOL resized = !CGSizeEqualToSize(s.layer.frame.size, CGSizeMake(w, h));
    s.layer.frame = CGRectMake(x, y, w, h);
    if (s.kind == KIND_TIMER && resized) { g_timer_shown = UINT64_MAX; ish_timer_text(s); }
    s.layer.cornerRadius = radius;
    s.layer.masksToBounds = radius > 0;
    s.layer.hidden = !visible || g_hidden;
    if (s.kind == KIND_METER && visible) ish_meter_layout(s, ish_now());
    [CATransaction commit];
}

void ish_sync_end(uint32_t hidden) {
    g_hidden = hidden;
    [CATransaction begin];
    [CATransaction setDisableActions:YES];
    for (IshSlot *s in g_slots.allValues) s.layer.hidden = !s.seen || !s.visible || hidden;
    [CATransaction commit];
    ish_update_link();
}

uint64_t ish_ticks(void) { return g_ticks; }
