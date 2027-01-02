// Native surfaces for the Isocast window: IOSurface video monitors, AGM1 audio
// meters and the recording clock, as CALayers behind the pkg/ui Metal chrome. The
// chrome cuts holes; this file fills them, so live video, meters and the clock
// never make the chrome draw a frame, and menus drawn over a monitor cover it.
#import <AppKit/AppKit.h>
#import <QuartzCore/QuartzCore.h>
#import <IOSurface/IOSurface.h>
#import <CoreVideo/CoreVideo.h>
#import <CoreText/CoreText.h>
#include <errno.h>
#include <fcntl.h>
#include <mach/mach.h>
#include <os/lock.h>
#include <math.h>
#include <servers/bootstrap.h>
#include <stdatomic.h>
#include <stdlib.h>
#include <string.h>
#include <sys/mman.h>
#include <sys/socket.h>
#include <sys/stat.h>
#include <sys/un.h>
#include <unistd.h>

extern void *blood_mac_nswindow(uint64_t host);
extern uint64_t blood_ui_now_ns(void);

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
// AppKit sets the hosted layer's geometry from this, whatever the layer says.
- (BOOL)isFlipped { return YES; }
@end

@interface IshSlot : NSObject
@property(nonatomic) uint32_t kind, row, muted, day, seen, visible, clippedOut;
@property(nonatomic) CGSize size;
@property(nonatomic) CGRect frame;
@property(nonatomic, strong) CALayer *layer;
@property(nonatomic, strong) CALayer *clip;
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
static CTFontRef g_digits;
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

// Opt-in native-layer handoff trace (zero allocation, lock or clock reads when off).
enum { ISH_TRACE_CAP = 8192, ISH_TRACE_VIDEO = 1, ISH_TRACE_METER = 2, ISH_TRACE_DROPPED = 3 };
typedef struct { uint64_t tag, t_ns; } IshTraceEv;
static _Atomic uint32_t g_trace_on;
static os_unfair_lock g_trace_lock = OS_UNFAIR_LOCK_INIT;
static IshTraceEv *g_trace_buf;
static uint32_t g_trace_head, g_trace_len, g_trace_dropped;

static inline void ish_trace_push(uint32_t kind, uint32_t slot) {
    if (__builtin_expect(!atomic_load_explicit(&g_trace_on, memory_order_relaxed), 1)) return;
    uint64_t t_ns = blood_ui_now_ns();
    os_unfair_lock_lock(&g_trace_lock);
    if (g_trace_buf) {
        if (g_trace_len >= ISH_TRACE_CAP) g_trace_dropped++;
        else {
            uint32_t at = (g_trace_head + g_trace_len) % ISH_TRACE_CAP;
            g_trace_buf[at] = (IshTraceEv){ ((uint64_t)(kind & 0xffu)) | ((uint64_t)slot << 8), t_ns };
            g_trace_len++;
        }
    }
    os_unfair_lock_unlock(&g_trace_lock);
}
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

static int ish_read_agm(uint8_t *dst, size_t cap, uint32_t *len, uint64_t *seq_out) {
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
        *seq_out = a;
        return 1;
    }
    return 0;
}

static float ish_f32(const uint8_t *p) { float f; memcpy(&f, p, 4); return isfinite(f) ? f : 0.0f; }
static float ish_db(float amp) { return amp > 0.000001f ? 20.0f * log10f(amp) : -120.0f; }

// The name is announced before the engine creates the block. An engine
// restart can also replace the block under the same name. Check for a
// stalled producer at most twice a second, off the normal read path.
static char g_meter_path[32];
static double g_meter_check;
static uint64_t g_meter_seq;
static uint64_t g_meter_last_seq;
static int g_meter_stopped;

static uint64_t ish_meter_seq(void) { return atomic_load_explicit((const _Atomic uint64_t *)(g_shm + 16), memory_order_acquire); }

static void ish_unmap_meters(void) {
    if (g_shm) munmap((void *)g_shm, g_shm_size);
    g_shm = NULL;
    g_shm_size = g_meter_seq = g_meter_last_seq = 0;
    memset(g_clips, 0, sizeof g_clips);
    memset(g_clip_until, 0, sizeof g_clip_until);
    for (int i = 0; i < AGM_ROWS; i++) for (int k = 0; k < 4; k++) g_rows[i][k] = -120.0f;
}

static int ish_open_meters(void) {
    int fd = shm_open(g_meter_path, O_RDONLY, 0);
    if (fd < 0) return errno == ENOENT;
    struct stat st;
    int ok = !fstat(fd, &st) && st.st_uid == geteuid() && (st.st_mode & 0777) == 0600 && st.st_size >= SHM_HEAD;
    if (ok) {
        void *p = mmap(NULL, (size_t)st.st_size, PROT_READ, MAP_SHARED, fd, 0);
        if (p == MAP_FAILED) ok = 0;
        else { g_shm = p; g_shm_size = (size_t)st.st_size; }
    }
    close(fd);
    return ok;
}

static void ish_check_meters(double t) {
    if (!g_meter_path[0] || t < g_meter_check) return;
    g_meter_check = t + 0.5;
    uint64_t was = g_meter_seq;
    if (g_shm) {
        g_meter_seq = ish_meter_seq();
        if (g_meter_seq != was) return;
        ish_unmap_meters();
    }
    if (!ish_open_meters() || !g_shm) return;
    // The same block, unmoved: a daemon that died leaves its last levels behind, so read them as silence.
    g_meter_seq = ish_meter_seq();
    g_meter_stopped = was > 0 && g_meter_seq == was;
}

static int ish_sample_meters(double t) {
    ish_check_meters(t);
    if (g_meter_stopped && g_shm) {
        if (ish_meter_seq() == g_meter_seq) return 0;
        g_meter_stopped = 0;
    }
    static uint8_t buf[32 + AGM_ROW * AGM_ROWS];
    uint32_t len = 0;
    uint64_t seq = 0;
    if (ish_read_agm(buf, sizeof buf, &len, &seq) && len >= 32) {
        uint32_t magic, inputs, buses;
        memcpy(&magic, buf, 4); memcpy(&inputs, buf + 24, 4); memcpy(&buses, buf + 28, 4);
        size_t rows = (size_t)inputs + buses;
        if (magic != AGM_MAGIC || rows > AGM_ROWS || 32 + rows * AGM_ROW > len) return 0;
        for (size_t i = 0; i < rows; i++) {
            const uint8_t *r = buf + 32 + i * AGM_ROW;
            for (int k = 0; k < 4; k++) g_rows[i][k] = ish_db(ish_f32(r + 4 * k));
            uint64_t clips; memcpy(&clips, r + 36, 8);
            if (clips > g_clips[i]) g_clip_until[i] = t + 1.5;
            g_clips[i] = clips;
        }
        int fresh = seq != g_meter_last_seq;
        g_meter_last_seq = seq;
        return fresh;
    }
    if (!g_synth) return 0;
    static const float base[8] = { -16, -24, -30, -11, -20, -26, -18, -22 };
    for (int i = 0; i < 8; i++) {
        float rms = base[i] + 3.0f * sinf((float)t * 1.3f + i) + 2.0f * sinf((float)t * 3.7f + 2.0f * i);
        float peak = rms + 6.0f + 2.0f * fabsf(sinf((float)t * 5.1f + i));
        g_rows[i][0] = peak; g_rows[i][1] = peak - 1.0f; g_rows[i][2] = rms; g_rows[i][3] = rms - 0.8f;
    }
    return 1;
}

static CALayer *ish_plain(uint32_t rgb, CGFloat a) {
    CALayer *l = [CALayer layer];
    l.backgroundColor = ish_rgb(rgb, a);
    l.anchorPoint = CGPointZero;
    return l;
}

// The chrome's colours, dark then daylight: meter zones, muted, the empty bar; the status bar and its text.
static const uint32_t ISH_ZONE[2][3] = { { 0x22c55e, 0xeab308, 0xef4444 }, { 0x16a34a, 0xca8a04, 0xdc2626 } };
static const uint32_t ISH_MUTED[2] = { 0x4a4a52, 0xb4b4af }, ISH_GROOVE[2] = { 0x2b2b30, 0xd3d3cf };
static const uint32_t ISH_BAR[2] = { 0x17171a, 0xeaeae8 }, ISH_INK[2] = { 0xf4f4f5, 0x141416 };

// Fills a slot for its theme, at once.
static void ish_theme(IshSlot *s, uint32_t day, const uint32_t fill[2]) {
    if (s.layer.backgroundColor && s.day == day) return;
    s.day = day;
    [CATransaction begin];
    [CATransaction setDisableActions:YES];
    s.layer.backgroundColor = ish_rgb(fill[day], 1);
    [CATransaction commit];
}

static NSArray<CALayer *> *ish_meter_parts(CALayer *host) {
    NSMutableArray *parts = [NSMutableArray array];
    for (int i = 0; i < 14; i++) {
        CALayer *part = ish_plain(0, 0);
        [host addSublayer:part];
        [parts addObject:part];
    }
    return parts;
}

// Two bars, lying down or, in a slot taller than it is wide, standing up. Each is
// a clip light under six fills: green, amber and red up to the RMS level, and the
// same paler up to the peak.
static void ish_meter_layout(IshSlot *s, double t) {
    CGSize sz = s.size;
    BOOL up = sz.height > sz.width;
    CGFloat len = up ? sz.height : sz.width, thick = floor(((up ? sz.width : sz.height) - 1) / 2);
    if (len <= 0 || thick <= 0) return;
    static const float silence[4] = { -120, -120, -120, -120 };
    const float *v = s.row < AGM_ROWS ? g_rows[s.row] : silence;
    const CGFloat cut[4] = { 0, len * 48 / 60, len * 57 / 60, len };
    BOOL clipped = s.row < AGM_ROWS && t < g_clip_until[s.row];
    for (int ch = 0; ch < 2; ch++) {
        CGFloat at = ch * (thick + 1), rms = len * fmin(fmax((v[2 + ch] + 60.0) / 60.0, 0.0), 1.0), peak = len * fmin(fmax((v[ch] + 60.0) / 60.0, 0.0), 1.0);
        for (int k = 0; k < 7; k++) {
            int z = (k + 2) % 3;
            CGFloat a = k == 0 ? 0 : fmax(cut[z], k < 4 ? 0 : rms), b = k == 0 ? len : fmax(fmin(cut[z + 1], k < 4 ? rms : peak), a);
            CALayer *part = s.parts[ch * 7 + k];
            part.frame = up ? CGRectMake(at, len - b, thick, b - a) : CGRectMake(a, at, b - a, thick);
            part.backgroundColor = ish_rgb(s.muted && k > 0 ? ISH_MUTED[s.day] : ISH_ZONE[s.day][k == 0 ? 2 : z], k == 0 ? (clipped ? 0.3 : 0) : k < 4 ? 1 : 0.35);
        }
    }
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
    if (!g_digits || pw == 0 || ph == 0) return;
    g_timer_shown = sec;
    CGColorSpaceRef cs = CGColorSpaceCreateWithName(kCGColorSpaceSRGB);
    CGContextRef cg = CGBitmapContextCreate(NULL, pw, ph, 8, 0, cs, kCGImageAlphaPremultipliedFirst | kCGBitmapByteOrder32Little);
    CGColorSpaceRelease(cs);
    if (!cg) return;
    CGContextScaleCTM(cg, scale, scale);
    CGContextSetShouldSmoothFonts(cg, false);
    NSString *text = [NSString stringWithFormat:@"%02llu:%02llu:%02llu", sec / 3600, sec / 60 % 60, sec % 60];
    NSDictionary *a = @{ (id)kCTFontAttributeName: (__bridge id)g_digits, (id)kCTForegroundColorAttributeName: (__bridge id)ish_rgb(ISH_INK[s.day], 1), (id)kCTKernAttributeName: @0.2 };
    CTLineRef line = CTLineCreateWithAttributedString((__bridge CFAttributedStringRef)[[NSAttributedString alloc] initWithString:text attributes:a]);
    CGContextSetTextPosition(cg, 0, round((sz.height - CTFontGetCapHeight(g_digits)) / 2 * scale) / scale);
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
    int fresh_meter = ish_sample_meters(t);
    int drew_meter = 0;
    [CATransaction begin];
    [CATransaction setDisableActions:YES];
    for (IshSlot *s in g_slots.allValues) {
        if (s.layer.hidden || s.clippedOut) continue;
        if (s.kind == KIND_METER) { ish_meter_layout(s, t); drew_meter = 1; }
        else if (s.kind == KIND_TIMER) ish_timer_text(s);
    }
    [CATransaction commit];
    if (fresh_meter && drew_meter) ish_trace_push(ISH_TRACE_METER, 0u);
}

@implementation IshTicker
- (void)tick:(CADisplayLink *)link { (void)link; ish_tick(); }
@end

static void ish_update_link(void) {
    BOOL want = NO;
    for (IshSlot *s in g_slots.allValues) if (!s.layer.hidden && !s.clippedOut && (s.kind == KIND_METER || s.kind == KIND_TIMER)) want = YES;
    g_link.paused = !want;
}

static IshSlot *ish_slot(uint32_t slot, uint32_t kind) {
    if (!g_root) return nil;
    IshSlot *s = g_slots[@(slot)];
    if (s && s.kind == kind) return s;
    if (s) [(s.clip ?: s.layer) removeFromSuperlayer];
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
    if (kind == KIND_VIDEO || kind == KIND_METER) {
        // Wrap video and meter slots so an overflowing preview or partially
        // scrolled meter in a floating Mixer cannot paint into another hole.
        s.clip = [CALayer layer];
        s.clip.anchorPoint = CGPointZero;
        s.clip.masksToBounds = YES;
        s.clip.hidden = YES;
        s.clip.zPosition = (kind == KIND_VIDEO) ? 0 : 1;
        [s.clip addSublayer:s.layer];
        [g_root addSublayer:s.clip];
    } else {
        s.layer.zPosition = 1;
        [g_root addSublayer:s.layer];
    }
    g_slots[@(slot)] = s;
    return s;
}

// --- shared_frames: the daemon's program and preview, zero-copy. ---
// Each feed is its own socket connection and IOSurface ring, serviced by GCD
// on a dedicated serial queue (g_feed_q), so live frames neither wake the Blood
// event loop nor stall behind pkg/ui's main-thread nextDrawable waits. A
// displayed slot goes back to the daemon only after it has been
// replaced, that Core Animation transaction has completed and flushed, and
// IOSurfaceIsInUse says WindowServer has let go of it.

enum { FEED_MAX = 3, RING_MAX = 8, RETIRED_MAX = 24, SHARED_LINE_MAX = 4096, INBOX_CAP = 8192, OUTBOX_CAP = 4096, SIDE_MAX = 8192, PATH_MAX_LEN = 1024, REAP_MIN_MS = 4, REAP_MAX_MS = 16 };
enum { PHASE_IDLE = 0, PHASE_REPLY = 1, PHASE_STREAM = 2, PHASE_BACKOFF = 3 };
enum { FETCH_OK = 0, FETCH_LOOKUP = 1, FETCH_TIMEOUT = 2, FETCH_REFUSED = 3, FETCH_BAD = 4, FETCH_IO = 5 };
enum { MSG_REQUEST = 0x1500ca51, MSG_REPLY = 0x1500ca52, MSG_REFUSED = 0x1500ca53 };
enum { FMT_RGBA = 0x52474241u, FMT_BGRA = 0x42475241u, FMT_420V = 0x34323076u, FMT_420F = 0x34323066u, FMT_X420 = 0x78343230u };

typedef struct { IOSurfaceRef ref; uint64_t gen; uint32_t slot; uint64_t seq; } IshHeld;

typedef struct {
    char service[256];
    uint8_t token[16];
    uint32_t slots, p3;
    IOSurfaceRef refs[RING_MAX];
} IshFetch;

@interface IshFeed : NSObject {
@public
    uint32_t slot, covered, phase, p3, ring_slots, n_retired, has_showing, has_staged, backoff_ms, reap_ms;
    uint64_t epoch, ring_gen, withdrawn_gen, seen_gen;
    double retry_at, withdrawn_at, reap_at;
    int fd;
    char socket[PATH_MAX_LEN], request[PATH_MAX_LEN], service[256];
    uint8_t in[INBOX_CAP], out[OUTBOX_CAP];
    size_t in_len, out_len;
    IOSurfaceRef ring[RING_MAX];
    IshHeld showing, staged;
    IshHeld retired[RETIRED_MAX];
    uint32_t broken;
    uint64_t rx, shown, released, rings, refused, fails;
    CALayer *layer;
    dispatch_source_t rd, timer;
}
@end
@implementation IshFeed
@end

static IshFeed *g_feeds[FEED_MAX];
static uint64_t g_tx_seq, g_done_seq;
static dispatch_queue_t g_fetch_q, g_feed_q;
static _Atomic uint32_t g_video_hidden[FEED_MAX + 1];
// Per-slot Cover state persisted even when no IshFeed is open (owned by g_feed_q once created).
static uint32_t g_slot_covered[FEED_MAX + 1];
// Main-thread-only shadow state to skip redundant per-turn dispatch_sync(g_feed_q, ...)
// and avoid reading g_feeds off g_feed_q in ish_video.
static uint32_t g_main_active[FEED_MAX + 1];
static uint32_t g_main_cover[FEED_MAX + 1];
static char g_main_sock[FEED_MAX + 1][PATH_MAX_LEN];
static char g_main_req[FEED_MAX + 1][PATH_MAX_LEN];

static void ish_ensure_feed_q(void) {
    if (g_feed_q) return;
    dispatch_queue_attr_t attr = dispatch_queue_attr_make_with_qos_class(
        dispatch_queue_attr_make_with_autorelease_frequency(DISPATCH_QUEUE_SERIAL, DISPATCH_AUTORELEASE_FREQUENCY_WORK_ITEM),
        QOS_CLASS_USER_INTERACTIVE, 0);
    g_feed_q = dispatch_queue_create("isocast-ui.feeds", attr);
}
static char g_svc_name[256];
static mach_port_t g_svc_port = MACH_PORT_NULL;

static void feed_schedule(IshFeed *f);
static void feed_fail(IshFeed *f);

static IshFeed *feed_for(uint32_t slot) {
    for (int i = 0; i < FEED_MAX; i++) if (g_feeds[i] && g_feeds[i]->slot == slot) return g_feeds[i];
    return nil;
}

static void held_drop(IshHeld *h) {
    if (h->ref) CFRelease(h->ref);
    *h = (IshHeld){ 0 };
}

static void feed_queue(IshFeed *f, const char *line, size_t n) {
    if (f->fd < 0) return;
    if (f->out_len + n > OUTBOX_CAP) { f->broken = 1; return; }
    memcpy(f->out + f->out_len, line, n);
    f->out_len += n;
}

static void feed_release_line(IshFeed *f, uint64_t gen, uint32_t slot) {
    if (f->fd < 0) return;
    char line[96];
    int n = snprintf(line, sizeof line, "{\"release\":{\"generation\":%llu,\"slot\":%u}}\n", (unsigned long long)gen, slot);
    f->released++;
    feed_queue(f, line, (size_t)n);
}

static void feed_flush(IshFeed *f) {
    if (f->broken && f->fd >= 0) { feed_fail(f); return; }
    size_t at = 0;
    while (f->fd >= 0 && at < f->out_len) {
        ssize_t n = write(f->fd, f->out + at, f->out_len - at);
        if (n > 0) at += (size_t)n;
        else if (n < 0 && errno == EINTR) continue;
        else if (n < 0 && errno == EAGAIN) break;
        else { feed_fail(f); return; }
    }
    if (at > 0 && f->fd >= 0) {
        memmove(f->out, f->out + at, f->out_len - at);
        f->out_len -= at;
    }
}

static void ish_tx_done(uint64_t seq);

// Puts `contents` on the slot's layer in its own committed and flushed
// transaction; returns that transaction's sequence number.
static uint64_t feed_show(IshFeed *f, IOSurfaceRef contents) {
    uint64_t seq = ++g_tx_seq;
    CALayer *layer = f->layer;
    // Actions are disabled and flush sends the commit synchronously on g_feed_q;
    // avoid setCompletionBlock because QuartzCore dispatches it on the main run
    // loop, which would stall slot releases behind main-thread work.
    [CATransaction begin];
    [CATransaction setDisableActions:YES];
    // Never hold CATransaction's lock across commit/flush: QuartzCore locks CA::Context first.
    [CATransaction lock];
    layer.contents = (__bridge id)contents;
    [CATransaction unlock];
    [CATransaction commit];
    [CATransaction flush];
    return seq;
}

static void feed_retire_showing(IshFeed *f, uint64_t seq) {
    if (!f->has_showing) return;
    f->has_showing = 0;
    if (f->n_retired < RETIRED_MAX) {
        f->showing.seq = seq;
        f->retired[f->n_retired++] = f->showing;
        f->showing = (IshHeld){ 0 };
    } else {
        held_drop(&f->showing);
    }
}

// Clears the picture at once: any staged frame goes back unshown and the
// showing one retires behind the transaction that removes it.
static void feed_clear(IshFeed *f) {
    if (f->has_staged) {
        feed_release_line(f, f->staged.gen, f->staged.slot);
        held_drop(&f->staged);
        f->has_staged = 0;
    }
    uint64_t seq = feed_show(f, NULL);
    feed_retire_showing(f, seq);
    ish_tx_done(seq);
}

static void feed_reap(IshFeed *f) {
    uint32_t keep = 0, freed = 0, busy = 0;
    for (uint32_t i = 0; i < f->n_retired; i++) {
        IshHeld e = f->retired[i];
        if (e.seq <= g_done_seq && !IOSurfaceIsInUse(e.ref)) {
            feed_release_line(f, e.gen, e.slot);
            held_drop(&e);
            freed++;
        } else {
            if (e.seq <= g_done_seq) busy++;
            f->retired[keep++] = e;
        }
    }
    f->n_retired = keep;
    if (freed) f->reap_ms = REAP_MIN_MS;
    else if (busy) f->reap_ms = f->reap_ms * 2 > REAP_MAX_MS ? REAP_MAX_MS : f->reap_ms * 2;
    f->reap_at = busy ? ish_now() + f->reap_ms / 1000.0 : 0;
    feed_flush(f);
}

static void ish_tx_done(uint64_t seq) {
    if (seq > g_done_seq) g_done_seq = seq;
    for (int i = 0; i < FEED_MAX; i++) {
        IshFeed *f = g_feeds[i];
        if (f && f->n_retired) { feed_reap(f); feed_schedule(f); }
    }
}

static void feed_disconnect(IshFeed *f) {
    if (f->rd) { dispatch_source_cancel(f->rd); f->rd = nil; }
    f->fd = -1;
    f->in_len = f->out_len = 0;
    f->broken = 0;
    f->epoch++;
    if (f->layer) feed_clear(f);
    held_drop(&f->showing);
    f->has_showing = 0;
    for (uint32_t i = 0; i < f->n_retired; i++) held_drop(&f->retired[i]);
    f->n_retired = 0;
    for (uint32_t k = 0; k < RING_MAX; k++) if (f->ring[k]) { CFRelease(f->ring[k]); f->ring[k] = NULL; }
    f->ring_slots = 0;
    f->ring_gen = 0;
    f->seen_gen = 0;
    f->withdrawn_gen = 0;
    f->reap_at = 0;
}

static void feed_fail(IshFeed *f) {
    if (f->phase == PHASE_BACKOFF || f->phase == PHASE_IDLE) return;
    f->fails++;
    feed_disconnect(f);
    f->phase = PHASE_BACKOFF;
    f->backoff_ms = f->backoff_ms < 100 ? 100 : (f->backoff_ms * 2 > 3000 ? 3000 : f->backoff_ms * 2);
    f->retry_at = ish_now() + f->backoff_ms / 1000.0;
    feed_schedule(f);
}

// --- Mach ring fetch (runs on g_fetch_q, never the main thread). ---

static CFDictionaryRef ish_ycbcr_tags(uint32_t p3) {
    static CFDictionaryRef tags[2];
    if (tags[p3]) return tags[p3];
    const void *keys[3] = { kCVImageBufferColorPrimariesKey, kCVImageBufferTransferFunctionKey, kCVImageBufferYCbCrMatrixKey };
    const void *vals[3] = { p3 ? kCVImageBufferColorPrimaries_P3_D65 : kCVImageBufferColorPrimaries_ITU_R_709_2,
                            kCVImageBufferTransferFunction_ITU_R_709_2, kCVImageBufferYCbCrMatrix_ITU_R_709_2 };
    tags[p3] = CFDictionaryCreate(kCFAllocatorDefault, keys, vals, 3, &kCFTypeDictionaryKeyCallBacks, &kCFTypeDictionaryValueCallBacks);
    return tags[p3];
}

static CFPropertyListRef ish_rgb_space(uint32_t p3) {
    static CFPropertyListRef spaces[2];
    if (spaces[p3]) return spaces[p3];
    CGColorSpaceRef cs = CGColorSpaceCreateWithName(p3 ? kCGColorSpaceDisplayP3 : kCGColorSpaceSRGB);
    if (!cs) return NULL;
    spaces[p3] = CGColorSpaceCopyPropertyList(cs);
    CGColorSpaceRelease(cs);
    return spaces[p3];
}

// Accepts only the formats Core Animation shows directly, all of one size, and
// tags untagged surfaces once so they render with the right colours.
static int ish_check_surface(IOSurfaceRef s, uint32_t p3, size_t *w, size_t *h, OSType *fmt) {
    *w = IOSurfaceGetWidth(s);
    *h = IOSurfaceGetHeight(s);
    *fmt = IOSurfaceGetPixelFormat(s);
    if (*w == 0 || *h == 0 || *w > SIDE_MAX || *h > SIDE_MAX) return 0;
    size_t planes = IOSurfaceGetPlaneCount(s);
    if (*fmt == FMT_RGBA || *fmt == FMT_BGRA) {
        if (planes > 1) return 0;
        CFTypeRef have = IOSurfaceCopyValue(s, kIOSurfaceColorSpace);
        if (!have) have = IOSurfaceCopyValue(s, kIOSurfaceICCProfile);
        if (have) CFRelease(have);
        else if (ish_rgb_space(p3)) IOSurfaceSetValue(s, kIOSurfaceColorSpace, ish_rgb_space(p3));
        return 1;
    }
    if (*fmt == FMT_420V || *fmt == FMT_420F || *fmt == FMT_X420) {
        if (planes != 2) return 0;
        CFTypeRef have = IOSurfaceCopyValue(s, kCVImageBufferYCbCrMatrixKey);
        if (have) CFRelease(have);
        else if (ish_ycbcr_tags(p3)) IOSurfaceSetValues(s, ish_ycbcr_tags(p3));
        return 1;
    }
    return 0;
}

static void ish_forget_service(void) {
    if (g_svc_port != MACH_PORT_NULL) mach_port_deallocate(mach_task_self(), g_svc_port);
    g_svc_port = MACH_PORT_NULL;
    g_svc_name[0] = 0;
}

static mach_msg_return_t ish_send_request(mach_port_t reply, const uint8_t token[16]) {
    struct { mach_msg_header_t header; uint8_t token[16]; } req;
    memset(&req, 0, sizeof req);
    req.header.msgh_bits = MACH_MSGH_BITS(MACH_MSG_TYPE_COPY_SEND, MACH_MSG_TYPE_MAKE_SEND_ONCE);
    req.header.msgh_size = (mach_msg_size_t)sizeof req;
    req.header.msgh_remote_port = g_svc_port;
    req.header.msgh_local_port = reply;
    req.header.msgh_id = MSG_REQUEST;
    memcpy(req.token, token, 16);
    return mach_msg(&req.header, MACH_SEND_MSG | MACH_SEND_TIMEOUT, (mach_msg_size_t)sizeof req, 0, MACH_PORT_NULL, 2000, MACH_PORT_NULL);
}

static int ish_fetch_ring(IshFetch *job) {
    int cached = g_svc_port != MACH_PORT_NULL && strcmp(g_svc_name, job->service) == 0;
    if (!cached) {
        ish_forget_service();
        if (bootstrap_look_up(bootstrap_port, job->service, &g_svc_port) != KERN_SUCCESS || !MACH_PORT_VALID(g_svc_port)) {
            g_svc_port = MACH_PORT_NULL;
            return FETCH_LOOKUP;
        }
        strlcpy(g_svc_name, job->service, sizeof g_svc_name);
    }
    mach_port_t reply = MACH_PORT_NULL;
    if (mach_port_allocate(mach_task_self(), MACH_PORT_RIGHT_RECEIVE, &reply) != KERN_SUCCESS) return FETCH_IO;
    int rc = FETCH_OK;
    mach_msg_return_t mr = ish_send_request(reply, job->token);
    if (mr == MACH_SEND_INVALID_DEST && cached) {
        ish_forget_service();
        if (bootstrap_look_up(bootstrap_port, job->service, &g_svc_port) != KERN_SUCCESS || !MACH_PORT_VALID(g_svc_port)) {
            g_svc_port = MACH_PORT_NULL;
            rc = FETCH_LOOKUP;
            goto done;
        }
        strlcpy(g_svc_name, job->service, sizeof g_svc_name);
        mr = ish_send_request(reply, job->token);
    }
    if (mr != MACH_MSG_SUCCESS) {
        if (mr == MACH_SEND_INVALID_DEST) ish_forget_service();
        rc = mr == MACH_SEND_TIMED_OUT ? FETCH_TIMEOUT : FETCH_IO;
        goto done;
    }
    struct {
        mach_msg_header_t header;
        mach_msg_body_t body;
        mach_msg_port_descriptor_t ports[RING_MAX];
        mach_msg_trailer_t trailer;
        uint8_t spare[64];
    } msg;
    memset(&msg, 0, sizeof msg);
    mr = mach_msg(&msg.header, MACH_RCV_MSG | MACH_RCV_TIMEOUT, 0, (mach_msg_size_t)sizeof msg, reply, 2000, MACH_PORT_NULL);
    if (mr != MACH_MSG_SUCCESS) { rc = mr == MACH_RCV_TIMED_OUT ? FETCH_TIMEOUT : FETCH_IO; goto done; }
    int complex = (msg.header.msgh_bits & MACH_MSGH_BITS_COMPLEX) != 0;
    size_t head = sizeof(mach_msg_header_t) + sizeof(mach_msg_body_t);
    if (msg.header.msgh_id == MSG_REFUSED) rc = FETCH_REFUSED;
    else if (msg.header.msgh_id != MSG_REPLY || !complex || msg.body.msgh_descriptor_count != job->slots ||
             msg.header.msgh_size != head + job->slots * sizeof(mach_msg_port_descriptor_t)) rc = FETCH_BAD;
    for (uint32_t i = 0; rc == FETCH_OK && i < job->slots; i++) {
        mach_msg_port_descriptor_t d = msg.ports[i];
        if (d.type != MACH_MSG_PORT_DESCRIPTOR || d.disposition != MACH_MSG_TYPE_PORT_SEND || !MACH_PORT_VALID(d.name)) rc = FETCH_BAD;
    }
    size_t w0 = 0, h0 = 0;
    OSType f0 = 0;
    for (uint32_t i = 0; rc == FETCH_OK && i < job->slots; i++) {
        job->refs[i] = IOSurfaceLookupFromMachPort(msg.ports[i].name);
        size_t w, h;
        OSType fmt;
        if (!job->refs[i] || !ish_check_surface(job->refs[i], job->p3, &w, &h, &fmt)) rc = FETCH_BAD;
        else if (i == 0) { w0 = w; h0 = h; f0 = fmt; }
        else if (w != w0 || h != h0 || fmt != f0) rc = FETCH_BAD;
    }
    if (complex || msg.header.msgh_remote_port != MACH_PORT_NULL) mach_msg_destroy(&msg.header);
    if (rc != FETCH_OK) {
        for (uint32_t i = 0; i < RING_MAX; i++) if (job->refs[i]) { CFRelease(job->refs[i]); job->refs[i] = NULL; }
    }
done:
    mach_port_mod_refs(mach_task_self(), reply, MACH_PORT_RIGHT_RECEIVE, -1);
    return rc;
}

// --- Wire lines. ---

static NSDictionary *ish_dict(id v) { return [v isKindOfClass:NSDictionary.class] ? v : nil; }
static int ish_u64(NSDictionary *d, NSString *k, uint64_t *out) {
    id v = d[k];
    if (![v isKindOfClass:NSNumber.class] || [v doubleValue] < 0) return 0;
    *out = [v unsignedLongLongValue];
    return 1;
}

static int ish_hex16(NSString *s, uint8_t out[16]) {
    if (![s isKindOfClass:NSString.class] || s.length != 32) return 0;
    for (NSUInteger i = 0; i < 32; i++) {
        unichar c = [s characterAtIndex:i];
        int v = c >= '0' && c <= '9' ? c - '0' : c >= 'a' && c <= 'f' ? c - 'a' + 10 : c >= 'A' && c <= 'F' ? c - 'A' + 10 : -1;
        if (v < 0) return 0;
        out[i / 2] = (uint8_t)(i % 2 ? (out[i / 2] | v) : v << 4);
    }
    return 1;
}

static int ish_is_p3(id cs, uint32_t fallback) {
    if (![cs isKindOfClass:NSString.class]) return (int)fallback;
    return [cs isEqualToString:@"p3"] || [cs isEqualToString:@"display-p3"] || [cs isEqualToString:@"display_p3"];
}

static void feed_ring_done(IshFeed *f, uint64_t epoch, uint64_t gen, IshFetch job, int rc) {
    if (f->epoch != epoch || f->fd < 0 || gen <= f->ring_gen) {
        for (uint32_t i = 0; i < RING_MAX; i++) if (job.refs[i]) CFRelease(job.refs[i]);
        return;
    }
    if (rc == FETCH_REFUSED) {
        // A resize replaced the ring before we fetched it: keep the picture
        // and wait (a little) for the ring that replaced it.
        f->refused++;
        f->withdrawn_gen = gen;
        f->withdrawn_at = ish_now();
        feed_schedule(f);
        return;
    }
    if (rc != FETCH_OK) { feed_fail(f); return; }
    for (uint32_t k = 0; k < RING_MAX; k++) {
        if (f->ring[k]) CFRelease(f->ring[k]);
        f->ring[k] = job.refs[k];
    }
    f->ring_gen = gen;
    f->ring_slots = job.slots;
    f->withdrawn_gen = 0;
    f->rings++;
    feed_schedule(f);
}

static void feed_ring(IshFeed *f, NSDictionary *r) {
    uint64_t gen, w, h, slots;
    IshFetch job;
    memset(&job, 0, sizeof job);
    if (!ish_u64(r, @"generation", &gen) || !ish_u64(r, @"width", &w) || !ish_u64(r, @"height", &h) || !ish_u64(r, @"slots", &slots)) return;
    if (w == 0 || h == 0 || w > SIDE_MAX || h > SIDE_MAX || slots == 0 || slots > RING_MAX || gen <= f->seen_gen) return;
    if (!ish_hex16(r[@"token"], job.token)) return;
    f->seen_gen = gen;
    strlcpy(job.service, f->service, sizeof job.service);
    job.slots = (uint32_t)slots;
    job.p3 = (uint32_t)ish_is_p3(r[@"color_space"], f->p3);
    uint64_t epoch = f->epoch;
    dispatch_async(g_fetch_q, ^{
        IshFetch done = job;
        int rc = ish_fetch_ring(&done);
        dispatch_async(g_feed_q, ^{ feed_ring_done(f, epoch, gen, done, rc); });
    });
}

static void feed_frame(IshFeed *f, NSDictionary *fr) {
    uint64_t gen, slot;
    if (!ish_u64(fr, @"generation", &gen) || !ish_u64(fr, @"slot", &slot) || slot >= RING_MAX) return;
    f->rx++;
    uint32_t s = (uint32_t)slot;
    if (f->has_showing && f->showing.gen == gen && f->showing.slot == s) return;
    if (f->has_staged && f->staged.gen == gen && f->staged.slot == s) return;
    if (f->slot != 2 && [fr[@"covered"] isEqual:@YES]) { feed_clear(f); feed_release_line(f, gen, s); return; }
    if (f->covered || gen != f->ring_gen || s >= f->ring_slots || !f->ring[s]) { feed_release_line(f, gen, s); return; }
    if (f->has_staged) { feed_release_line(f, f->staged.gen, f->staged.slot); held_drop(&f->staged); }
    f->staged = (IshHeld){ (IOSurfaceRef)CFRetain(f->ring[s]), gen, s, 0 };
    f->has_staged = 1;
}

static void feed_present(IshFeed *f) {
    if (!f->has_staged || f->fd < 0) return;
    if (f->n_retired >= RETIRED_MAX) { feed_fail(f); return; }
    IshHeld next = f->staged;
    f->staged = (IshHeld){ 0 };
    f->has_staged = 0;
    uint64_t seq = feed_show(f, next.ref);
    if (__builtin_expect(atomic_load_explicit(&g_trace_on, memory_order_relaxed), 0)) {
        if (f->layer && f->slot <= FEED_MAX && !atomic_load_explicit(&g_video_hidden[f->slot], memory_order_relaxed))
            ish_trace_push(ISH_TRACE_VIDEO, f->slot);
    }
    feed_retire_showing(f, seq);
    f->showing = next;
    f->has_showing = 1;
    f->shown++;
    ish_tx_done(seq);
}

static void feed_line(IshFeed *f, const uint8_t *p, size_t n) {
    while (n > 0 && (p[n - 1] == '\r' || p[n - 1] == ' ')) n--;
    if (n == 0) return;
    NSData *data = [NSData dataWithBytesNoCopy:(void *)p length:n freeWhenDone:NO];
    NSDictionary *o = ish_dict([NSJSONSerialization JSONObjectWithData:data options:0 error:nil]);
    if (f->phase == PHASE_REPLY) {
        NSDictionary *res = ish_dict(o[@"result"]);
        id transport = res[@"transport"], service = res[@"service"];
        if (!res || ![transport isEqual:@"iosurface-mach"] || ![service isKindOfClass:NSString.class] ||
            [service length] == 0 || [service lengthOfBytesUsingEncoding:NSUTF8StringEncoding] >= sizeof f->service) {
            feed_fail(f);
            return;
        }
        strlcpy(f->service, [service UTF8String], sizeof f->service);
        f->p3 = (uint32_t)ish_is_p3(res[@"color_space"], 0);
        f->phase = PHASE_STREAM;
        f->backoff_ms = 0;
        return;
    }
    NSDictionary *x;
    if ((x = ish_dict(o[@"frame"]))) feed_frame(f, x);
    else if ((x = ish_dict(o[@"ring"]))) feed_ring(f, x);
    else if (o[@"end"]) feed_fail(f);
}

static void feed_readable(IshFeed *f) {
    for (int reads = 0; reads < 16 && f->fd >= 0; reads++) {
        ssize_t n = read(f->fd, f->in + f->in_len, INBOX_CAP - f->in_len);
        if (n == 0) { feed_fail(f); return; }
        if (n < 0) {
            if (errno == EINTR) continue;
            if (errno == EAGAIN) break;
            feed_fail(f);
            return;
        }
        f->in_len += (size_t)n;
        size_t at = 0;
        for (;;) {
            uint8_t *nl = memchr(f->in + at, '\n', f->in_len - at);
            if (!nl) break;
            size_t len = (size_t)(nl - (f->in + at));
            if (len > SHARED_LINE_MAX) { feed_fail(f); return; }
            @autoreleasepool { feed_line(f, f->in + at, len); }
            if (f->fd < 0) return;
            at += len + 1;
        }
        memmove(f->in, f->in + at, f->in_len - at);
        f->in_len -= at;
        if (f->in_len > SHARED_LINE_MAX) { feed_fail(f); return; }
    }
    feed_present(f);
    feed_flush(f);
    feed_schedule(f);
}

static void feed_connect(IshFeed *f) {
    f->phase = PHASE_REPLY;
    f->epoch++;
    struct sockaddr_un addr = { .sun_family = AF_UNIX };
    int fd = strlen(f->socket) < sizeof addr.sun_path ? socket(AF_UNIX, SOCK_STREAM, 0) : -1;
    if (fd >= 0) {
        int one = 1;
        strlcpy(addr.sun_path, f->socket, sizeof addr.sun_path);
        fcntl(fd, F_SETFD, FD_CLOEXEC);
        fcntl(fd, F_SETFL, fcntl(fd, F_GETFL) | O_NONBLOCK);
        setsockopt(fd, SOL_SOCKET, SO_NOSIGPIPE, &one, sizeof one);
        if (connect(fd, (struct sockaddr *)&addr, sizeof addr) != 0 && errno != EINPROGRESS) { close(fd); fd = -1; }
    }
    if (fd < 0) { feed_fail(f); return; }
    f->fd = fd;
    f->rd = dispatch_source_create(DISPATCH_SOURCE_TYPE_READ, (uintptr_t)fd, 0, g_feed_q);
    __weak IshFeed *weak = f;
    dispatch_source_set_event_handler(f->rd, ^{ IshFeed *s = weak; if (s && s->fd == fd) feed_readable(s); });
    dispatch_source_set_cancel_handler(f->rd, ^{ close(fd); });
    dispatch_resume(f->rd);
    feed_queue(f, f->request, strlen(f->request));
    feed_flush(f);
}

static void feed_tick(IshFeed *f) {
    double now = ish_now();
    if (f->phase == PHASE_BACKOFF && now >= f->retry_at) feed_connect(f);
    if (f->fd >= 0 && f->withdrawn_gen && now >= f->withdrawn_at + 2.0) feed_fail(f);
    if (f->fd >= 0 && f->n_retired && f->reap_at && now >= f->reap_at) feed_reap(f);
    if (f->fd >= 0 && f->out_len) feed_flush(f);
    feed_schedule(f);
}

static void feed_schedule(IshFeed *f) {
    if (!f->timer) return;
    double at = 0;
    if (f->phase == PHASE_BACKOFF) at = f->retry_at;
    if (f->fd >= 0 && f->withdrawn_gen) at = at == 0 ? f->withdrawn_at + 2.0 : fmin(at, f->withdrawn_at + 2.0);
    if (f->fd >= 0 && f->n_retired && f->reap_at) at = at == 0 ? f->reap_at : fmin(at, f->reap_at);
    if (f->fd >= 0 && f->out_len) at = at == 0 ? ish_now() + 0.01 : fmin(at, ish_now() + 0.01);
    dispatch_time_t when = at == 0 ? DISPATCH_TIME_FOREVER : dispatch_time(DISPATCH_TIME_NOW, (int64_t)(fmax(at - ish_now(), 0) * 1e9));
    dispatch_source_set_timer(f->timer, when, DISPATCH_TIME_FOREVER, 1 * NSEC_PER_MSEC);
}

static void feed_close(IshFeed *f) {
    feed_disconnect(f);
    f->phase = PHASE_IDLE;
    if (f->timer) { dispatch_source_cancel(f->timer); f->timer = nil; }
    f->layer = nil;
    for (int i = 0; i < FEED_MAX; i++) if (g_feeds[i] == f) g_feeds[i] = nil;
}
// --- Exports for isocast_ui.MacSurfaces. ---
// The window's loop makes these calls after every turn with no autorelease pool
// of its own, so whatever one of them autoreleases has to go before it returns.

uint32_t ish_attach(uint64_t host, const uint8_t *fonts, size_t fonts_len) {
    if (g_view) return 1;
    NSWindow *w = (__bridge NSWindow *)blood_mac_nswindow(host);
    if (!w) return 0;
    NSView *cv = w.contentView;
    g_view = [[IshView alloc] initWithFrame:cv.bounds];
    g_view.autoresizingMask = NSViewWidthSizable | NSViewHeightSizable;
    g_root = [CALayer layer];
    g_root.backgroundColor = ish_rgb(0x0b0b0c, 1);
    g_view.layer = g_root;
    g_view.wantsLayer = YES;
    NSView *chrome = nil;
    for (NSView *v in cv.subviews) if ([v.layer isKindOfClass:CAMetalLayer.class]) chrome = v;
    [cv addSubview:g_view positioned:chrome ? NSWindowBelow : NSWindowAbove relativeTo:chrome];
    g_slots = [NSMutableDictionary dictionary];
    for (int i = 0; i < AGM_ROWS; i++) for (int k = 0; k < 4; k++) g_rows[i][k] = -120.0f;
    if (fonts_len > 0 && fonts_len < 1024) {
        NSString *dir = [[NSString alloc] initWithBytes:fonts length:fonts_len encoding:NSUTF8StringEncoding];
        NSURL *url = dir ? [NSURL fileURLWithPath:[dir stringByAppendingPathComponent:@"MonaSans-Medium.ttf"]] : nil;
        CFArrayRef descs = url ? CTFontManagerCreateFontDescriptorsFromURL((__bridge CFURLRef)url) : NULL;
        if (descs && CFArrayGetCount(descs) > 0) {
            CTFontDescriptorRef even = CTFontDescriptorCreateCopyWithFeature(CFArrayGetValueAtIndex(descs, 0), (__bridge CFNumberRef)@(kNumberSpacingType), (__bridge CFNumberRef)@(kMonospacedNumbersSelector));
            g_digits = CTFontCreateWithFontDescriptor(even, 11, NULL);
            CFRelease(even);
        }
        if (descs) CFRelease(descs);
    }
    if (!g_digits) g_digits = (CTFontRef)CFBridgingRetain([NSFont monospacedDigitSystemFontOfSize:11 weight:NSFontWeightMedium]);
    ish_make_surfaces();
    g_ticker = [IshTicker new];
    g_link = [g_view displayLinkWithTarget:g_ticker selector:@selector(tick:)];
    g_link.paused = YES;
    [g_link addToRunLoop:NSRunLoop.mainRunLoop forMode:NSRunLoopCommonModes];
    return 1;
}

void ish_detach(void) {
    if (g_feed_q) {
        dispatch_sync(g_feed_q, ^{
            for (int i = 0; i < FEED_MAX; i++) if (g_feeds[i]) feed_close(g_feeds[i]);
            memset(g_slot_covered, 0, sizeof g_slot_covered);
        });
    } else {
        memset(g_slot_covered, 0, sizeof g_slot_covered);
    }
    memset(g_main_active, 0, sizeof g_main_active);
    memset(g_main_cover, 0, sizeof g_main_cover);
    memset(g_main_sock, 0, sizeof g_main_sock);
    memset(g_main_req, 0, sizeof g_main_req);
    for (uint32_t i = 0; i <= FEED_MAX; i++) atomic_store_explicit(&g_video_hidden[i], 1u, memory_order_relaxed);
    [g_link invalidate];
    g_link = nil;
    g_ticker = nil;
    if (g_fetch_q) dispatch_async(g_fetch_q, ^{ ish_forget_service(); });
    [g_view removeFromSuperview];
    g_view = nil;
    g_root = nil;
    g_slots = nil;
    g_meter_path[0] = 0;
    ish_unmap_meters();
    atomic_store_explicit(&g_trace_on, 0u, memory_order_release);
    os_unfair_lock_lock(&g_trace_lock);
    free(g_trace_buf);
    g_trace_buf = NULL;
    g_trace_head = g_trace_len = g_trace_dropped = 0;
    os_unfair_lock_unlock(&g_trace_lock);
    if (g_digits) CFRelease(g_digits);
    g_digits = NULL;
}

uint32_t ish_meter_source(const uint8_t *name, size_t len) {
    ish_unmap_meters();
    g_synth = len == 0;
    g_meter_path[0] = 0;
    if (!len) return 1;
    if (len >= sizeof g_meter_path || name[0] != '/' || memchr(name, 0, len)) return 0;
    memcpy(g_meter_path, name, len);
    g_meter_path[len] = 0;
    g_meter_check = ish_now() + 0.1;
    return ish_open_meters();
}

void ish_video(uint32_t slot, uint32_t picture) {
    @autoreleasepool {
        if (slot <= FEED_MAX) {
            if (g_main_active[slot]) return;
        } else if (g_feed_q) {
            __block BOOL has_feed = NO;
            dispatch_sync(g_feed_q, ^{ has_feed = feed_for(slot) != nil; });
            if (has_feed) return;
        }
        IshSlot *s = ish_slot(slot, KIND_VIDEO);
        if (!s || s.row == picture) return;
        s.row = picture;
        id surface = picture >= 1 && picture <= g_surfaces.count ? g_surfaces[picture - 1] : nil;
        [CATransaction begin];
        [CATransaction setDisableActions:YES];
        s.layer.contents = surface == [NSNull null] ? nil : surface;
        [CATransaction commit];
    }
}

// `look`: 1 muted, 2 daylight.
void ish_meter(uint32_t slot, uint32_t row, uint32_t look) {
    @autoreleasepool {
        IshSlot *s = ish_slot(slot, KIND_METER);
        if (!s) return;
        s.row = row;
        s.muted = look & 1;
        ish_theme(s, look >> 1 & 1, ISH_GROOVE);
    }
}

// `look`: 1 running, 2 daylight.
void ish_timer(uint32_t slot, uint32_t look, uint64_t base_ms, uint64_t since_ms) {
    @autoreleasepool {
        IshSlot *s = ish_slot(slot, KIND_TIMER);
        if (!s) return;
        ish_theme(s, look >> 1 & 1, ISH_BAR);
        g_timer_running = look & 1;
        g_timer_base_ms = base_ms;
        g_timer_since_ms = since_ms;
        g_timer_shown = UINT64_MAX;
        [CATransaction begin];
        [CATransaction setDisableActions:YES];
        ish_timer_text(s);
        [CATransaction commit];
    }
}

void ish_sync_begin(void) {
    @autoreleasepool {
        for (IshSlot *s in g_slots.allValues) s.seen = 0;
    }
}

void ish_place(uint32_t slot, float x, float y, float w, float h, float radius, uint32_t visible) {
    @autoreleasepool {
        IshSlot *s = g_slots[@(slot)];
        if (!s) return;
        s.seen = 1;
        s.visible = visible;
        // Grown to whole pixels, so nothing shows between a layer and the edge of its hole.
        CGFloat px = g_view.window.backingScaleFactor ?: 1, l = floor(x * px) / px, t = floor(y * px) / px;
        CGRect f = CGRectMake(l, t, ceil((x + w) * px) / px - l, ceil((y + h) * px) / px - t);
        [CATransaction begin];
        [CATransaction setDisableActions:YES];
        [CATransaction lock];
        BOOL resized = !CGSizeEqualToSize(s.layer.frame.size, f.size);
        s.size = CGSizeMake(w, h);
        s.frame = f;
        s.clippedOut = 0;
        if (s.clip) {
            s.clip.frame = f;
            s.layer.frame = CGRectMake(0, 0, f.size.width, f.size.height);
            s.clip.hidden = !visible;
        } else {
            s.layer.frame = f;
        }
        s.layer.bounds = CGRectMake(l - x, t - y, f.size.width, f.size.height);
        s.layer.cornerRadius = radius;
        s.layer.masksToBounds = radius > 0;
        s.layer.hidden = !visible;
        [CATransaction unlock];
        if (s.kind == KIND_TIMER && resized) { g_timer_shown = UINT64_MAX; ish_timer_text(s); }
        if (slot <= FEED_MAX) atomic_store_explicit(&g_video_hidden[slot], visible ? 0u : 1u, memory_order_relaxed);
        if (s.kind == KIND_METER && visible) ish_meter_layout(s, ish_now());
        [CATransaction commit];
    }
}

void ish_clip(uint32_t slot, float x, float y, float w, float h, uint32_t on) {
    @autoreleasepool {
        IshSlot *s = g_slots[@(slot)];
        if (!s || !s.clip) return;
        CGFloat px = g_view.window.backingScaleFactor ?: 1;
        [CATransaction begin];
        [CATransaction setDisableActions:YES];
        [CATransaction lock];
        if (!on) {
            s.clippedOut = 0;
            s.clip.frame = s.frame;
            s.layer.frame = CGRectMake(0, 0, s.frame.size.width, s.frame.size.height);
            s.clip.hidden = !s.visible;
        } else if (!(w > 0 && h > 0 && isfinite(x) && isfinite(y) && isfinite(w) && isfinite(h))) {
            s.clippedOut = 1;
            s.clip.hidden = YES;
        } else {
            CGFloat cl = floor(x * px) / px, ct = floor(y * px) / px;
            CGRect c = CGRectMake(cl, ct, ceil((x + w) * px) / px - cl, ceil((y + h) * px) / px - ct);
            CGRect inter = CGRectIntersection(s.frame, c);
            if (CGRectIsEmpty(inter)) {
                s.clippedOut = 1;
                s.clip.hidden = YES;
            } else {
                s.clippedOut = 0;
                s.clip.frame = inter;
                s.layer.frame = CGRectMake(s.frame.origin.x - inter.origin.x, s.frame.origin.y - inter.origin.y,
                                           s.frame.size.width, s.frame.size.height);
                s.clip.hidden = !s.visible;
            }
        }
        [CATransaction unlock];
        [CATransaction commit];
    }
}

void ish_sync_end(void) {
    @autoreleasepool {
        [CATransaction begin];
        [CATransaction setDisableActions:YES];
        [CATransaction lock];
        for (NSNumber *key in g_slots) {
            IshSlot *s = g_slots[key];
            BOOL hide = !s.seen || !s.visible;
            s.layer.hidden = hide;
            if (s.clip) s.clip.hidden = hide || s.clippedOut;
            uint32_t id = key.unsignedIntValue;
            if (id <= FEED_MAX) atomic_store_explicit(&g_video_hidden[id], (hide || s.clippedOut) ? 1u : 0u, memory_order_relaxed);
        }
        [CATransaction unlock];
        [CATransaction commit];
        ish_update_link();
    }
}

uint64_t ish_ticks(void) { return g_ticks; }

void ish_trace_enable(uint32_t on) {
    os_unfair_lock_lock(&g_trace_lock);
    if (on) {
        if (!g_trace_buf) g_trace_buf = calloc(ISH_TRACE_CAP, sizeof(IshTraceEv));
        g_trace_head = g_trace_len = g_trace_dropped = 0;
        atomic_store_explicit(&g_trace_on, g_trace_buf ? 1u : 0u, memory_order_release);
    } else {
        atomic_store_explicit(&g_trace_on, 0u, memory_order_release);
        free(g_trace_buf);
        g_trace_buf = NULL;
        g_trace_head = g_trace_len = g_trace_dropped = 0;
    }
    os_unfair_lock_unlock(&g_trace_lock);
}

uint32_t ish_trace_drain(uint64_t *out, size_t out_len) {
    if (!out || out_len < 2) return 0u;
    size_t cap = out_len / 2;
    uint32_t n = 0;
    os_unfair_lock_lock(&g_trace_lock);
    if (g_trace_buf) {
        while (n < cap && g_trace_len > 0) {
            IshTraceEv ev = g_trace_buf[g_trace_head];
            g_trace_head = (g_trace_head + 1u) % ISH_TRACE_CAP;
            g_trace_len--;
            out[n * 2u] = ev.tag;
            out[n * 2u + 1u] = ev.t_ns;
            n++;
        }
        if (n < cap && g_trace_dropped > 0) {
            out[n * 2u] = (uint64_t)ISH_TRACE_DROPPED | ((uint64_t)g_trace_dropped << 8);
            out[n * 2u + 1u] = blood_ui_now_ns();
            g_trace_dropped = 0;
            n++;
        }
    }
    os_unfair_lock_unlock(&g_trace_lock);
    return n;
}

uint32_t ish_display_hz(void) {
    @autoreleasepool {
        NSScreen *sc = (g_view && g_view.window) ? g_view.window.screen : nil;
        if (!sc) sc = NSScreen.mainScreen;
        NSInteger fps = sc ? sc.maximumFramesPerSecond : 0;
        return fps > 0 ? (uint32_t)fps : 60u;
    }
}

// Shows the daemon's `shared_frames` stream in a video slot, sending
// `request` (one JSON-RPC line) on its own connection to `socket`. Calling
// it again with the same socket and request changes nothing, so it can run
// after every turn; anything else replaces the stream.
uint32_t ish_feed(uint32_t slot, const uint8_t *socket, size_t socket_len, const uint8_t *request, size_t request_len) {
    if (socket_len == 0 || socket_len >= PATH_MAX_LEN || request_len < 2 || request_len >= PATH_MAX_LEN) return 0;
    if (memchr(socket, 0, socket_len) || memchr(request, 0, request_len) || request[request_len - 1] != '\n') return 0;
    if (slot <= FEED_MAX && g_main_active[slot] &&
        strlen(g_main_sock[slot]) == socket_len && !memcmp(g_main_sock[slot], socket, socket_len) &&
        strlen(g_main_req[slot]) == request_len && !memcmp(g_main_req[slot], request, request_len)) return 1;
    ish_ensure_feed_q();
    if (slot > FEED_MAX) {
        __block uint32_t same = 0;
        dispatch_sync(g_feed_q, ^{
            IshFeed *f = feed_for(slot);
            if (f && strlen(f->socket) == socket_len && !memcmp(f->socket, socket, socket_len) &&
                strlen(f->request) == request_len && !memcmp(f->request, request, request_len)) same = 1;
        });
        if (same) return 1;
    }
    IshSlot *s = ish_slot(slot, KIND_VIDEO);
    if (!s) return 0;
    if (!g_fetch_q) g_fetch_q = dispatch_queue_create("isocast-ui.surfaces", DISPATCH_QUEUE_SERIAL);
    s.row = UINT32_MAX;
    CALayer *layer = s.layer;
    if (slot <= FEED_MAX) atomic_store_explicit(&g_video_hidden[slot], (layer.hidden || s.clippedOut) ? 1u : 0u, memory_order_relaxed);
    __block uint32_t ok = 0;
    dispatch_sync(g_feed_q, ^{
        IshFeed *f = feed_for(slot);
        uint32_t covered = f ? f->covered : (slot <= FEED_MAX ? g_slot_covered[slot] : 0u);
        if (f) feed_close(f);
        int free_at = -1;
        for (int i = 0; i < FEED_MAX && free_at < 0; i++) if (!g_feeds[i]) free_at = i;
        if (free_at < 0) return;
        f = [IshFeed new];
        f->slot = slot;
        f->layer = layer;
        f->fd = -1;
        f->covered = covered;
        f->reap_ms = REAP_MIN_MS;
        memcpy(f->socket, socket, socket_len);
        memcpy(f->request, request, request_len);
        f->timer = dispatch_source_create(DISPATCH_SOURCE_TYPE_TIMER, 0, 0, g_feed_q);
        __weak IshFeed *weak = f;
        dispatch_source_set_event_handler(f->timer, ^{ IshFeed *t = weak; if (t) feed_tick(t); });
        dispatch_source_set_timer(f->timer, DISPATCH_TIME_FOREVER, DISPATCH_TIME_FOREVER, 0);
        dispatch_resume(f->timer);
        g_feeds[free_at] = f;
        feed_connect(f);
        ok = 1;
    });
    if (slot <= FEED_MAX) {
        g_main_active[slot] = ok;
        if (ok) {
            memcpy(g_main_sock[slot], socket, socket_len);
            g_main_sock[slot][socket_len] = 0;
            memcpy(g_main_req[slot], request, request_len);
            g_main_req[slot][request_len] = 0;
        } else {
            g_main_sock[slot][0] = 0;
            g_main_req[slot][0] = 0;
        }
    }
    return ok;
}

void ish_feed_close(uint32_t slot) {
    if (slot <= FEED_MAX) {
        if (!g_main_active[slot]) return;
        g_main_active[slot] = 0;
        g_main_sock[slot][0] = 0;
        g_main_req[slot][0] = 0;
    }
    if (!g_feed_q) return;
    dispatch_sync(g_feed_q, ^{
        IshFeed *f = feed_for(slot);
        if (f) feed_close(f);
    });
}

// Cover clears the picture at once and turns every frame away unshown until
// it lifts. Persists per-slot state even before a feed opens, and runs
// synchronously on g_feed_q so no in-flight frame can race it.
void ish_feed_cover(uint32_t slot, uint32_t on) {
    uint32_t want = on ? 1u : 0u;
    if (slot <= FEED_MAX) {
        if (g_main_cover[slot] == want) return;
        g_main_cover[slot] = want;
    }
    if (!g_feed_q) {
        if (slot <= FEED_MAX) g_slot_covered[slot] = want;
        return;
    }
    dispatch_sync(g_feed_q, ^{
        if (slot <= FEED_MAX) g_slot_covered[slot] = want;
        IshFeed *f = feed_for(slot);
        if (!f || f->covered == want) return;
        f->covered = want;
        if (want) { feed_clear(f); feed_flush(f); feed_schedule(f); }
    });
}

// phase, frames received, shown, released, rings, refused, failures, slots
// held back, showing, covered, ring generation, backoff ms.
uint32_t ish_feed_stats(uint32_t slot, uint64_t *out, size_t n) {
    if (!g_feed_q || n < 12) return 0;
    __block uint32_t ok = 0;
    dispatch_sync(g_feed_q, ^{
        IshFeed *f = feed_for(slot);
        if (!f) return;
        uint64_t v[12] = { f->phase, f->rx, f->shown, f->released, f->rings, f->refused, f->fails, f->n_retired,
                           f->has_showing, f->covered, f->ring_gen, f->backoff_ms };
        memcpy(out, v, sizeof v);
        ok = 1;
    });
    return ok;
}