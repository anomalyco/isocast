#import <AppKit/AppKit.h>
#import <CoreVideo/CoreVideo.h>
#import <IOSurface/IOSurface.h>
#import <QuartzCore/QuartzCore.h>
#include <stdint.h>

/* Registry ABI from frame.iosurface. The caller retains its lease on rejection. */
extern CVPixelBufferRef blood_iosurf_copy_pixel_buffer(uint64_t token_bits);

enum { MaxOutputs = 64, MaxLeases = 64, Ticks = 141120000 };
enum { Pause, Run, RunWhileCaptured };
enum { Live, Blackout, Clear, Freeze };
enum { Added = 1, Removed, Changed, Occluded, Closed, Released };
enum { Invalid = -1, BadConfig = -2, Missing = -3, Unavailable = -4, Overflow = -5 };

typedef struct {
    uint32_t id, mirror, width, height, num, den, scale, flags, length;
    int32_t x, y;
    uint8_t name[256];
} Screen;
typedef struct {
    uint64_t token;
    uint32_t kind, flags;
    Screen screen;
} Event;

static CGDirectDisplayID screenID(NSScreen *screen) {
    return [screen.deviceDescription[@"NSScreenNumber"] unsignedIntValue];
}

static NSScreen *findScreen(uint32_t id) {
    if (!id) return NSScreen.screens.firstObject;
    CGDirectDisplayID mirror = CGDisplayMirrorsDisplay(id);
    for (NSScreen *screen in NSScreen.screens)
        if (screenID(screen) == id || screenID(screen) == mirror) return screen;
    return nil;
}

static Screen describe(NSScreen *screen, CGDirectDisplayID display) {
    Screen info = {0};
    info.id = display;
    info.mirror = CGDisplayMirrorsDisplay(display);
    info.scale = (uint32_t)llround(screen.backingScaleFactor * 1000);
    info.flags = (CGDisplayIsMain(display) ? 1 : 0) | (CGDisplayIsInMirrorSet(display) ? 2 : 0) |
                 (screen.maximumPotentialExtendedDynamicRangeColorComponentValue > 1.0 ? 4 : 0);
    info.x = (int32_t)screen.frame.origin.x;
    info.y = (int32_t)screen.frame.origin.y;
    CGDisplayModeRef mode = CGDisplayCopyDisplayMode(display);
    info.width = (uint32_t)(mode ? CGDisplayModeGetPixelWidth(mode) : CGDisplayPixelsWide(display));
    info.height = (uint32_t)(mode ? CGDisplayModeGetPixelHeight(mode) : CGDisplayPixelsHigh(display));
    double fps = mode ? CGDisplayModeGetRefreshRate(mode) : 0;
    if (mode) CGDisplayModeRelease(mode);
    if (fps == 0 && screen.minimumRefreshInterval > 0) fps = 1.0 / screen.minimumRefreshInterval;
    if (!(fps > 0 && fps <= 1000)) fps = screen.maximumFramesPerSecond;
    if (!(fps > 0 && fps <= 1000)) fps = 60;
    /* Recover common broadcast fractions from CoreGraphics' rounded doubles. */
    double ntsc = round(fps * 1001 / 1000) * 1000;
    if (ntsc > 0 && fabs(fps * 1001 - ntsc) < 0.6) {
        info.num = (uint32_t)ntsc; info.den = 1001;
    } else {
        info.num = (uint32_t)llround(fps * 1000000); info.den = 1000000;
    }
    NSData *name = [screen.localizedName dataUsingEncoding:NSUTF8StringEncoding];
    if (name.length && name.length <= sizeof info.name) {
        info.length = (uint32_t)name.length;
        memcpy(info.name, name.bytes, name.length);
    }
    return info;
}

static BOOL hasSession(void) {
    if (!NSThread.isMainThread) return NO;
    CFDictionaryRef session = CGSessionCopyCurrentDictionary();
    if (!session) return NO;
    CFRelease(session);
    return YES;
}

static NSDictionary<NSNumber *, NSData *> *screens(void) {
    NSMutableDictionary *result = [NSMutableDictionary dictionary];
    for (NSScreen *s in NSScreen.screens) {
        Screen info = describe(s, screenID(s));
        result[@(info.id)] = [NSData dataWithBytes:&info length:sizeof info];
    }
    /* AppKit can collapse a mirror set into a single logical screen. */
    CGDirectDisplayID ids[64];
    uint32_t count = 0;
    if (CGGetOnlineDisplayList(64, ids, &count) == kCGErrorSuccess) {
        for (uint32_t i = 0; i < count; ++i) {
            if (result[@(ids[i])] || !CGDisplayMirrorsDisplay(ids[i])) continue;
            NSScreen *s = findScreen(ids[i]);
            if (!s) continue;
            Screen info = describe(s, ids[i]);
            result[@(ids[i])] = [NSData dataWithBytes:&info length:sizeof info];
        }
    }
    return result;
}

int32_t blood_cal_list_screens(Screen *out, size_t cap) {
    @autoreleasepool {
        if (!hasSession()) return 0;
        NSDictionary *list = screens();
        if (list.count > cap) return Overflow;
        int n = 0;
        for (NSNumber *key in [list.allKeys sortedArrayUsingSelector:@selector(compare:)])
            [list[key] getBytes:&out[n++] length:sizeof(Screen)];
        return n;
    }
}

/* Advance by floor(n * ticks * den / num), carrying the remainder. A gap of
 * a whole interval, discontinuity or epoch change re-anchors the sequence. */
typedef struct {
    uint64_t num, step, rem, carry;
    __int128 next;
    bool started;
} Cadence;

static BOOL setRate(Cadence *c, uint64_t num, uint64_t den) {
    if (!num && !den) { *c = (Cadence){0}; return YES; }
    if (!num || !den) return NO;
    __uint128_t ticks = (__uint128_t)Ticks * den;
    __uint128_t step = ticks / num;
    if (!step || step > INT64_MAX) return NO;
    *c = (Cadence){ .num = num, .step = (uint64_t)step, .rem = (uint64_t)(ticks % num) };
    return YES;
}

static BOOL advance(Cadence *c, int64_t pts, BOOL reset) {
    if (!c->num) return YES;
    if (c->started && !reset) {
        if (pts < c->next) return NO;
        __uint128_t total = (__uint128_t)c->carry + c->rem;
        __int128 following = c->next + c->step + (total >= c->num);
        if (pts < following) {
            c->next = following;
            c->carry = (uint64_t)(total % c->num);
            return YES;
        }
    }
    c->next = (__int128)pts + c->step;
    c->carry = c->rem;
    c->started = true;
    return YES;
}

@interface BloodCALOutput : NSObject {
@public
    uint64_t handle, front, epoch, minimum;
    uint32_t target, mode, policy;
    BOOL fullscreen, keyFill, hidden, captured, closed, connected, disposed, seenOcclusion;
    NSWindow *window;
    CALayer *root, *video;
    Cadence cadence;
    NSDictionary<NSNumber *, NSData *> *snapshot;
    NSMutableArray<NSData *> *events;
    NSMutableSet<NSNumber *> *leases;
}
- (void)replace:(IOSurfaceRef)surface token:(uint64_t)token;
- (void)visibility:(NSNotification *)note;
- (void)emit:(Event)event;
- (void)position:(NSScreen *)screen;
- (void)applyScreens:(NSDictionary<NSNumber *, NSData *> *)current;
@end

@implementation BloodCALOutput
- (void)emit:(Event)event {
    @synchronized (self) {
        if (!disposed) [events addObject:[NSData dataWithBytes:&event length:sizeof event]];
    }
}
- (void)replace:(IOSurfaceRef)surface token:(uint64_t)token {
    uint64_t previous = front;
    front = token;
    if (!token) cadence.started = false;
    [CATransaction begin];
    [CATransaction setDisableActions:YES];
    if (previous) {
        __weak BloodCALOutput *weak = self;
        [CATransaction setCompletionBlock:^{
            [weak emit:(Event){ .kind = Released, .token = previous }];
        }];
    }
    BOOL transparent = keyFill && mode == Clear;
    if (window.opaque == transparent) {
        window.opaque = !transparent;
        window.backgroundColor = transparent ? NSColor.clearColor : NSColor.blackColor;
    }
    root.opaque = !transparent;
    root.backgroundColor = transparent ? NSColor.clearColor.CGColor : NSColor.blackColor.CGColor;
    video.hidden = mode == Blackout;
    video.contents = surface ? (__bridge id)surface : nil;
    [CATransaction commit];
    [CATransaction flush];
}
- (void)visibility:(NSNotification *)note {
    if (closed) return;
    if ([note.name isEqualToString:NSWindowDidChangeOcclusionStateNotification]) seenOcclusion = YES;
    BOOL next = !window.visible || window.miniaturized || NSApp.hidden ||
        (seenOcclusion && !(window.occlusionState & NSWindowOcclusionStateVisible));
    if (next == hidden) return;
    hidden = next;
    [self emit:(Event){ .kind = Occluded, .flags = hidden | (captured << 1) }];
}
- (void)willClose:(NSNotification *)note {
    if (closed) return;
    closed = YES;
    [self replace:NULL token:0];
    [self emit:(Event){ .kind = Closed }];
}
- (void)position:(NSScreen *)screen {
    NSRect frame = screen.frame;
    if (!fullscreen) {
        frame = window.frame;
        frame.origin.x = floor(NSMidX(screen.visibleFrame) - frame.size.width / 2);
        frame.origin.y = floor(NSMidY(screen.visibleFrame) - frame.size.height / 2);
    }
    [window setFrame:frame display:NO];
    root.contentsScale = video.contentsScale = screen.backingScaleFactor;
}
- (void)screenParameters:(NSNotification *)note { [self applyScreens:screens()]; }
- (void)applyScreens:(NSDictionary<NSNumber *, NSData *> *)current {
    if (closed) return;
    if (target && !current[@(target)] && connected) {
        connected = NO;
        [self replace:NULL token:0];
        [window orderOut:nil];
    }
    for (NSNumber *key in snapshot) {
        if (!current[key]) [self emit:(Event){ .kind = Removed, .screen.id = key.unsignedIntValue }];
    }
    for (NSNumber *key in current) {
        if ([snapshot[key] isEqual:current[key]]) continue;
        Event event = { .kind = snapshot[key] ? Changed : Added };
        [current[key] getBytes:&event.screen length:sizeof(Screen)];
        [self emit:event];
        if (target == event.screen.id) {
            NSScreen *screen = findScreen(target);
            if (screen) {
                [self position:screen];
                if (!connected) [window orderFrontRegardless];
                connected = YES;
            }
        }
    }
    snapshot = current;
}
@end

static BloodCALOutput *outputs[MaxOutputs];
static uint32_t generations[MaxOutputs];

static BloodCALOutput *lookup(uint64_t key) {
    if (!NSThread.isMainThread || (uint32_t)key >= MaxOutputs) return nil;
    BloodCALOutput *o = outputs[(uint32_t)key];
    return o && o->handle == key ? o : nil;
}

int32_t blood_cal_open(uint32_t target, uint32_t width, uint32_t height, uint32_t flags, uint32_t policy,
                       uint64_t minimum, uint64_t num, uint64_t den, const uint8_t *title, size_t bytes,
                       uint64_t *key) {
    @autoreleasepool {
        if (!hasSession()) return Unavailable;
        if (!width || !height || policy > RunWhileCaptured || !key) return BadConfig;
        uint32_t i = 0;
        while (i < MaxOutputs && (outputs[i] || generations[i] == UINT32_MAX)) ++i;
        if (i == MaxOutputs) return Overflow;
        BloodCALOutput *o = [BloodCALOutput new];
        if (!setRate(&o->cadence, num, den)) return BadConfig;
        if (!NSApp) {
            [NSApplication sharedApplication];
            [NSApp setActivationPolicy:NSApplicationActivationPolicyAccessory];
            [NSApp finishLaunching];
        }
        NSScreen *screen = findScreen(target);
        if (!screen) return Missing;
        o->target = target;
        o->minimum = minimum;
        o->fullscreen = (flags & 1) != 0;
        o->keyFill = (flags & 4) != 0;
        o->policy = policy;
        o->connected = YES;
        o->events = [NSMutableArray array];
        o->leases = [NSMutableSet set];
        o->snapshot = screens();
        NSWindowStyleMask style = o->fullscreen ? NSWindowStyleMaskBorderless :
            NSWindowStyleMaskTitled | NSWindowStyleMaskClosable | NSWindowStyleMaskMiniaturizable |
            NSWindowStyleMaskResizable;
        NSRect rect = o->fullscreen ? screen.frame : NSMakeRect(0, 0, width, height);
        NSWindow *w = [[NSWindow alloc] initWithContentRect:rect styleMask:style
            backing:NSBackingStoreBuffered defer:NO];
        if (!w) return Unavailable;
        o->window = w;
        w.releasedWhenClosed = NO;
        w.backgroundColor = NSColor.blackColor;
        w.opaque = YES;
        w.hasShadow = !o->fullscreen;
        w.title = [[NSString alloc] initWithBytes:title length:bytes encoding:NSUTF8StringEncoding] ?: @"";
        if (o->fullscreen) w.level = (flags & 2) ? NSStatusWindowLevel : NSMainMenuWindowLevel + 1;
        else if (flags & 2) w.level = NSFloatingWindowLevel;
        NSView *view = [[NSView alloc] initWithFrame:NSMakeRect(0, 0, rect.size.width, rect.size.height)];
        CALayer *root = o->root = [CALayer layer];
        root.frame = view.bounds;
        root.opaque = YES;
        root.backgroundColor = NSColor.blackColor.CGColor;
        CALayer *video = o->video = [CALayer layer];
        video.frame = root.bounds;
        video.autoresizingMask = kCALayerWidthSizable | kCALayerHeightSizable;
        video.contentsGravity = kCAGravityResizeAspect;
        [root addSublayer:video];
        view.layer = root;
        view.wantsLayer = YES;
        w.contentView = view;
        [o position:screen];
        NSNotificationCenter *center = NSNotificationCenter.defaultCenter;
        for (NSString *name in @[NSWindowDidChangeOcclusionStateNotification,
                                NSWindowDidMiniaturizeNotification, NSWindowDidDeminiaturizeNotification])
            [center addObserver:o selector:@selector(visibility:) name:name object:w];
        [center addObserver:o selector:@selector(willClose:) name:NSWindowWillCloseNotification object:w];
        [center addObserver:o selector:@selector(screenParameters:)
                       name:NSApplicationDidChangeScreenParametersNotification object:nil];
        o->handle = ((uint64_t)++generations[i] << 32) | i;
        outputs[i] = o;
        *key = o->handle;
        [w orderFrontRegardless];
        [o visibility:nil];
        [CATransaction flush];
        return 0;
    }
}

int32_t blood_cal_present(uint64_t key, uint64_t token, uint64_t epoch, int64_t pts, uint32_t discontinuity,
                          uint32_t fourcc) {
    @autoreleasepool {
        BloodCALOutput *o = lookup(key);
        if (!o) return Invalid;
        if (o->closed || !o->connected || o->mode != Live || epoch < o->minimum) return 0;
        [o visibility:nil];
        if (o->hidden && o->policy != Run && !(o->policy == RunWhileCaptured && o->captured)) return 0;
        if (o->leases.count >= MaxLeases || [o->leases containsObject:@(token)]) return 0;
        Cadence next = o->cadence;
        if (!advance(&next, pts, discontinuity || epoch != o->epoch)) return 0;
        CVPixelBufferRef pb = blood_iosurf_copy_pixel_buffer(token);
        if (!pb) return BadConfig;
        IOSurfaceRef surface = CVPixelBufferGetIOSurface(pb);
        OSType format = CVPixelBufferGetPixelFormatType(pb);
        if (!surface || format != fourcc || (format != kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange &&
            format != kCVPixelFormatType_420YpCbCr10BiPlanarVideoRange && format != kCVPixelFormatType_32BGRA)) {
            CVPixelBufferRelease(pb);
            return BadConfig;
        }
        [o->leases addObject:@(token)];
        o->cadence = next;
        o->epoch = epoch;
        [o replace:surface token:token];
        CVPixelBufferRelease(pb);
        return 1;
    }
}

int32_t blood_cal_set_mode(uint64_t key, uint32_t mode) {
    @autoreleasepool {
        BloodCALOutput *o = lookup(key);
        if (!o || o->closed) return Invalid;
        if (mode > Freeze) return BadConfig;
        if (mode == o->mode) return 0;
        o->mode = mode;
        if (mode == Blackout || mode == Clear || !o->front) [o replace:NULL token:0];
        return 0;
    }
}

int32_t blood_cal_set_min_epoch(uint64_t key, uint64_t minimum) {
    @autoreleasepool {
        BloodCALOutput *o = lookup(key);
        if (!o || o->closed) return Invalid;
        if (minimum > o->minimum) {
            o->minimum = minimum;
            if (o->front && o->epoch < minimum) [o replace:NULL token:0];
        }
        return 0;
    }
}

int32_t blood_cal_set_occlusion(uint64_t key, uint32_t policy) {
    @autoreleasepool {
        BloodCALOutput *o = lookup(key);
        if (!o || o->closed) return Invalid;
        if (policy > RunWhileCaptured) return BadConfig;
        o->policy = policy;
        return 0;
    }
}

/* Window sharing permission does not indicate active readers. The capture
 * graph supplies actual demand for RunWhileCaptured. */
int32_t blood_cal_set_captured(uint64_t key, uint32_t captured) {
    @autoreleasepool {
        BloodCALOutput *o = lookup(key);
        if (!o || o->closed) return Invalid;
        if (o->captured != (captured != 0)) {
            o->captured = captured != 0;
            [o emit:(Event){ .kind = Occluded, .flags = o->hidden | (o->captured << 1) }];
        }
        return 0;
    }
}

int32_t blood_cal_set_max_rate(uint64_t key, uint64_t num, uint64_t den) {
    @autoreleasepool {
        BloodCALOutput *o = lookup(key);
        if (!o || o->closed) return Invalid;
        return setRate(&o->cadence, num, den) ? 0 : BadConfig;
    }
}

int32_t blood_cal_poll_event(uint64_t key, Event *event) {
    @autoreleasepool {
        BloodCALOutput *o = lookup(key);
        if (!o || !event) return Invalid;
        @synchronized (o) {
            if (!o->events.count) return 0;
            [o->events.firstObject getBytes:event length:sizeof *event];
            [o->events removeObjectAtIndex:0];
            if (event->kind == Released) [o->leases removeObject:@(event->token)];
            return 1;
        }
    }
}

void blood_cal_pump_events(void) {
    @autoreleasepool {
        if (!NSThread.isMainThread || !NSApp) return;
        for (int i = 0; i < 64; ++i) {
            NSEvent *event = [NSApp nextEventMatchingMask:NSEventMaskAny untilDate:nil
                                                   inMode:NSDefaultRunLoopMode dequeue:YES];
            if (!event) break;
            [NSApp sendEvent:event];
        }
        [NSApp updateWindows];
        [CATransaction flush];
        CFRunLoopRunInMode(kCFRunLoopDefaultMode, 0, true);
    }
}

/* Close fences the hosted layer tree. Include unpolled releases and pending
 * completion blocks exactly once; late completions cannot reach a reused slot. */
int32_t blood_cal_close(uint64_t key, uint64_t *tokens, size_t cap) {
    @autoreleasepool {
        BloodCALOutput *o = lookup(key);
        if (!o) return Invalid;
        if (o->leases.count > cap) return Overflow;
        outputs[(uint32_t)key] = nil;
        [NSNotificationCenter.defaultCenter removeObserver:o];
        [o->window orderOut:nil];
        [o replace:NULL token:0];
        [o->video removeFromSuperlayer];
        o->window.contentView.layer = nil;
        if (!o->closed) [o->window close];
        o->closed = YES;
        [CATransaction flush];
        @synchronized (o) {
            o->disposed = YES;
            int n = 0;
            for (NSNumber *lease in o->leases) tokens[n++] = lease.unsignedLongLongValue;
            [o->leases removeAllObjects];
            [o->events removeAllObjects];
            return n;
        }
    }
}
