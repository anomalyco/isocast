// Minimal AppKit + CALayer + kqueue host shim for isocast-projector.
// Zero Metal, zero CAMetalLayer, zero private SPI, 100% public macOS 14+ APIs.
#if !__has_feature(objc_arc)
#error "host_mac.m requires -fobjc-arc"
#endif

#include "projector_mac.h"

#import <AppKit/AppKit.h>
#import <ColorSync/ColorSync.h>
#import <CoreFoundation/CoreFoundation.h>
#import <CoreGraphics/CoreGraphics.h>
#import <QuartzCore/QuartzCore.h>
#include <errno.h>
#include <fcntl.h>
#include <limits.h>
#include <mach/mach_time.h>
#include <math.h>
#include <signal.h>
#include <stdlib.h>
#include <string.h>
#include <sys/event.h>
#include <sys/socket.h>
#include <sys/un.h>
#include <unistd.h>

typedef struct {
    uint64_t kind, a, b, c;
} HostEv;

typedef struct {
    int32_t fd;
    bool want_r;
    bool want_w;
} WatchedFd;

typedef struct {
    double fx, fy, fw, fh;
    double aspect;
    uint32_t flags;
    uint32_t tally;
    uint32_t last_handle;
    double tag_w;
    CGRect hit_rect; // top-left origin in contentView points
    uint32_t pic_px_w;
    uint32_t pic_px_h;
    CALayer *video;
    CALayer *safe5;
    CALayer *safe10;
    CALayer *border;
    CATextLayer *tag;
    CATextLayer *name;
    CATextLayer *msg;
    NSString *tag_text;
    NSString *name_text;
    NSString *msg_text;
} TileNode;

@class IsoProjWindow;
@class IsoProjView;
@class IsoProjDelegate;

static IsoProjWindow *g_win = nil;
static IsoProjView *g_view = nil;
static IsoProjDelegate *g_delegate = nil;
static CALayer *g_root = nil;
static TileNode g_tiles[ISOPROJ_MAX_TILES];
static bool g_multiview = false;
static bool g_inited = false;
static bool g_fs_transitioning = false;
static int g_pending_fs = -1; // -1 none, 0 exit, 1 enter
static CGDirectDisplayID g_pending_fs_display = 0;
static bool g_last_visible = true;
static bool g_seen_occlusion = false;

static bool g_tx_open = false;
static bool g_tx_has_surface = false;
static bool g_tx_has_clear = false;
static uint64_t g_tx_seq = 0;
static uint64_t g_committed_seq = 0;
static uint64_t g_flushed_seq = 0;
static CFRunLoopObserverRef g_flush_obs = NULL;

static int g_kq = -1;
static dispatch_source_t g_kq_src = nil;
static WatchedFd g_fds[ISOPROJ_MAX_FDS];
static uint32_t g_readable_mask = 0;
static uint32_t g_writable_mask = 0;

static HostEv g_evs[ISOPROJ_EV_CAP];
static uint32_t g_ev_head = 0;
static uint32_t g_ev_count = 0;
static bool g_in_wait = false;
static bool g_wake_posted = false;

static NSDictionary *g_no_actions = nil;
static NSFont *g_font_tag = nil;
static NSFont *g_font_tag_mono = nil;
static NSFont *g_font_name = nil;
static NSFont *g_font_msg = nil;
static CGColorRef g_col_bg = NULL;
static CGColorRef g_col_black = NULL;
static CGColorRef g_col_panel = NULL;
static CGColorRef g_col_line = NULL;
static CGColorRef g_col_pgm = NULL;
static CGColorRef g_col_pvw = NULL;
static CGColorRef g_col_ink = NULL;
static CGColorRef g_col_dim = NULL;
static CGColorRef g_col_muted = NULL;
static CGColorRef g_col_safe5 = NULL;
static CGColorRef g_col_safe10 = NULL;

static uint64_t g_tb_num = 0;
static uint64_t g_tb_den = 1;

uint64_t isoproj_now_ns(void) {
    if (g_tb_num == 0) {
        mach_timebase_info_data_t info = { 0, 0 };
        mach_timebase_info(&info);
        g_tb_num = info.numer ? info.numer : 1;
        g_tb_den = info.denom ? info.denom : 1;
    }
    __uint128_t t = (__uint128_t)mach_absolute_time() * g_tb_num;
    return (uint64_t)(t / g_tb_den);
}

static CGColorRef make_srgb(uint32_t hex, CGFloat alpha) {
    CGFloat r = ((hex >> 16) & 0xFFu) / 255.0;
    CGFloat g = ((hex >> 8) & 0xFFu) / 255.0;
    CGFloat b = (hex & 0xFFu) / 255.0;
    return CGColorCreateSRGB(r, g, b, alpha);
}

static void init_palette(void) {
    NSNull *null = [NSNull null];
    g_no_actions = @{
        @"contents": null, @"bounds": null, @"position": null, @"frame": null,
        @"hidden": null, @"opacity": null, @"backgroundColor": null,
        @"borderColor": null, @"borderWidth": null, @"contentsScale": null,
        @"contentsGravity": null, @"sublayers": null, @"string": null,
        @"foregroundColor": null, @"fontSize": null, @"font": null,
    };
    g_col_bg = make_srgb(0x0b0b0c, 1.0);
    g_col_black = make_srgb(0x000000, 1.0);
    g_col_panel = make_srgb(0x141414, 1.0);
    g_col_line = make_srgb(0x242424, 1.0);
    g_col_pgm = make_srgb(0xff4d43, 1.0);
    g_col_pvw = make_srgb(0x3dcb63, 1.0);
    g_col_ink = make_srgb(0xf5f5f5, 1.0);
    g_col_dim = make_srgb(0xbbbbbb, 1.0);
    g_col_muted = make_srgb(0x8a8a8f, 1.0);
    g_col_safe5 = make_srgb(0xffffff, 0.16);
    g_col_safe10 = make_srgb(0xffffff, 0.10);
}

static void ensure_fonts(void) {
    if (g_font_name) return;
    g_font_tag = [NSFont systemFontOfSize:10.5 weight:NSFontWeightSemibold];
    g_font_tag_mono = [NSFont monospacedDigitSystemFontOfSize:10.5 weight:NSFontWeightMedium];
    g_font_name = [NSFont systemFontOfSize:12.0 weight:NSFontWeightRegular];
    g_font_msg = [NSFont systemFontOfSize:12.0 weight:NSFontWeightRegular];
}

static void free_palette(void) {
    CGColorRef *cols[] = {
        &g_col_bg, &g_col_black, &g_col_panel, &g_col_line, &g_col_pgm,
        &g_col_pvw, &g_col_ink, &g_col_dim, &g_col_muted, &g_col_safe5, &g_col_safe10,
    };
    for (size_t i = 0; i < sizeof(cols) / sizeof(cols[0]); i++) {
        if (*cols[i]) { CGColorRelease(*cols[i]); *cols[i] = NULL; }
    }
    g_no_actions = nil;
    g_font_tag = nil;
    g_font_tag_mono = nil;
    g_font_name = nil;
    g_font_msg = nil;
}

static NSString *ns_from_bytes(const uint8_t *p, size_t n) {
    if (!p || n == 0) return @"";
    NSString *s = [[NSString alloc] initWithBytes:p length:n encoding:NSUTF8StringEncoding];
    return s ? s : @"";
}

static void wake_wait(void) {
    if (g_in_wait && !g_wake_posted) {
        g_wake_posted = true;
        CFRunLoopStop(CFRunLoopGetMain());
    }
}

static void push_ev(uint64_t kind, uint64_t a, uint64_t b, uint64_t c) {
    // Coalesce consecutive geometry or visibility events so drags never overflow.
    if (g_ev_count > 0 && (kind == ISOPROJ_EV_GEOMETRY || kind == ISOPROJ_EV_VISIBILITY)) {
        uint32_t last = (g_ev_head + g_ev_count - 1u) % ISOPROJ_EV_CAP;
        if (g_evs[last].kind == kind) {
            if (kind == ISOPROJ_EV_GEOMETRY) {
                uint32_t old_flags = (uint32_t)(g_evs[last].c & 0xFFFFFFFFu);
                uint32_t new_flags = (uint32_t)(c & 0xFFFFFFFFu);
                uint32_t sticky = old_flags & (ISOPROJ_GEOM_MOVED | ISOPROJ_GEOM_RESIZED | ISOPROJ_GEOM_SCREEN);
                c = (c & ~0xFFFFFFFFuLL) | (uint64_t)(new_flags | sticky);
            }
            g_evs[last] = (HostEv){ kind, a, b, c };
            wake_wait();
            return;
        }
    }
    if (g_ev_count == ISOPROJ_EV_CAP) {
        if (kind == ISOPROJ_EV_QUIT) {
            uint32_t last = (g_ev_head + g_ev_count - 1u) % ISOPROJ_EV_CAP;
            g_evs[last] = (HostEv){ kind, a, b, c };
        }
        wake_wait();
        return;
    }
    uint32_t idx = (g_ev_head + g_ev_count) % ISOPROJ_EV_CAP;
    g_evs[idx] = (HostEv){ kind, a, b, c };
    g_ev_count++;
    wake_wait();
}

static void ensure_tx(void) {
    if (!g_tx_open) {
        [CATransaction begin];
        [CATransaction setDisableActions:YES];
        g_tx_open = true;
    }
}

uint64_t isoproj_tx_commit(uint32_t flush_now) {
    @autoreleasepool {
        if (!g_tx_open) {
            if (flush_now) {
                [CATransaction flush];
                if (g_tx_seq > g_flushed_seq) g_flushed_seq = g_tx_seq;
            }
            return g_tx_seq;
        }
        uint64_t seq = g_tx_seq;
        if (g_tx_has_surface) {
            seq = ++g_tx_seq;
            [CATransaction setCompletionBlock:^{
                if (seq > g_committed_seq) g_committed_seq = seq;
            }];
        }
        [CATransaction commit];
        g_tx_open = false;
        g_tx_has_surface = false;
        g_tx_has_clear = false;
        if (flush_now) {
            [CATransaction flush];
            if (seq > g_flushed_seq) g_flushed_seq = seq;
        }
        return seq;
    }
}

uint32_t isoproj_tx_pending(void) {
    return g_tx_open ? (g_tx_has_clear ? 2u : 1u) : 0u;
}

uint64_t isoproj_committed_seq(void) {
    return (g_committed_seq < g_flushed_seq) ? g_committed_seq : g_flushed_seq;
}

static void flush_observer_cb(CFRunLoopObserverRef obs, CFRunLoopActivity act, void *info) {
    (void)obs; (void)act; (void)info;
    if (g_tx_seq > g_flushed_seq) g_flushed_seq = g_tx_seq;
}

static CGDirectDisplayID screen_display_id(NSScreen *s) {
    if (!s) return 0;
    NSNumber *n = s.deviceDescription[@"NSScreenNumber"];
    return n ? (CGDirectDisplayID)n.unsignedIntValue : 0;
}

static NSString *display_uuid_string(CGDirectDisplayID did) {
    if (did == 0) return @"";
    CFUUIDRef uuid = CGDisplayCreateUUIDFromDisplayID(did);
    if (!uuid) return [NSString stringWithFormat:@"display-%u", (unsigned)did];
    CFUUIDBytes b = CFUUIDGetUUIDBytes(uuid);
    CFRelease(uuid);
    return [NSString stringWithFormat:
        @"%02X%02X%02X%02X-%02X%02X-%02X%02X-%02X%02X-%02X%02X%02X%02X%02X%02X",
        b.byte0, b.byte1, b.byte2, b.byte3, b.byte4, b.byte5, b.byte6, b.byte7,
        b.byte8, b.byte9, b.byte10, b.byte11, b.byte12, b.byte13, b.byte14, b.byte15];
}

static NSScreen *primary_screen(void) {
    NSArray<NSScreen *> *all = NSScreen.screens;
    CGDirectDisplayID main_id = CGMainDisplayID();
    for (NSScreen *s in all) {
        if (screen_display_id(s) == main_id) return s;
    }
    return all.firstObject;
}

static NSScreen *find_screen_by_id(CGDirectDisplayID did) {
    if (did == 0) return nil;
    for (NSScreen *s in NSScreen.screens) {
        if (screen_display_id(s) == did) return s;
    }
    return nil;
}

static NSScreen *find_screen(NSString *spec, bool strict_id) {
    NSArray<NSScreen *> *all = NSScreen.screens;
    if (all.count == 0) return nil;
    if (!spec || spec.length == 0 ||
        [spec caseInsensitiveCompare:@"main"] == NSOrderedSame) {
        return primary_screen();
    }
    NSScreen *found = nil;
    for (NSScreen *s in all) {
        CGDirectDisplayID did = screen_display_id(s);
        NSString *uuid = display_uuid_string(did);
        NSString *tag = [NSString stringWithFormat:@"display-%u", (unsigned)did];
        NSString *dec = [NSString stringWithFormat:@"%u", (unsigned)did];
        if ([uuid caseInsensitiveCompare:spec] == NSOrderedSame ||
            [tag caseInsensitiveCompare:spec] == NSOrderedSame ||
            [dec isEqualToString:spec]) {
            if (found) return nil; // ambiguous
            found = s;
        }
    }
    if (found || strict_id) return found;
    for (NSScreen *s in all) {
        if ([s.localizedName caseInsensitiveCompare:spec] == NSOrderedSame) return s;
    }
    const char *cs = spec.UTF8String;
    if (cs && cs[0] >= '0' && cs[0] <= '9') {
        char *end = NULL;
        unsigned long val = strtoul(cs, &end, 10);
        if (end && *end == '\0') {
            NSScreen *by_id = find_screen_by_id((CGDirectDisplayID)val);
            if (by_id) return by_id;
            if (val < all.count) return all[val];
        }
    }
    return nil;
}

static double snap_pt(double v, double scale) {
    return round(v * scale) / scale;
}

static double current_scale(void) {
    if (!g_win) return 1.0;
    NSScreen *s = [(NSWindow *)g_win screen];
    double sc = s ? s.backingScaleFactor : [(NSWindow *)g_win backingScaleFactor];
    return (sc > 0.5) ? sc : 1.0;
}

static CALayer *make_layer(void) {
    CALayer *l = [CALayer layer];
    l.actions = g_no_actions;
    return l;
}

static CATextLayer *make_text_layer(NSFont *font, CGFloat size, double scale) {
    CATextLayer *t = [CATextLayer layer];
    t.actions = g_no_actions;
    t.font = (__bridge CFTypeRef)font;
    t.fontSize = size;
    t.contentsScale = scale;
    t.truncationMode = kCATruncationEnd;
    t.allowsFontSubpixelQuantization = YES;
    return t;
}

static void relayout_tiles_locked(void) {
    if (!g_view || !g_root) return;
    NSRect vb = [(NSView *)g_view bounds];
    double W = vb.size.width;
    double H = vb.size.height;
    double scale = current_scale();
    g_root.contentsScale = scale;

    bool is_fs = g_win && (([(NSWindow *)g_win styleMask] & NSWindowStyleMaskFullScreen) != 0);
    double pad = g_multiview ? 12.0 : 0.0;
    double pad_top = (g_multiview && !is_fs) ? 4.0 : pad;
    double gap = g_multiview ? 6.0 : 0.0;
    double head_max = g_multiview ? (H < 420.0 ? 18.0 : 24.0) : 0.0;
    double grid_w = fmax(0.0, W - 2.0 * pad + gap);
    double grid_h = fmax(0.0, H - pad_top - pad + gap);
    double hairline = 1.0 / scale;

    for (uint32_t i = 0; i < ISOPROJ_MAX_TILES; i++) {
        TileNode *t = &g_tiles[i];
        bool vis = (t->flags & ISOPROJ_TILE_VISIBLE) != 0;
        if (!vis) {
            t->hit_rect = CGRectZero;
            t->pic_px_w = 0;
            t->pic_px_h = 0;
            if (t->video) t->video.hidden = YES;
            if (t->safe5) t->safe5.hidden = YES;
            if (t->safe10) t->safe10.hidden = YES;
            if (t->border) t->border.hidden = YES;
            if (t->tag) t->tag.hidden = YES;
            if (t->name) t->name.hidden = YES;
            if (t->msg) t->msg.hidden = YES;
            continue;
        }
        double bx = pad + t->fx * grid_w;
        double by = pad_top + t->fy * grid_h;
        double cw = fmax(0.0, t->fw * grid_w - gap);
        double ch = fmax(0.0, t->fh * grid_h - gap);
        t->hit_rect = CGRectMake(bx, by, cw, ch);

        double head = (t->flags & ISOPROJ_TILE_HEADER) ? head_max : 0.0;
        double room = fmax(0.0, ch - head);
        double aspect = (t->aspect > 0.01 && t->aspect < 100.0) ? t->aspect : (16.0 / 9.0);
        double pw = fmin(cw, room * aspect);
        double ph = (aspect > 0.0) ? (pw / aspect) : 0.0;
        double px = snap_pt(bx + (cw - pw) * 0.5, scale);
        double py = snap_pt(by + head + (room - ph) * 0.5, scale);
        pw = fmax(0.0, snap_pt(pw, scale));
        ph = fmax(0.0, snap_pt(ph, scale));

        t->pic_px_w = (uint32_t)fmax(16.0, round(pw * scale));
        t->pic_px_h = (uint32_t)fmax(16.0, round(ph * scale));

        CGRect pic_ca = CGRectMake(px, H - (py + ph), pw, ph);
        if (t->video) {
            t->video.hidden = NO;
            t->video.frame = pic_ca;
            t->video.contentsScale = scale;
        }
        bool guides = (t->flags & ISOPROJ_TILE_SAFE_GUIDES) != 0 && pw > 40.0 && ph > 40.0;
        if (t->safe5) {
            t->safe5.hidden = !guides;
            if (guides) {
                t->safe5.borderWidth = hairline;
                t->safe5.frame = CGRectInset(pic_ca, snap_pt(pw * 0.05, scale), snap_pt(ph * 0.05, scale));
            }
        }
        if (t->safe10) {
            t->safe10.hidden = !guides;
            if (guides) {
                t->safe10.borderWidth = hairline;
                t->safe10.frame = CGRectInset(pic_ca, snap_pt(pw * 0.10, scale), snap_pt(ph * 0.10, scale));
            }
        }
        if (t->border) {
            bool show_b = (t->tally != ISOPROJ_TALLY_NONE);
            t->border.hidden = !show_b;
            if (show_b) {
                t->border.frame = pic_ca;
                t->border.borderWidth = (t->tally >= ISOPROJ_TALLY_PREVIEW) ? 2.0 : hairline;
            }
        }
        if (head > 0.0 && (t->tag || t->name)) {
            double hy = py - head;
            double lh = 16.0;
            double ty_top = hy + (head - lh) * 0.5;
            double ca_y = snap_pt(H - (ty_top + lh), scale);
            double x0 = px + 2.0;
            double avail = fmax(0.0, pw - 4.0);
            double tw = (t->tag_text.length > 0) ? fmin(avail, ceil(t->tag_w) + 1.0) : 0.0;
            if (t->tag) {
                t->tag.hidden = (tw <= 0.0);
                t->tag.contentsScale = scale;
                t->tag.frame = CGRectMake(x0, ca_y - 1.0, tw, lh);
            }
            if (t->name) {
                double nx = (tw > 0.0) ? (x0 + tw + 7.0) : x0;
                double nw = fmax(0.0, x0 + avail - nx);
                t->name.hidden = (nw <= 2.0 || t->name_text.length == 0);
                t->name.contentsScale = scale;
                t->name.frame = CGRectMake(nx, ca_y, nw, lh);
            }
        } else {
            if (t->tag) t->tag.hidden = YES;
            if (t->name) t->name.hidden = YES;
        }
        if (t->msg) {
            bool show_m = (t->msg_text.length > 0) && pw > 24.0 && ph > 20.0;
            t->msg.hidden = !show_m;
            if (show_m) {
                double mw = fmax(16.0, pw - 24.0);
                NSRect mr = [t->msg_text boundingRectWithSize:NSMakeSize(mw, fmax(16.0, ph - 8.0)) options:NSStringDrawingUsesLineFragmentOrigin attributes:@{ NSFontAttributeName: g_font_msg }];
                double mh = fmin(ph - 8.0, fmax(16.0, ceil(mr.size.height) + 2.0));
                t->msg.contentsScale = scale;
                t->msg.frame = CGRectMake(px + 12.0, H - (py + (ph + mh) * 0.5), mw, mh);
            }
        }
    }
    if (g_win) [(NSWindow *)g_win invalidateCursorRectsForView:(NSView *)g_view];
}

static void emit_geometry(uint32_t extra_flags) {
    if (!g_win || !g_view) return;
    NSWindow *w = (NSWindow *)g_win;
    NSRect vb = [(NSView *)g_view bounds];
    uint32_t flags = extra_flags;
    if ((w.styleMask & NSWindowStyleMaskFullScreen) != 0) flags |= ISOPROJ_GEOM_FULLSCREEN;
    if (w.isMiniaturized) flags |= ISOPROJ_GEOM_MINIMIZED;
    if (w.inLiveResize) flags |= ISOPROJ_GEOM_LIVE;
    uint64_t sc = (uint64_t)llround(current_scale() * 1000.0);
    uint64_t wp = (uint64_t)fmax(0.0, llround(vb.size.width));
    uint64_t hp = (uint64_t)fmax(0.0, llround(vb.size.height));
    push_ev(ISOPROJ_EV_GEOMETRY, wp, hp, (sc << 32) | (uint64_t)flags);
}

static void emit_visibility(bool from_occlusion) {
    if (!g_win) return;
    NSWindow *w = (NSWindow *)g_win;
    if (from_occlusion) g_seen_occlusion = true;
    bool imm_away = w.isMiniaturized || NSApp.isHidden || !w.isVisible;
    bool occ_vis = !g_seen_occlusion || ((w.occlusionState & NSWindowOcclusionStateVisible) != 0);
    bool vis = !imm_away && occ_vis;
    if (vis != g_last_visible) {
        g_last_visible = vis;
        push_ev(ISOPROJ_EV_VISIBILITY, vis ? 1u : 0u, imm_away ? 1u : 0u, 0);
    }
}

static void center_on_screen(NSWindow *w, NSScreen *s, double cw, double ch) {
    NSRect vf = s.visibleFrame;
    double rw = fmin(cw, fmax(160.0, vf.size.width));
    double rh = fmin(ch, fmax(120.0, vf.size.height));
    NSRect cr = NSMakeRect(0, 0, rw, rh);
    NSRect fr = [w frameRectForContentRect:cr];
    if (fr.size.width > vf.size.width) fr.size.width = vf.size.width;
    if (fr.size.height > vf.size.height) fr.size.height = vf.size.height;
    fr.origin.x = floor(vf.origin.x + (vf.size.width - fr.size.width) * 0.5);
    fr.origin.y = floor(vf.origin.y + (vf.size.height - fr.size.height) * 0.5);
    [w setFrame:fr display:YES animate:NO];
}

static void finish_pending_fullscreen(void) {
    if (!g_win || g_fs_transitioning || g_pending_fs < 0) return;
    NSWindow *w = (NSWindow *)g_win;
    bool is_fs = (w.styleMask & NSWindowStyleMaskFullScreen) != 0;
    int want = g_pending_fs;
    CGDirectDisplayID want_did = g_pending_fs_display;
    if (want == 0) {
        g_pending_fs = -1;
        g_pending_fs_display = 0;
        if (is_fs) { g_fs_transitioning = true; [w toggleFullScreen:nil]; }
        return;
    }
    if (want_did != 0 && screen_display_id(w.screen) != want_did) {
        NSScreen *dst = find_screen_by_id(want_did);
        if (!dst) { g_pending_fs = -1; g_pending_fs_display = 0; return; }
        if (is_fs) { g_fs_transitioning = true; [w toggleFullScreen:nil]; return; }
        center_on_screen(w, dst, 960.0, 540.0);
    }
    g_pending_fs = -1;
    g_pending_fs_display = 0;
    if (!is_fs) { g_fs_transitioning = true; [w toggleFullScreen:nil]; }
}

@interface IsoProjWindow : NSWindow
@end
@implementation IsoProjWindow
- (BOOL)canBecomeKeyWindow { return YES; }
- (BOOL)canBecomeMainWindow { return YES; }
@end

@interface IsoProjView : NSView
@end
@implementation IsoProjView
- (BOOL)acceptsFirstResponder { return YES; }
- (BOOL)acceptsFirstMouse:(NSEvent *)event { (void)event; return YES; }
- (BOOL)isOpaque { return YES; }
- (BOOL)wantsUpdateLayer { return YES; }
- (void)updateLayer {}

- (void)resetCursorRects {
    if (!g_multiview) return;
    double H = self.bounds.size.height;
    NSCursor *hand = NSCursor.pointingHandCursor;
    for (uint32_t i = 0; i < ISOPROJ_MAX_TILES; i++) {
        TileNode *t = &g_tiles[i];
        if ((t->flags & (ISOPROJ_TILE_VISIBLE | ISOPROJ_TILE_CLICKABLE)) ==
            (ISOPROJ_TILE_VISIBLE | ISOPROJ_TILE_CLICKABLE)) {
            NSRect r = NSMakeRect(t->hit_rect.origin.x,
                                  H - (t->hit_rect.origin.y + t->hit_rect.size.height),
                                  t->hit_rect.size.width, t->hit_rect.size.height);
            [self addCursorRect:r cursor:hand];
        }
    }
}

- (void)mouseDown:(NSEvent *)event {
    NSPoint p = [self convertPoint:event.locationInWindow fromView:nil];
    CGPoint pt = CGPointMake(p.x, self.bounds.size.height - p.y);
    uint64_t clicks = (event.clickCount >= 2) ? 2u : 1u;
    for (uint32_t i = 0; i < ISOPROJ_MAX_TILES; i++) {
        TileNode *t = &g_tiles[i];
        if ((t->flags & ISOPROJ_TILE_VISIBLE) && CGRectContainsPoint(t->hit_rect, pt)) {
            push_ev(ISOPROJ_EV_CLICK, i, clicks, 0);
            return;
        }
    }
}

- (BOOL)handleKey:(NSEvent *)event {
    if (event.isARepeat) return (event.keyCode == 53); // swallow held Escape
    NSEventModifierFlags mods = event.modifierFlags & NSEventModifierFlagDeviceIndependentFlagsMask;
    NSString *ch = event.charactersIgnoringModifiers;
    if (ch.length == 1) {
        unichar u = [ch characterAtIndex:0];
        if ((mods == NSEventModifierFlagCommand || mods == NSEventModifierFlagControl) &&
            (u == 'w' || u == 'W')) {
            push_ev(ISOPROJ_EV_QUIT, 0, 0, 0);
            return YES;
        }
        if (mods == NSEventModifierFlagCommand && (u == 'q' || u == 'Q')) {
            push_ev(ISOPROJ_EV_QUIT, 0, 0, 0);
            return YES;
        }
        if (mods == 0) {
            if (u == 'f' || u == 'F') {
                push_ev(ISOPROJ_EV_KEY_FS, 1, 0, 0);
                return YES;
            }
            if (u >= '1' && u <= '9') {
                push_ev(ISOPROJ_EV_KEY_SCENE, (uint64_t)(u - '1'), 0, 0);
                return YES;
            }
        }
    }
    if (mods == 0 && event.keyCode == 53) {
        push_ev(ISOPROJ_EV_KEY_FS, 0, 0, 0);
        return YES;
    }
    return NO;
}

- (void)keyDown:(NSEvent *)event {
    if (![self handleKey:event]) [super keyDown:event];
}

- (BOOL)performKeyEquivalent:(NSEvent *)event {
    NSEventModifierFlags mods = event.modifierFlags & NSEventModifierFlagDeviceIndependentFlagsMask;
    if (mods == NSEventModifierFlagCommand || mods == NSEventModifierFlagControl) {
        if ([self handleKey:event]) return YES;
    }
    return [super performKeyEquivalent:event];
}
@end

@interface IsoProjDelegate : NSObject <NSApplicationDelegate, NSWindowDelegate>
@end
@implementation IsoProjDelegate
- (NSApplicationTerminateReply)applicationShouldTerminate:(NSApplication *)sender {
    (void)sender;
    push_ev(ISOPROJ_EV_QUIT, 0, 0, 0);
    return NSTerminateCancel;
}
- (BOOL)windowShouldClose:(NSWindow *)sender {
    (void)sender;
    push_ev(ISOPROJ_EV_QUIT, 0, 0, 0);
    return NO;
}
- (void)windowDidResize:(NSNotification *)n {
    (void)n;
    @autoreleasepool {
        [CATransaction begin];
        [CATransaction setDisableActions:YES];
        relayout_tiles_locked();
        [CATransaction commit];
        emit_geometry(ISOPROJ_GEOM_RESIZED);
    }
}
- (void)windowDidEndLiveResize:(NSNotification *)n {
    (void)n;
    emit_geometry(ISOPROJ_GEOM_RESIZED);
}
- (void)windowDidMove:(NSNotification *)n {
    (void)n;
    emit_geometry(ISOPROJ_GEOM_MOVED);
}
- (void)windowDidChangeScreen:(NSNotification *)n {
    (void)n;
    @autoreleasepool {
        [CATransaction begin];
        [CATransaction setDisableActions:YES];
        relayout_tiles_locked();
        [CATransaction commit];
        emit_geometry(ISOPROJ_GEOM_SCREEN | ISOPROJ_GEOM_RESIZED);
    }
}
- (void)windowDidChangeBackingProperties:(NSNotification *)n {
    [self windowDidChangeScreen:n];
}
- (void)windowDidChangeOcclusionState:(NSNotification *)n {
    (void)n;
    emit_visibility(true);
}
- (void)windowDidMiniaturize:(NSNotification *)n {
    (void)n;
    emit_visibility(false);
    emit_geometry(0);
}
- (void)windowDidDeminiaturize:(NSNotification *)n {
    (void)n;
    if (g_win && g_view) [g_win makeFirstResponder:g_view];
    emit_visibility(false);
    emit_geometry(ISOPROJ_GEOM_RESIZED);
}
- (void)applicationDidHide:(NSNotification *)n { (void)n; emit_visibility(false); }
- (void)applicationDidUnhide:(NSNotification *)n { (void)n; emit_visibility(false); }
- (void)applicationDidChangeScreenParameters:(NSNotification *)n {
    (void)n;
    push_ev(ISOPROJ_EV_DISPLAYS, 0, 0, 0);
}
- (void)windowWillEnterFullScreen:(NSNotification *)n { (void)n; g_fs_transitioning = true; }
- (void)windowWillExitFullScreen:(NSNotification *)n { (void)n; g_fs_transitioning = true; }
- (void)windowDidEnterFullScreen:(NSNotification *)n {
    (void)n;
    g_fs_transitioning = false;
    finish_pending_fullscreen();
    emit_geometry(ISOPROJ_GEOM_RESIZED);
}
- (void)windowDidExitFullScreen:(NSNotification *)n {
    (void)n;
    g_fs_transitioning = false;
    finish_pending_fullscreen();
    emit_geometry(ISOPROJ_GEOM_RESIZED);
}
- (void)windowDidFailToEnterFullScreen:(NSWindow *)w {
    (void)w;
    g_fs_transitioning = false;
    g_pending_fs = -1;
}
- (void)windowDidFailToExitFullScreen:(NSWindow *)w {
    (void)w;
    g_fs_transitioning = false;
    g_pending_fs = -1;
}
@end

static void install_menu(void) {
    NSMenu *bar = [[NSMenu alloc] init];
    NSMenuItem *app_item = [[NSMenuItem alloc] init];
    NSMenu *app_menu = [[NSMenu alloc] init];
    [app_menu addItemWithTitle:@"Hide Projector" action:@selector(hide:) keyEquivalent:@"h"];
    [app_menu addItem:[NSMenuItem separatorItem]];
    [app_menu addItemWithTitle:@"Quit Projector" action:@selector(terminate:) keyEquivalent:@"q"];
    app_item.submenu = app_menu;
    [bar addItem:app_item];

    NSMenuItem *win_item = [[NSMenuItem alloc] init];
    NSMenu *win_menu = [[NSMenu alloc] initWithTitle:@"Window"];
    [win_menu addItemWithTitle:@"Close" action:@selector(performClose:) keyEquivalent:@"w"];
    [win_menu addItemWithTitle:@"Minimize" action:@selector(performMiniaturize:) keyEquivalent:@"m"];
    NSMenuItem *fs_item = [win_menu addItemWithTitle:@"Toggle Full Screen" action:@selector(toggleFullScreen:) keyEquivalent:@"f"];
    fs_item.keyEquivalentModifierMask = NSEventModifierFlagControl | NSEventModifierFlagCommand;
    win_item.submenu = win_menu;
    [bar addItem:win_item];
    NSApp.mainMenu = bar;
}

static void drain_kq(void) {
    if (g_kq < 0) return;
    struct kevent64_s evs[32];
    for (;;) {
        // KEVENT_FLAG_IMMEDIATE avoids XNU's kevent(..., {0,0}) timeout path,
        // which charges +1 ri_interrupt_wkups on every empty poll.
        int n = kevent64(g_kq, NULL, 0, evs, 32, KEVENT_FLAG_IMMEDIATE, NULL);
        if (n < 0) {
            if (errno == EINTR) continue;
            break;
        }
        if (n == 0) break;
        for (int i = 0; i < n; i++) {
            if (evs[i].filter == EVFILT_SIGNAL) {
                int sig = (int)evs[i].ident;
                if (sig == SIGUSR1) push_ev(ISOPROJ_EV_STATS_SIG, 0, 0, 0);
                else push_ev(ISOPROJ_EV_QUIT, 0, 0, 0);
            } else {
                uint32_t tag = (uint32_t)(uintptr_t)evs[i].udata;
                if (tag >= ISOPROJ_MAX_FDS || g_fds[tag].fd < 0) continue;
                if (evs[i].filter == EVFILT_READ) g_readable_mask |= (1u << tag);
                else if (evs[i].filter == EVFILT_WRITE) g_writable_mask |= (1u << tag);
            }
        }
        if (n < 32) break;
    }
}

static bool init_kq(void) {
    for (uint32_t i = 0; i < ISOPROJ_MAX_FDS; i++) {
        g_fds[i] = (WatchedFd){ -1, false, false };
    }
    g_kq = kqueue();
    if (g_kq < 0) return false;
    fcntl(g_kq, F_SETFD, FD_CLOEXEC);

    signal(SIGPIPE, SIG_IGN);
    const int sigs[3] = { SIGTERM, SIGINT, SIGUSR1 };
    struct kevent64_s ch[3];
    for (int i = 0; i < 3; i++) {
        signal(sigs[i], SIG_IGN);
        EV_SET64(&ch[i], (uint64_t)sigs[i], EVFILT_SIGNAL, EV_ADD | EV_ENABLE, 0, 0, 0, 0, 0);
    }
    (void)kevent64(g_kq, ch, 3, NULL, 0, KEVENT_FLAG_IMMEDIATE, NULL);

    g_kq_src = dispatch_source_create(DISPATCH_SOURCE_TYPE_READ, (uintptr_t)g_kq, 0, dispatch_get_main_queue());
    if (!g_kq_src) { close(g_kq); g_kq = -1; return false; }
    int kq_fd = g_kq;
    dispatch_source_set_event_handler(g_kq_src, ^{
        drain_kq();
        if (g_readable_mask != 0 || g_writable_mask != 0 || g_ev_count > 0) wake_wait();
    });
    dispatch_source_set_cancel_handler(g_kq_src, ^{
        close(kq_fd);
    });
    dispatch_resume(g_kq_src);
    return true;
}

uint32_t isoproj_host_init(
    const uint8_t *title, size_t title_len,
    uint32_t width_pt, uint32_t height_pt,
    uint32_t always_on_top,
    uint32_t accessory,
    const uint8_t *display, size_t display_len)
{
    @autoreleasepool {
        if (g_inited) return 1;
        if (!init_kq()) return 0;
        init_palette();

        [NSApplication sharedApplication];
        [NSApp setActivationPolicy:accessory
            ? NSApplicationActivationPolicyAccessory
            : NSApplicationActivationPolicyRegular];
        g_delegate = [[IsoProjDelegate alloc] init];
        NSApp.delegate = g_delegate;
        if (!accessory) install_menu();
        [NSApp finishLaunching];

        NSWindowStyleMask mask = NSWindowStyleMaskTitled | NSWindowStyleMaskClosable |
                                 NSWindowStyleMaskMiniaturizable | NSWindowStyleMaskResizable;
        double cw = (width_pt >= 160) ? (double)width_pt : 960.0;
        double ch = (height_pt >= 90) ? (double)height_pt : 540.0;
        g_win = [[IsoProjWindow alloc] initWithContentRect:NSMakeRect(0, 0, cw, ch)
                                                 styleMask:mask
                                                   backing:NSBackingStoreBuffered
                                                     defer:NO];
        g_win.releasedWhenClosed = NO;
        g_win.restorable = NO;
        g_win.delegate = g_delegate;
        g_win.appearance = [NSAppearance appearanceNamed:NSAppearanceNameDarkAqua];
        g_win.titlebarAppearsTransparent = YES;
        g_win.titlebarSeparatorStyle = NSTitlebarSeparatorStyleNone;
        g_win.titleVisibility = NSWindowTitleVisible;
        g_win.backgroundColor = [NSColor colorWithSRGBRed:11.0/255.0 green:11.0/255.0 blue:12.0/255.0 alpha:1.0];
        g_win.opaque = YES;
        g_win.contentMinSize = NSMakeSize(160.0, 90.0);
        g_win.collectionBehavior = NSWindowCollectionBehaviorFullScreenPrimary |
                                   NSWindowCollectionBehaviorManaged;
        g_win.title = ns_from_bytes(title, title_len);
        if (always_on_top) g_win.level = NSFloatingWindowLevel;

        g_view = [[IsoProjView alloc] initWithFrame:NSMakeRect(0, 0, cw, ch)];
        g_root = make_layer();
        g_root.opaque = YES;
        g_root.backgroundColor = g_col_bg;
        // Assign layer before wantsLayer=YES for a true layer-hosting view.
        g_view.layer = g_root;
        g_view.wantsLayer = YES;
        g_win.contentView = g_view;
        [g_win makeFirstResponder:g_view];

        NSString *dspec = ns_from_bytes(display, display_len);
        NSScreen *scr = find_screen(dspec, false);
        if (!scr) scr = primary_screen();
        if (scr) center_on_screen(g_win, scr, cw, ch);
        g_root.contentsScale = current_scale();

        g_flush_obs = CFRunLoopObserverCreate(
            kCFAllocatorDefault, kCFRunLoopBeforeWaiting | kCFRunLoopExit,
            true, LONG_MAX, flush_observer_cb, NULL);
        if (g_flush_obs) {
            CFRunLoopAddObserver(CFRunLoopGetMain(), g_flush_obs, kCFRunLoopCommonModes);
        }

        [g_win makeKeyAndOrderFront:nil];
        [NSApp activate];
        g_inited = true;
        emit_geometry(ISOPROJ_GEOM_RESIZED);
        return 1;
    }
}

void isoproj_host_shutdown(void) {
    @autoreleasepool {
        if (!g_inited) {
            isoproj_surface_shutdown();
            return;
        }
        if (g_tx_open) { [CATransaction commit]; g_tx_open = false; }
        for (uint32_t i = 0; i < ISOPROJ_MAX_TILES; i++) {
            if (g_tiles[i].video) g_tiles[i].video.contents = nil;
            g_tiles[i] = (TileNode){ 0 };
        }
        if (g_flush_obs) {
            CFRunLoopRemoveObserver(CFRunLoopGetMain(), g_flush_obs, kCFRunLoopCommonModes);
            CFRelease(g_flush_obs);
            g_flush_obs = NULL;
        }
        if (g_win) {
            g_win.delegate = nil;
            [g_win orderOut:nil];
            [g_win close];
            g_win = nil;
        }
        g_view = nil;
        g_root = nil;
        if (g_kq_src) {
            dispatch_source_cancel(g_kq_src);
            g_kq_src = nil;
            g_kq = -1;
        }
        isoproj_surface_shutdown();
        free_palette();
        NSApp.delegate = nil;
        g_delegate = nil;
        g_inited = false;
    }
}

void isoproj_host_unwatch_fd(uint32_t tag) {
    if (tag >= ISOPROJ_MAX_FDS) return;
    WatchedFd *w = &g_fds[tag];
    if (g_kq >= 0 && w->fd >= 0) {
        struct kevent64_s ch[2];
        int n = 0;
        if (w->want_r) EV_SET64(&ch[n++], (uint64_t)w->fd, EVFILT_READ, EV_DELETE, 0, 0, 0, 0, 0);
        if (w->want_w) EV_SET64(&ch[n++], (uint64_t)w->fd, EVFILT_WRITE, EV_DELETE, 0, 0, 0, 0, 0);
        if (n > 0) (void)kevent64(g_kq, ch, n, NULL, 0, KEVENT_FLAG_IMMEDIATE, NULL);
    }
    *w = (WatchedFd){ -1, false, false };
    uint32_t bit = ~(1u << tag);
    g_readable_mask &= bit;
    g_writable_mask &= bit;
}

uint32_t isoproj_host_watch_fd(uint32_t tag, int32_t fd, uint32_t want_read, uint32_t want_write) {
    if (tag >= ISOPROJ_MAX_FDS || g_kq < 0 || fd < 0) return 0;
    WatchedFd *w = &g_fds[tag];
    if (w->fd != fd) {
        if (w->fd >= 0) isoproj_host_unwatch_fd(tag);
        int fl = fcntl(fd, F_GETFL, 0);
        if (fl >= 0 && (fl & O_NONBLOCK) == 0) fcntl(fd, F_SETFL, fl | O_NONBLOCK);
        int one = 1;
        (void)setsockopt(fd, SOL_SOCKET, SO_NOSIGPIPE, &one, sizeof(one));
        w->fd = fd;
    }
    bool nr = (want_read != 0);
    bool nw = (want_write != 0);
    struct kevent64_s ch[2];
    struct kevent64_s out[2];
    int n = 0;
    if (nr != w->want_r) {
        uint16_t flags = nr ? (EV_ADD | EV_ENABLE | EV_CLEAR | EV_RECEIPT) : (EV_DELETE | EV_RECEIPT);
        EV_SET64(&ch[n++], (uint64_t)fd, EVFILT_READ, flags, 0, 0, (uint64_t)tag, 0, 0);
    }
    if (nw != w->want_w) {
        uint16_t flags = nw ? (EV_ADD | EV_ENABLE | EV_CLEAR | EV_RECEIPT) : (EV_DELETE | EV_RECEIPT);
        EV_SET64(&ch[n++], (uint64_t)fd, EVFILT_WRITE, flags, 0, 0, (uint64_t)tag, 0, 0);
    }
    w->want_r = nr;
    w->want_w = nw;
    if (n > 0) {
        int r = kevent64(g_kq, ch, n, out, n, KEVENT_FLAG_IMMEDIATE, NULL);
        for (int i = 0; i < r; i++) {
            if ((out[i].flags & EV_ERROR) && out[i].data != 0) {
                if (out[i].filter == EVFILT_READ && nr) {
                    w->want_r = false;
                    // e.g. /dev/null on stdin: report readable once so caller sees EOF.
                    if (out[i].data == ENODEV) g_readable_mask |= (1u << tag);
                    else return 0;
                } else if (out[i].filter == EVFILT_WRITE && nw) {
                    w->want_w = false;
                    return 0;
                }
            } else if ((out[i].flags & EV_ERROR) == 0) {
                if (out[i].filter == EVFILT_READ) g_readable_mask |= (1u << (uint32_t)(uintptr_t)out[i].udata);
                else if (out[i].filter == EVFILT_WRITE) g_writable_mask |= (1u << (uint32_t)(uintptr_t)out[i].udata);
            }
        }
    }
    return 1;
}

static void set_feed_reads_enabled(bool enable) {
    if (g_kq < 0) return;
    struct kevent64_s ch[ISOPROJ_MAX_TILES];
    struct kevent64_s out[ISOPROJ_MAX_TILES];
    int n = 0;
    uint16_t flags = (uint16_t)((enable ? EV_ENABLE : EV_DISABLE) | EV_RECEIPT);
    for (uint32_t tag = 0; tag < ISOPROJ_MAX_TILES; tag++) {
        if (g_fds[tag].fd >= 0 && g_fds[tag].want_r) {
            EV_SET64(&ch[n++], (uint64_t)g_fds[tag].fd, EVFILT_READ, flags, 0, 0, (uint64_t)tag, 0, 0);
        }
    }
    if (n > 0) {
        (void)kevent64(g_kq, ch, n, out, n, KEVENT_FLAG_IMMEDIATE, NULL);
    }
}

uint32_t isoproj_screen_refresh_hz(void) {
    @autoreleasepool {
        NSScreen *s = g_win ? [(NSWindow *)g_win screen] : primary_screen();
        if (!s) s = primary_screen();
        NSInteger hz = s ? s.maximumFramesPerSecond : 60;
        return (hz >= 24 && hz <= 240) ? (uint32_t)hz : 60u;
    }
}

uint32_t isoproj_host_wait(
    int64_t timeout_us,
    uint32_t hold_feeds,
    uint64_t *out_masks, size_t out_masks_len,
    uint64_t *out_events, size_t out_events_len)
{
    @autoreleasepool {
        if (g_tx_open) (void)isoproj_tx_commit(0);
        // During a multiview coalesce window, keep control fds (watch/rpc/stdin),
        // signals, write-readiness, and AppKit events live while suppressing
        // feed-read wakeups in the kernel. EV_DISABLE retains triggered knotes
        // until EV_ENABLE right below, so zero frame events are dropped.
        bool held = (hold_feeds != 0 && timeout_us != 0);
        if (held) set_feed_reads_enabled(false);
        drain_kq();
        const uint32_t ctrl_mask = ~((1u << ISOPROJ_MAX_TILES) - 1u);
        uint32_t wake_r = held ? (g_readable_mask & ctrl_mask) : g_readable_mask;
        bool has_pending = (wake_r != 0 || g_writable_mask != 0 || g_ev_count > 0);
        bool sent_any = false;
        if (!has_pending && timeout_us != 0) {
            CFTimeInterval secs = (timeout_us < 0) ? 1.0e9 : ((double)timeout_us / 1000000.0);
            g_in_wait = true;
            g_wake_posted = false;
            (void)CFRunLoopRunInMode(kCFRunLoopDefaultMode, secs, true);
            g_in_wait = false;
        }
        NSEvent *e = [NSApp nextEventMatchingMask:NSEventMaskAny
                                        untilDate:NSDate.distantPast
                                           inMode:NSDefaultRunLoopMode
                                          dequeue:YES];
        if (held) set_feed_reads_enabled(true);
        while (e) {
            if (e.type != NSEventTypeApplicationDefined) {
                [NSApp sendEvent:e];
                sent_any = true;
            }
            e = [NSApp nextEventMatchingMask:NSEventMaskAny
                                   untilDate:NSDate.distantPast
                                      inMode:NSDefaultRunLoopMode
                                     dequeue:YES];
        }
        if (sent_any) [NSApp updateWindows];
        drain_kq();

        if (out_masks && out_masks_len >= 4) {
            out_masks[0] = g_readable_mask;
            out_masks[1] = g_writable_mask;
            out_masks[2] = isoproj_committed_seq();
            out_masks[3] = isoproj_now_ns();
        }
        g_readable_mask = 0;
        g_writable_mask = 0;

        uint32_t cap = out_events ? (uint32_t)(out_events_len / 4u) : 0u;
        uint32_t n = (g_ev_count < cap) ? g_ev_count : cap;
        for (uint32_t i = 0; i < n; i++) {
            HostEv ev = g_evs[g_ev_head];
            g_ev_head = (g_ev_head + 1u) % ISOPROJ_EV_CAP;
            g_ev_count--;
            out_events[i * 4u + 0u] = ev.kind;
            out_events[i * 4u + 1u] = ev.a;
            out_events[i * 4u + 2u] = ev.b;
            out_events[i * 4u + 3u] = ev.c;
        }
        return n;
    }
}

uint64_t isoproj_window_id(void) {
    return g_win ? (uint64_t)g_win.windowNumber : 0;
}

void isoproj_window_set_title(const uint8_t *title, size_t len) {
    @autoreleasepool {
        if (!g_win) return;
        NSString *s = ns_from_bytes(title, len);
        if (![g_win.title isEqualToString:s]) g_win.title = s;
    }
}

void isoproj_window_set_frame(double x, double y, double w, double h) {
    @autoreleasepool {
        if (!g_win || w < 16.0 || h < 16.0) return;
        if ((g_win.styleMask & NSWindowStyleMaskFullScreen) != 0) return;
        NSScreen *prim = primary_screen();
        double main_h = prim ? prim.frame.size.height : 1080.0;
        NSRect cr = NSMakeRect(x, main_h - (y + h), w, h);
        NSRect fr = [g_win frameRectForContentRect:cr];
        [g_win setFrame:fr display:YES animate:NO];
    }
}

uint32_t isoproj_window_set_fullscreen(uint32_t on, const uint8_t *display, size_t display_len, uint32_t strict_id) {
    @autoreleasepool {
        if (!g_win) return 0;
        if (!on) {
            g_pending_fs = 0;
            g_pending_fs_display = 0;
            finish_pending_fullscreen();
            return 1;
        }
        CGDirectDisplayID did = 0;
        if (display && display_len > 0) {
            NSScreen *s = find_screen(ns_from_bytes(display, display_len), strict_id != 0);
            if (!s) return 0;
            did = screen_display_id(s);
        }
        g_pending_fs = 1;
        g_pending_fs_display = did;
        finish_pending_fullscreen();
        return 1;
    }
}

uint32_t isoproj_window_has_display(const uint8_t *display, size_t display_len, uint32_t strict_id) {
    @autoreleasepool {
        return find_screen(ns_from_bytes(display, display_len), strict_id != 0) != nil ? 1u : 0u;
    }
}

uint32_t isoproj_window_match_display(const uint8_t *display, size_t display_len) {
    @autoreleasepool {
        if (!g_win || !display || display_len == 0) return 0u;
        CGDirectDisplayID did = screen_display_id(g_win.screen);
        if (did == 0) return 0u;
        NSString *spec = ns_from_bytes(display, display_len);
        if ([spec caseInsensitiveCompare:@"main"] == NSOrderedSame) {
            return (did == CGMainDisplayID()) ? 1u : 0u;
        }
        NSString *uuid = display_uuid_string(did);
        NSString *tag = [NSString stringWithFormat:@"display-%u", (unsigned)did];
        NSString *dec = [NSString stringWithFormat:@"%u", (unsigned)did];
        if ([uuid caseInsensitiveCompare:spec] == NSOrderedSame ||
            [tag caseInsensitiveCompare:spec] == NSOrderedSame ||
            [dec isEqualToString:spec]) {
            return 1u;
        }
        return 0u;
    }
}

uint64_t isoproj_window_pixel_size(void) {
    @autoreleasepool {
        if (!g_view) return 0;
        NSRect vb = [(NSView *)g_view bounds];
        double scale = current_scale();
        uint32_t pw = (uint32_t)fmax(16.0, round(vb.size.width * scale));
        uint32_t ph = (uint32_t)fmax(16.0, round(vb.size.height * scale));
        return ((uint64_t)pw << 32) | (uint64_t)ph;
    }
}

// Writes [x, y, w, h, fullscreen, minimized] (y-down global content rect in pt)
// into out_rect, and the current display's ColorSync UUID into out_disp.
// Returns bytes written to out_disp.
uint32_t isoproj_window_get_placement(double *out_rect, size_t rect_len, uint8_t *out_disp, size_t disp_len) {
    @autoreleasepool {
        if (!g_win || !out_rect || rect_len < 6) return 0;
        NSScreen *prim = primary_screen();
        double main_h = prim ? prim.frame.size.height : 1080.0;
        NSRect cr = [g_win contentRectForFrameRect:g_win.frame];
        out_rect[0] = cr.origin.x;
        out_rect[1] = main_h - (cr.origin.y + cr.size.height);
        out_rect[2] = cr.size.width;
        out_rect[3] = cr.size.height;
        out_rect[4] = ((g_win.styleMask & NSWindowStyleMaskFullScreen) != 0) ? 1.0 : 0.0;
        out_rect[5] = g_win.isMiniaturized ? 1.0 : 0.0;
        NSString *uuid = display_uuid_string(screen_display_id(g_win.screen));
        const char *u = uuid.UTF8String;
        if (!u || !out_disp || disp_len == 0) return 0;
        size_t n = strlen(u);
        if (n > disp_len) return 0;
        memcpy(out_disp, u, n);
        return (uint32_t)n;
    }
}

void isoproj_set_multiview(uint32_t on) {
    g_multiview = (on != 0);
}

static CGColorRef tally_color(uint32_t tally) {
    switch (tally) {
        case ISOPROJ_TALLY_PROGRAM: return g_col_pgm;
        case ISOPROJ_TALLY_PREVIEW: return g_col_pvw;
        case ISOPROJ_TALLY_SUBTLE:  return g_col_line;
        default:                    return NULL;
    }
}

static void ensure_video_layer(TileNode *t) {
    if (t->video || !g_root) return;
    CALayer *v = make_layer();
    v.opaque = YES;
    v.backgroundColor = g_col_black;
    v.contentsGravity = kCAGravityResizeAspect;
    v.masksToBounds = YES;
    v.allowsEdgeAntialiasing = NO;
    v.minificationFilter = kCAFilterLinear;
    v.magnificationFilter = kCAFilterLinear;
    v.contentsScale = current_scale();
    v.zPosition = 0.0;
    [g_root addSublayer:v];
    t->video = v;
}

void isoproj_tile_config(
    uint32_t idx,
    double fx, double fy, double fw, double fh,
    double aspect,
    uint32_t flags,
    uint32_t tally,
    const uint8_t *tag, size_t tag_len,
    const uint8_t *name, size_t name_len)
{
    if (idx >= ISOPROJ_MAX_TILES || !g_root) return;
    @autoreleasepool {
        ensure_tx();
        TileNode *t = &g_tiles[idx];
        t->fx = fx; t->fy = fy; t->fw = fw; t->fh = fh;
        t->aspect = aspect;
        t->flags = flags;
        t->tally = tally;

        bool vis = (flags & ISOPROJ_TILE_VISIBLE) != 0;
        if (!vis) {
            if (t->video && t->video.contents != nil) {
                t->video.contents = nil;
                t->last_handle = 0;
                g_tx_has_surface = true;
                g_tx_has_clear = true;
            }
            return;
        }
        ensure_video_layer(t);
        bool is_empty = (flags & ISOPROJ_TILE_EMPTY) != 0;
        CGColorRef want_bg = is_empty ? g_col_panel : g_col_black;
        if (t->video.backgroundColor != want_bg) t->video.backgroundColor = want_bg;
        if (is_empty && t->video.contents != nil) {
            t->video.contents = nil;
            t->last_handle = 0;
            g_tx_has_surface = true;
            g_tx_has_clear = true;
        }

        double scale = current_scale();
        if (flags & ISOPROJ_TILE_SAFE_GUIDES) {
            if (!t->safe5) {
                t->safe5 = make_layer();
                t->safe5.borderColor = g_col_safe5;
                t->safe5.zPosition = 1.0;
                [g_root addSublayer:t->safe5];
            }
            if (!t->safe10) {
                t->safe10 = make_layer();
                t->safe10.borderColor = g_col_safe10;
                t->safe10.zPosition = 1.0;
                [g_root addSublayer:t->safe10];
            }
        }
        if (tally != ISOPROJ_TALLY_NONE) {
            if (!t->border) {
                t->border = make_layer();
                t->border.zPosition = 2.0;
                [g_root addSublayer:t->border];
            }
            CGColorRef bc = tally_color(tally);
            if (t->border.borderColor != bc) t->border.borderColor = bc;
        }
        if (flags & ISOPROJ_TILE_HEADER) {
            ensure_fonts();
            NSFont *tf = (flags & ISOPROJ_TILE_MONO_TAG) ? g_font_tag_mono : g_font_tag;
            if (!t->tag) {
                t->tag = make_text_layer(tf, 10.5, scale);
                t->tag.zPosition = 3.0;
                [g_root addSublayer:t->tag];
            } else if (t->tag.font != (__bridge CFTypeRef)tf) {
                t->tag.font = (__bridge CFTypeRef)tf;
                t->tag_text = nil; // re-measure width
            }
            NSString *ts = ns_from_bytes(tag, tag_len);
            if (!t->tag_text || ![t->tag_text isEqualToString:ts]) {
                t->tag_text = ts;
                t->tag.string = ts;
                t->tag_w = (ts.length > 0)
                    ? [ts sizeWithAttributes:@{ NSFontAttributeName: tf }].width
                    : 0.0;
            }
            CGColorRef tc = (tally == ISOPROJ_TALLY_PROGRAM) ? g_col_pgm
                          : (tally == ISOPROJ_TALLY_PREVIEW) ? g_col_pvw
                          : g_col_dim;
            if (t->tag.foregroundColor != tc) t->tag.foregroundColor = tc;

            if (!t->name) {
                t->name = make_text_layer(g_font_name, 12.0, scale);
                t->name.zPosition = 3.0;
                [g_root addSublayer:t->name];
            }
            NSString *ns = ns_from_bytes(name, name_len);
            if (!t->name_text || ![t->name_text isEqualToString:ns]) {
                t->name_text = ns;
                t->name.string = ns;
            }
            CGColorRef nc = (flags & ISOPROJ_TILE_MUTED_NAME) ? g_col_muted : g_col_ink;
            if (t->name.foregroundColor != nc) t->name.foregroundColor = nc;
        }
    }
}

void isoproj_tile_set_aspect(uint32_t idx, double aspect) {
    if (idx >= ISOPROJ_MAX_TILES) return;
    if (!(aspect > 0.01 && aspect < 100.0)) return;
    TileNode *t = &g_tiles[idx];
    if (fabs(t->aspect - aspect) < 0.0005) return;
    @autoreleasepool {
        ensure_tx();
        t->aspect = aspect;
        relayout_tiles_locked();
    }
}

void isoproj_tile_set_message(uint32_t idx, const uint8_t *msg, size_t msg_len) {
    if (idx >= ISOPROJ_MAX_TILES || !g_root) return;
    TileNode *t = &g_tiles[idx];
    if (msg_len == 0 && (!t->msg || t->msg_text.length == 0)) return;
    @autoreleasepool {
        NSString *s = ns_from_bytes(msg, msg_len);
        if (t->msg_text && [t->msg_text isEqualToString:s]) return;
        ensure_tx();
        t->msg_text = s;
        if (s.length == 0) {
            if (t->msg) { t->msg.hidden = YES; t->msg.string = @""; }
            return;
        }
        ensure_fonts();
        if (!t->msg) {
            t->msg = make_text_layer(g_font_msg, 12.0, current_scale());
            t->msg.foregroundColor = g_col_dim;
            t->msg.alignmentMode = kCAAlignmentCenter;
            t->msg.wrapped = YES;
            t->msg.zPosition = 4.0;
            [g_root addSublayer:t->msg];
        }
        t->msg.string = s;
        relayout_tiles_locked();
    }
}

void isoproj_tile_set_surface_rect(uint32_t idx, uint32_t handle, double ux, double uy, double uw, double uh) {
    if (idx >= ISOPROJ_MAX_TILES || !g_root) return;
    TileNode *t = &g_tiles[idx];
    if (handle == 0) {
        if (t->video && t->last_handle != 0) {
            ensure_tx();
            t->video.contents = nil;
            t->video.contentsRect = CGRectMake(0.0, 0.0, 1.0, 1.0);
            t->last_handle = 0;
            g_tx_has_surface = true;
            g_tx_has_clear = true;
        }
        return;
    }
    @autoreleasepool {
        IOSurfaceRef ref = isoproj_surface_borrow(handle);
        if (!ref) return;
        ensure_tx();
        ensure_video_layer(t);
        CGRect want = CGRectMake(ux, uy, uw, uh);
        if (!CGRectEqualToRect(t->video.contentsRect, want)) {
            t->video.contentsRect = want;
        }
        t->video.contents = (__bridge id)ref;
        t->last_handle = handle;
        g_tx_has_surface = true;
    }
}

void isoproj_tile_set_surface(uint32_t idx, uint32_t handle) {
    isoproj_tile_set_surface_rect(idx, handle, 0.0, 0.0, 1.0, 1.0);
}

void isoproj_relayout(void) {
    @autoreleasepool {
        ensure_tx();
        relayout_tiles_locked();
    }
}

uint64_t isoproj_tile_pixel_size(uint32_t idx) {
    if (idx >= ISOPROJ_MAX_TILES) return 0;
    return ((uint64_t)g_tiles[idx].pic_px_w << 32) | (uint64_t)g_tiles[idx].pic_px_h;
}

int32_t isoproj_ipc_connect(const uint8_t *sock_path, size_t sock_len) {
    struct sockaddr_un addr;
    memset(&addr, 0, sizeof(addr));
    if (!sock_path || sock_len == 0 || sock_len >= sizeof(addr.sun_path) ||
        memchr(sock_path, 0, sock_len) != NULL) {
        return -1;
    }
    int fd = socket(AF_UNIX, SOCK_STREAM, 0);
    if (fd < 0) return -1;
    (void)fcntl(fd, F_SETFD, FD_CLOEXEC);
    int fl = fcntl(fd, F_GETFL, 0);
    if (fl < 0 || fcntl(fd, F_SETFL, fl | O_NONBLOCK) < 0) {
        close(fd);
        return -1;
    }
    int one = 1;
    (void)setsockopt(fd, SOL_SOCKET, SO_NOSIGPIPE, &one, sizeof(one));
    addr.sun_family = AF_UNIX;
    memcpy(addr.sun_path, sock_path, sock_len);
    addr.sun_path[sock_len] = '\0';
    if (connect(fd, (const struct sockaddr *)&addr, (socklen_t)sizeof(addr)) != 0 &&
        errno != EINPROGRESS) {
        close(fd);
        return -1;
    }
    return fd;
}

void isoproj_ipc_close(int32_t handle) {
    if (handle >= 0) close(handle);
}

int32_t isoproj_ipc_read(int32_t handle, uint8_t *buf, size_t cap) {
    if (handle < 0 || !buf || cap == 0) return -2;
    size_t want = (cap > 65536u) ? 65536u : cap;
    for (int tries = 0; tries < 4; tries++) {
        ssize_t n = read(handle, buf, want);
        if (n >= 0) return (int32_t)n;
        if (errno == EINTR) continue;
        if (errno == EAGAIN || errno == EWOULDBLOCK) return -1;
        return -2;
    }
    return -1;
}

int32_t isoproj_stdin_read(uint8_t *buf, size_t cap) {
    return isoproj_ipc_read(0, buf, cap);
}

int32_t isoproj_ipc_write(int32_t handle, const uint8_t *data, size_t len) {
    if (handle < 0 || !data || len == 0) return -2;
    size_t want = (len > 65536u) ? 65536u : len;
    for (int tries = 0; tries < 4; tries++) {
        ssize_t n = write(handle, data, want);
        if (n > 0) return (int32_t)n;
        if (n == 0) return -1;
        if (errno == EINTR) continue;
        if (errno == EAGAIN || errno == EWOULDBLOCK) return -1;
        return -2;
    }
    return -1;
}
