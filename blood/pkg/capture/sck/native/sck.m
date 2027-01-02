#import <Foundation/Foundation.h>
#import <ColorSync/ColorSync.h>
#import <CoreMedia/CoreMedia.h>
#import <CoreVideo/CoreVideo.h>
#import <IOSurface/IOSurface.h>
#include <dlfcn.h>
#include <errno.h>
#include <libproc.h>
#include <math.h>
#include <os/lock.h>
#include <stdint.h>
#include <stdlib.h>
#include <string.h>
#include <sys/proc_info.h>
#include <sys/sysctl.h>
#include <time.h>
#import <ScreenCaptureKit/ScreenCaptureKit.h>
#import <VideoToolbox/VideoToolbox.h>
#include <unistd.h>

/* Registry ABI from frame.iosurface. An external bank owns one retain per lease. */
extern int32_t blood_iosurf_alloc_bank(uint16_t, uint16_t, uint32_t, uint32_t, uint32_t, uint32_t);
extern int32_t blood_iosurf_free_bank(uint16_t);
extern int32_t blood_iosurf_bind_external(uint64_t, CVPixelBufferRef);
extern int32_t blood_iosurf_unbind(uint64_t);

enum {
    Slots = 64, External = 2, FirstBank = 0xf000, Ticks = 141120000,
    NativeModeFlag = 0x02000000u,
    AppFlagDirectBundle = 1u, AppFlagGuardedPath = 2u,
    PinnedFlagAllowBundleless = 1u,
    MaxPinnedApps = 4096u, MaxPinnedAllowed = 256u, MaxAppText = 1024u,
};
typedef struct {
    uint32_t width, height, num, den, flags, pid, idLen, nameLen, bundleLen, appLen, uuidLen;
    uint8_t uid[512], name[512], bundle[256], app[256], uuid[64];
} Device;
typedef struct {
    uint64_t startSec, startUsec;
    uint32_t pid, flags, bundleLen, appLen;
    uint8_t bundle[1024], app[1024];
} RunningApp;
typedef struct {
    pid_t pid;
    uint64_t startSec, startUsec;
} BoundProc;
typedef struct {
    uint64_t token, epoch;
    int64_t pts, duration;
    uint32_t width, height, discontinuity;
} Sample;
typedef struct {
    uint64_t captured, dropped;
    int64_t last;
    uint32_t stale, offline;
} Health;
typedef struct {
    Sample sample;
    bool queued;
    bool borrowed;
} Slot;

static uint32_t text(NSString *s, uint8_t *dst, size_t cap) {
    NSData *data = [s dataUsingEncoding:NSUTF8StringEncoding];
    if (!data.length || data.length > cap) return 0;
    memcpy(dst, data.bytes, data.length);
    return (uint32_t)data.length;
}

uint32_t blood_sck_permission_status(void) { return CGPreflightScreenCaptureAccess() ? 1 : 0; }

/* An embedded helper and its responsible GUI process can have different PIDs.
 * This optional Darwin entry point is unavailable on some hosts. */
extern pid_t responsibility_get_pid_responsible_for_pid(pid_t) __attribute__((weak_import));

static BOOL bundle_belongs_ns(NSString *hidden, NSString *candidate) {
    if (!hidden.length || candidate.length < hidden.length) return NO;
    NSRange prefix = NSMakeRange(0, hidden.length);
    if ([candidate compare:hidden options:NSCaseInsensitiveSearch range:prefix] != NSOrderedSame)
        return NO;
    return candidate.length == hidden.length || [candidate characterAtIndex:hidden.length] == '.';
}

static BOOL any_bundle_belongs(NSSet<NSString *> *bundles, NSString *candidate) {
    if (!candidate.length) return NO;
    for (NSString *bundle in bundles) {
        if (bundle_belongs_ns(bundle, candidate)) return YES;
    }
    return NO;
}

static BOOL path_is_guarded(NSString *path) {
    if ([path hasPrefix:@"/Volumes"]) return YES;
    NSString *home = NSHomeDirectory();
    if (!home.length) return NO;
    NSString *prefix = [home hasSuffix:@"/"] ? home : [home stringByAppendingString:@"/"];
    if (![path hasPrefix:prefix]) return NO;
    NSString *rest = [path substringFromIndex:prefix.length];
    NSArray<NSString *> *protectedDirs = @[
        @"Desktop", @"Documents", @"Downloads",
        @"Library/Mobile Documents", @"Library/CloudStorage"
    ];
    for (NSString *dir in protectedDirs) {
        if ([rest isEqualToString:dir] || [rest hasPrefix:[dir stringByAppendingString:@"/"]])
            return YES;
    }
    return NO;
}

static BOOL proc_start_time(pid_t pid, uint64_t *outSec, uint64_t *outUsec) {
    if (pid <= 0) return NO;
    struct proc_bsdinfo bsd;
    memset(&bsd, 0, sizeof(bsd));
    int rc = proc_pidinfo(pid, PROC_PIDTBSDINFO, 0, &bsd, (int)sizeof(bsd));
    if (rc == (int)sizeof(bsd)) {
        if (bsd.pbi_status == SZOMB || bsd.pbi_start_tvsec == 0) return NO;
        *outSec = bsd.pbi_start_tvsec;
        *outUsec = bsd.pbi_start_tvusec;
        return YES;
    }
    if (errno != EPERM) return NO;
    int mib[4] = { CTL_KERN, KERN_PROC, KERN_PROC_PID, pid };
    struct kinfo_proc kp;
    memset(&kp, 0, sizeof(kp));
    size_t len = sizeof(kp);
    if (sysctl(mib, 4, &kp, &len, NULL, 0) != 0 || len != sizeof(kp)) return NO;
    if (kp.kp_proc.p_pid != pid || kp.kp_proc.p_stat == SZOMB || kp.kp_proc.p_starttime.tv_sec <= 0)
        return NO;
    *outSec = (uint64_t)kp.kp_proc.p_starttime.tv_sec;
    *outUsec = kp.kp_proc.p_starttime.tv_usec > 0 ? (uint64_t)kp.kp_proc.p_starttime.tv_usec : 0;
    return YES;
}

static NSString *enclosing_bundle_id(pid_t pid, NSSet<NSString *> *checkBundles,
                                     BOOL *matchedHidden, BOOL *hitGuarded) {
    if (pid <= 0) { if (hitGuarded) *hitGuarded = YES; return nil; }
    char buf[PROC_PIDPATHINFO_MAXSIZE];
    int n = proc_pidpath(pid, buf, sizeof(buf));
    if (n <= 0) { if (hitGuarded) *hitGuarded = YES; return nil; }
    NSString *path = [[NSString alloc] initWithBytes:buf length:(size_t)n encoding:NSUTF8StringEncoding];
    if (!path.length) { if (hitGuarded) *hitGuarded = YES; return nil; }
    NSString *nearest = nil;
    NSString *cur = path.stringByDeletingLastPathComponent;
    for (int depth = 0; depth < 32 && cur.length > 1; ++depth) {
        NSString *ext = cur.pathExtension.lowercaseString;
        if ([ext isEqualToString:@"app"] || [ext isEqualToString:@"xpc"] ||
            [ext isEqualToString:@"appex"] || [ext isEqualToString:@"bundle"]) {
            if (path_is_guarded(cur)) {
                if (hitGuarded) *hitGuarded = YES;
            } else {
                NSString *bid = [NSBundle bundleWithPath:cur].bundleIdentifier;
                if (bid.length) {
                    if (!nearest && [ext isEqualToString:@"app"]) nearest = bid;
                    if (matchedHidden && checkBundles.count && any_bundle_belongs(checkBundles, bid))
                        *matchedHidden = YES;
                }
            }
        }
        NSString *next = cur.stringByDeletingLastPathComponent;
        if ([next isEqualToString:cur]) break;
        cur = next;
    }
    return nearest;
}

static NSString *effective_bundle_id_ex(SCRunningApplication *app, BOOL *isDirect, BOOL *hitGuarded) {
    if (isDirect) *isDirect = NO;
    if (hitGuarded) *hitGuarded = NO;
    if (!app) return @"";
    if (app.bundleIdentifier.length) {
        if (isDirect) *isDirect = YES;
        return app.bundleIdentifier;
    }
    return enclosing_bundle_id(app.processID, nil, NULL, hitGuarded) ?: @"";
}

static NSString *effective_bundle_id(SCRunningApplication *app) {
    return effective_bundle_id_ex(app, NULL, NULL);
}

/* Check the process's own bundle identifier and its enclosing .app/.xpc/.appex/.bundle
 * directories only; never walk parent PIDs, so apps launched from a hidden terminal or
 * editor stay capturable. */
static BOOL app_bundle_is_hidden(pid_t pid, NSString *directBundle, NSSet<NSString *> *bundles) {
    if (!bundles.count) return NO;
    if (any_bundle_belongs(bundles, directBundle)) return YES;
    BOOL hit = NO;
    enclosing_bundle_id(pid, bundles, &hit, NULL);
    return hit;
}

@interface BloodPinnedApp : NSObject {
@public
    pid_t pid;
    uint64_t startSec, startUsec;
    BOOL allowBundleless;
    NSString *bundle;
    NSString *app;
    NSSet<NSString *> *allowedHidden; /* lowercased hidden IDs */
}
@end
@implementation BloodPinnedApp
@end

static BOOL read_u32_le(const uint8_t *buf, size_t len, size_t *off, uint32_t *out) {
    if (len - *off < 4) return NO;
    const uint8_t *p = buf + *off;
    *out = (uint32_t)p[0] | ((uint32_t)p[1] << 8) | ((uint32_t)p[2] << 16) | ((uint32_t)p[3] << 24);
    *off += 4;
    return YES;
}

static BOOL read_u64_le(const uint8_t *buf, size_t len, size_t *off, uint64_t *out) {
    uint32_t lo = 0, hi = 0;
    if (!read_u32_le(buf, len, off, &lo) || !read_u32_le(buf, len, off, &hi)) return NO;
    *out = ((uint64_t)hi << 32) | (uint64_t)lo;
    return YES;
}

static NSString *read_utf8_field(const uint8_t *buf, size_t len, size_t *off, uint32_t maxLen) {
    uint32_t n = 0;
    if (!read_u32_le(buf, len, off, &n) || n > maxLen || len - *off < n) return nil;
    if (n == 0) return @"";
    if (memchr(buf + *off, 0, n) != NULL) return nil;
    NSString *s = [[NSString alloc] initWithBytes:buf + *off length:n encoding:NSUTF8StringEncoding];
    *off += n;
    return s;
}

/* Strictly decode the length-prefixed pinned-process allowlist from Blood.
 * Fails closed (returns nil) on empty, truncated, malformed, or duplicate PIDs. */
static NSDictionary<NSNumber *, BloodPinnedApp *> *parse_pinned_apps(const uint8_t *buf, size_t len) {
    if (!buf || !len) return nil;
    size_t off = 0;
    NSMutableDictionary<NSNumber *, BloodPinnedApp *> *map = [NSMutableDictionary dictionary];
    while (off < len) {
        if (map.count >= MaxPinnedApps) return nil;
        uint32_t pid = 0, flags = 0, allowCount = 0;
        uint64_t startSec = 0, startUsec = 0;
        if (!read_u32_le(buf, len, &off, &pid) || pid == 0 || pid > (uint32_t)INT32_MAX) return nil;
        if (!read_u32_le(buf, len, &off, &flags) || (flags & ~PinnedFlagAllowBundleless) != 0) return nil;
        if (!read_u64_le(buf, len, &off, &startSec) || startSec == 0) return nil;
        if (!read_u64_le(buf, len, &off, &startUsec)) return nil;
        NSString *bundle = read_utf8_field(buf, len, &off, MaxAppText);
        NSString *app = read_utf8_field(buf, len, &off, MaxAppText);
        if (!bundle || !app || (!bundle.length && !app.length)) return nil;
        if (!read_u32_le(buf, len, &off, &allowCount) || allowCount > MaxPinnedAllowed) return nil;
        NSMutableSet<NSString *> *allowed = [NSMutableSet setWithCapacity:allowCount];
        for (uint32_t i = 0; i < allowCount; ++i) {
            NSString *hid = read_utf8_field(buf, len, &off, MaxAppText);
            if (!hid || !hid.length) return nil;
            [allowed addObject:hid.lowercaseString];
        }
        NSNumber *key = @((pid_t)pid);
        if (map[key]) return nil;
        BloodPinnedApp *entry = [BloodPinnedApp new];
        entry->pid = (pid_t)pid;
        entry->startSec = startSec;
        entry->startUsec = startUsec;
        entry->allowBundleless = (flags & PinnedFlagAllowBundleless) != 0;
        entry->bundle = bundle;
        entry->app = app;
        entry->allowedHidden = allowed;
        map[key] = entry;
    }
    return map.count ? map : nil;
}

/* Exact, literal identity check for a candidate process against its pinned entry. */
static BOOL pinned_identity_matches(BloodPinnedApp *p, uint64_t startSec, uint64_t startUsec,
                                    NSString *actualBundle, NSString *actualName,
                                    BOOL hitGuarded, BOOL hasHidden) {
    if (!p || startSec == 0) return NO;
    if (p->startSec != startSec || p->startUsec != startUsec) return NO;
    NSString *b = actualBundle ?: @"";
    NSString *n = actualName ?: @"";
    if (![p->bundle isEqualToString:b] || ![p->app isEqualToString:n]) return NO;
    if (hasHidden && !b.length && (hitGuarded || !p->allowBundleless)) return NO;
    return YES;
}

/* Hidden bundle IDs in `bundles` that apply to `p` (excluding only IDs Blood
 * explicitly verified `p` is allowed to capture). */
static NSSet<NSString *> *effective_hidden_for_pinned(NSSet<NSString *> *bundles, BloodPinnedApp *p) {
    if (!bundles.count) return nil;
    if (!p || !p->allowedHidden.count) return bundles;
    NSMutableSet<NSString *> *rem = [NSMutableSet setWithCapacity:bundles.count];
    for (NSString *h in bundles) {
        if (![p->allowedHidden containsObject:h.lowercaseString]) [rem addObject:h];
    }
    return rem.count ? rem : nil;
}

static NSString *pick_localized_name(NSDictionary *dict) {
    if (![dict isKindOfClass:NSDictionary.class] || !dict.count) return nil;
    NSMutableArray<NSString *> *keys = [NSMutableArray arrayWithCapacity:dict.count];
    for (id k in dict) {
        if ([k isKindOfClass:NSString.class]) [keys addObject:k];
    }
    if (!keys.count) return nil;
    [keys sortUsingSelector:@selector(compare:)];
    NSArray<NSString *> *preferred = [NSBundle preferredLocalizationsFromArray:keys];
    for (NSString *k in preferred) {
        id v = dict[k];
        if ([v isKindOfClass:NSString.class] &&
            [(NSString *)v stringByTrimmingCharactersInSet:NSCharacterSet.whitespaceAndNewlineCharacterSet].length)
            return v;
    }
    id en = dict[@"en_US"];
    if ([en isKindOfClass:NSString.class] &&
        [(NSString *)en stringByTrimmingCharactersInSet:NSCharacterSet.whitespaceAndNewlineCharacterSet].length)
        return en;
    for (NSString *k in keys) {
        id v = dict[k];
        if ([v isKindOfClass:NSString.class] &&
            [(NSString *)v stringByTrimmingCharactersInSet:NSCharacterSet.whitespaceAndNewlineCharacterSet].length)
            return v;
    }
    return nil;
}

/* Query a display's localized name without linking AppKit (isocastd is headless
 * and runs no AppKit main loop). Keeps names of still-online displays cached
 * across sleep, matching Rust's devices.rs. */
static NSString *query_display_localized_name(CGDirectDisplayID displayId, CFUUIDRef uuid) {
    typedef CFDictionaryRef (*CoreDisplayInfoFn)(uint32_t);
    static CoreDisplayInfoFn cdInfo = NULL;
    static dispatch_once_t once;
    dispatch_once(&once, ^{
        cdInfo = (CoreDisplayInfoFn)dlsym(RTLD_DEFAULT, "CoreDisplay_DisplayCreateInfoDictionary");
    });
    if (cdInfo) {
        CFDictionaryRef info = cdInfo(displayId);
        if (info) {
            NSString *name = pick_localized_name(((__bridge NSDictionary *)info)[@"DisplayProductName"]);
            CFRelease(info);
            if (name.length) return name;
        }
    }
    if (uuid) {
        CFDictionaryRef cs = ColorSyncDeviceCopyDeviceInfo(kColorSyncDisplayDeviceClass, uuid);
        if (cs) {
            NSDictionary *d = (__bridge NSDictionary *)cs;
            id desc = d[(__bridge id)kColorSyncDeviceDescription];
            NSString *name = nil;
            if ([desc isKindOfClass:NSString.class] &&
                [(NSString *)desc stringByTrimmingCharactersInSet:NSCharacterSet.whitespaceAndNewlineCharacterSet].length) {
                name = desc;
            } else {
                name = pick_localized_name(d[(__bridge id)kColorSyncDeviceDescriptions]);
            }
            CFRelease(cs);
            if (name.length) return name;
        }
    }
    return nil;
}

static NSString *cached_display_name(CGDirectDisplayID id, CFUUIDRef uuid) {
    static os_unfair_lock lock = OS_UNFAIR_LOCK_INIT;
    static NSMutableDictionary<NSNumber *, NSString *> *cache = nil;
    NSString *fresh = query_display_localized_name(id, uuid);
    CGDirectDisplayID online[64];
    uint32_t onlineCount = 0;
    BOOL onlineOk = CGGetOnlineDisplayList(64, online, &onlineCount) == kCGErrorSuccess;
    os_unfair_lock_lock(&lock);
    if (!cache) cache = [NSMutableDictionary dictionary];
    if (fresh.length) cache[@(id)] = [fresh copy];
    if (onlineOk) {
        NSMutableArray<NSNumber *> *stale = [NSMutableArray array];
        for (NSNumber *k in cache) {
            CGDirectDisplayID cid = k.unsignedIntValue;
            BOOL keep = NO;
            for (uint32_t i = 0; i < onlineCount; ++i) {
                if (online[i] == cid) { keep = YES; break; }
            }
            if (!keep) [stale addObject:k];
        }
        [cache removeObjectsForKeys:stale];
    }
    NSString *out = cache[@(id)];
    os_unfair_lock_unlock(&lock);
    return out;
}

static NSString *display_uuid_string(CGDirectDisplayID id, CFUUIDRef *outUuid) {
    CFUUIDRef uuid = CGDisplayCreateUUIDFromDisplayID(id);
    if (outUuid) *outUuid = uuid;
    if (!uuid) return @"";
    CFStringRef str = CFUUIDCreateString(NULL, uuid);
    if (!outUuid) CFRelease(uuid);
    if (!str) return @"";
    NSString *res = [(__bridge NSString *)str copy];
    CFRelease(str);
    return res ?: @"";
}

static BOOL display_matches_uid(SCDisplay *d, NSString *uid) {
    if (!d || !uid.length) return NO;
    if ([uid isEqualToString:@(d.displayID).stringValue]) return YES;
    NSString *uuid = display_uuid_string(d.displayID, NULL);
    return uuid.length && [uuid caseInsensitiveCompare:uid] == NSOrderedSame;
}

static BOOL native_display_size(CGDirectDisplayID display, uint32_t *outW, uint32_t *outH) {
    CFArrayRef modes = CGDisplayCopyAllDisplayModes(display, NULL);
    if (!modes) return NO;
    CFIndex count = CFArrayGetCount(modes);
    BOOL found = NO;
    for (CFIndex i = 0; i < count; ++i) {
        CGDisplayModeRef mode = (CGDisplayModeRef)CFArrayGetValueAtIndex(modes, i);
        if ((CGDisplayModeGetIOFlags(mode) & NativeModeFlag) != 0) {
            size_t pw = CGDisplayModeGetPixelWidth(mode);
            size_t ph = CGDisplayModeGetPixelHeight(mode);
            if (pw >= 2 && ph >= 2 && pw <= 32768 && ph <= 32768) {
                *outW = (uint32_t)pw;
                *outH = (uint32_t)ph;
                found = YES;
                break;
            }
        }
    }
    CFRelease(modes);
    return found;
}

static BOOL parse_window_uid(NSString *uid, CGWindowID *outId) {
    if (![uid hasPrefix:@"window:"]) return NO;
    NSString *rest = [uid substringFromIndex:7];
    if (!rest.length || rest.length > 10) return NO;
    uint64_t val = 0;
    for (NSUInteger i = 0; i < rest.length; ++i) {
        unichar c = [rest characterAtIndex:i];
        if (c < '0' || c > '9') return NO;
        val = val * 10 + (uint64_t)(c - '0');
        if (val > UINT32_MAX) return NO;
    }
    if (val == 0) return NO;
    *outId = (CGWindowID)val;
    return YES;
}

static SCShareableContent *content_with(BOOL onScreenOnly) {
    if (!CGPreflightScreenCaptureAccess()) return nil;
    dispatch_semaphore_t done = dispatch_semaphore_create(0);
    __block SCShareableContent *result;
    [SCShareableContent getShareableContentExcludingDesktopWindows:YES onScreenWindowsOnly:onScreenOnly
        completionHandler:^(SCShareableContent *value, NSError *error) {
            if (!error) result = value;
            dispatch_semaphore_signal(done);
        }];
    if (dispatch_semaphore_wait(done, dispatch_time(DISPATCH_TIME_NOW, 2 * NSEC_PER_SEC))) return nil;
    return result;
}

static void refresh(Device *d, double fps) {
    if (!(fps > 0 && fps <= 1000)) fps = 60;
    double ntsc = round(fps * 1001 / 1000) * 1000;
    if (fabs(fps * 1001 - ntsc) < 0.6) {
        d->num = (uint32_t)ntsc; d->den = 1001;
    } else {
        d->num = (uint32_t)llround(fps * 1000000); d->den = 1000000;
    }
}

static uint32_t even_dim(uint32_t v, BOOL yuv) {
    if (!yuv) return v ? v : 2u;
    return v >= 2u ? (v & ~1u) : 2u;
}

/* Populate active displays, main display first, with decimal CG display IDs
 * (interchangeable with display.calayer), ColorSync UUIDs, and localized names.
 * Never calls SCShareableContent. */
static int32_t fill_displays(Device *out, size_t cap) {
    CGDirectDisplayID raw[64];
    uint32_t n = 0;
    if (CGGetActiveDisplayList(64, raw, &n) != kCGErrorSuccess) return -1;
    if (n > cap) return -3;
    BOOL isMain[64];
    for (uint32_t i = 0; i < n; ++i) isMain[i] = CGDisplayIsMain(raw[i]) != 0;
    CGDirectDisplayID ids[64];
    uint32_t k = 0;
    for (uint32_t i = 0; i < n; ++i) if (isMain[i]) ids[k++] = raw[i];
    for (uint32_t i = 0; i < n; ++i) if (!isMain[i]) ids[k++] = raw[i];
    for (uint32_t i = 0; i < n; ++i) {
        CGDirectDisplayID id = ids[i];
        Device *d = out + i;
        *d = (Device){0};
        d->idLen = text(@(id).stringValue, d->uid, sizeof d->uid);
        CFUUIDRef uuidRef = NULL;
        NSString *uuidStr = display_uuid_string(id, &uuidRef);
        d->uuidLen = text(uuidStr, d->uuid, sizeof d->uuid);
        NSString *label = cached_display_name(id, uuidRef);
        if (uuidRef) CFRelease(uuidRef);
        if (!label.length) label = [NSString stringWithFormat:@"Display %u", i + 1];
        d->nameLen = text(label, d->name, sizeof d->name);
        if (!d->nameLen) {
            NSString *fallback = [NSString stringWithFormat:@"Display %u", i + 1];
            d->nameLen = text(fallback, d->name, sizeof d->name);
        }
        d->flags = (CGDisplayIsMain(id) ? 1u : 0u) | (CGDisplayIsBuiltin(id) ? 4u : 0u);
        CGDisplayModeRef mode = CGDisplayCopyDisplayMode(id);
        if (!native_display_size(id, &d->width, &d->height)) {
            d->width = (uint32_t)(mode ? CGDisplayModeGetPixelWidth(mode) : CGDisplayPixelsWide(id));
            d->height = (uint32_t)(mode ? CGDisplayModeGetPixelHeight(mode) : CGDisplayPixelsHigh(id));
        }
        refresh(d, mode ? CGDisplayModeGetRefreshRate(mode) : 0);
        if (mode) CGDisplayModeRelease(mode);
    }
    return (int32_t)n;
}

int32_t blood_sck_list_displays(Device *out, size_t cap) {
    @autoreleasepool {
        return fill_displays(out, cap);
    }
}

/* Decimal CG display IDs are interchangeable with display.calayer screen IDs.
 * The optional SC query never gates basic display enumeration. */
int32_t blood_sck_list_devices(Device *out, size_t cap) {
    @autoreleasepool {
        int32_t dn = fill_displays(out, cap);
        if (dn < 0) return dn;
        uint32_t n = (uint32_t)dn;
        pid_t own = getpid(), owner = own;
        if (responsibility_get_pid_responsible_for_pid)
            owner = responsibility_get_pid_responsible_for_pid(own);
        for (SCWindow *w in content_with(NO).windows) {
            if (!w.windowID || w.windowLayer != 0 || CGRectIsEmpty(w.frame)) continue;
            SCRunningApplication *app = w.owningApplication;
            if (!app || app.processID <= 0 || app.processID == own ||
                (owner > 0 && app.processID == owner)) continue;
            if (n >= cap) return -3;
            Device *d = out + n++;
            *d = (Device){0};
            d->flags = 2;
            d->pid = (uint32_t)app.processID;
            NSString *uid = [@"window:" stringByAppendingString:@(w.windowID).stringValue];
            NSString *name = w.title.length ? w.title : app.applicationName;
            NSString *bundle = effective_bundle_id(app);
            d->idLen = text(uid, d->uid, sizeof d->uid);
            d->nameLen = text(name, d->name, sizeof d->name);
            d->bundleLen = text(bundle, d->bundle, sizeof d->bundle);
            d->appLen = text(app.applicationName, d->app, sizeof d->app);
            d->width = (uint32_t)ceil(w.frame.size.width);
            d->height = (uint32_t)ceil(w.frame.size.height);
            refresh(d, 60);
        }
        return (int32_t)n;
    }
}

int32_t blood_sck_list_applications(RunningApp *out, size_t cap) {
    @autoreleasepool {
        SCShareableContent *list = content_with(YES);
        if (!list) return -4;
        uint32_t n = 0;
        for (SCRunningApplication *app in list.applications) {
            if (!app || app.processID <= 0) continue;
            uint64_t startSec = 0, startUsec = 0;
            if (!proc_start_time(app.processID, &startSec, &startUsec)) continue;
            BOOL isDirect = NO, hitGuarded = NO;
            NSString *bundle = effective_bundle_id_ex(app, &isDirect, &hitGuarded);
            NSString *name = app.applicationName ?: @"";
            if (!bundle.length && !name.length) continue;
            if (n >= cap) return -3;
            RunningApp tmp = (RunningApp){0};
            tmp.startSec = startSec;
            tmp.startUsec = startUsec;
            tmp.pid = (uint32_t)app.processID;
            tmp.flags = (isDirect ? AppFlagDirectBundle : 0u) | (hitGuarded ? AppFlagGuardedPath : 0u);
            tmp.bundleLen = text(bundle, tmp.bundle, sizeof tmp.bundle);
            tmp.appLen = text(name, tmp.app, sizeof tmp.app);
            /* Fail closed on oversized strings: never emit a blanked identity. */
            if ((bundle.length && !tmp.bundleLen) || (name.length && !tmp.appLen)) continue;
            out[n++] = tmp;
        }
        return (int32_t)n;
    }
}

@interface BloodSCKSource : NSObject <SCStreamOutput, SCStreamDelegate> {
@public
    uint64_t handle, epoch, lastUpdate;
    uint16_t bank, capacity, head, count, fifo[Slots];
    Slot slots[Slots];
    OSType format;
    CMTime interval, cutoff;
    Health health;
    BOOL closed, paused, disconnected, gap;
    dispatch_queue_t queue;
    SCStream *capture;
    uint16_t borrowed;
    CVPixelBufferPoolRef pool;
    VTPixelTransferSessionRef transfer;
    BoundProc *appProcs;
    uint32_t appProcCount;
}
- (void)disconnect;
- (void)discardQueued;
- (void)stop;
@end

/* Slots survive reopen in the generation table only. Never reissue an old token. */
static BloodSCKSource *sources[Slots];
static uint32_t generations[Slots][Slots], incarnations[Slots];

static BloodSCKSource *lookup(uint64_t key) {
    uint32_t index = (uint32_t)key;
    if (index >= Slots) return nil;
    @synchronized (BloodSCKSource.class) {
        BloodSCKSource *s = sources[index];
        return s && s->handle == key ? s : nil;
    }
}

static BloodSCKSource *reserve(uint16_t capacity, OSType format, CMTime interval, uint64_t epoch) {
    if (!capacity || capacity > Slots) return nil;
    @synchronized (BloodSCKSource.class) {
        for (uint32_t i = 0; i < Slots; ++i) {
            if (sources[i] || incarnations[i] == UINT32_MAX) continue;
            int rc = blood_iosurf_alloc_bank(FirstBank + i, capacity, 0, 0, 0, External);
            if (rc == -2) continue;
            if (rc) return nil;
            BloodSCKSource *s = [BloodSCKSource new];
            s->handle = ((uint64_t)++incarnations[i] << 32) | i;
            s->bank = FirstBank + i;
            s->capacity = capacity;
            s->format = format;
            s->interval = interval;
            s->epoch = epoch;
            s->lastUpdate = clock_gettime_nsec_np(CLOCK_MONOTONIC);
            s->queue = dispatch_queue_create("blood.capture.sck", DISPATCH_QUEUE_SERIAL);
            sources[i] = s;
            return s;
        }
        return nil;
    }
}

static void unbind(BloodSCKSource *s, Slot *slot) {
    blood_iosurf_unbind(slot->sample.token);
    if (slot->borrowed) --s->borrowed;
    *slot = (Slot){0};
}

/* Keep four of the stream's eight buffers available to the producer. The
 * pool caps outstanding copies, including any still retained downstream. */
static CVPixelBufferRef spill(BloodSCKSource *s, CVPixelBufferRef src) {
    if (s->capacity <= 4) return NULL;
    if (!s->transfer && VTPixelTransferSessionCreate(NULL, &s->transfer)) return NULL;
    if (!s->pool) {
        NSDictionary *attrs = @{
            (id)kCVPixelBufferWidthKey: @(CVPixelBufferGetWidth(src)),
            (id)kCVPixelBufferHeightKey: @(CVPixelBufferGetHeight(src)),
            (id)kCVPixelBufferPixelFormatTypeKey: @(s->format),
            (id)kCVPixelBufferIOSurfacePropertiesKey: @{}
        };
        if (CVPixelBufferPoolCreate(NULL, NULL, (__bridge CFDictionaryRef)attrs, &s->pool)) return NULL;
    }
    NSDictionary *limit = @{(id)kCVPixelBufferPoolAllocationThresholdKey: @(s->capacity - 4)};
    CVPixelBufferRef dst = NULL;
    if (CVPixelBufferPoolCreatePixelBufferWithAuxAttributes(NULL, s->pool,
        (__bridge CFDictionaryRef)limit, &dst)) return NULL;
    if (CVPixelBufferGetWidth(dst) != CVPixelBufferGetWidth(src) ||
        CVPixelBufferGetHeight(dst) != CVPixelBufferGetHeight(src) ||
        VTPixelTransferSessionTransferImage(s->transfer, src, dst)) {
        CVPixelBufferRelease(dst);
        return NULL;
    }
    CVBufferPropagateAttachments(src, dst);
    return dst;
}
/* Serial delegate queue. Leased slots cannot be recycled by a cut or pause. */
static void on_sample_buffer(BloodSCKSource *s, CMSampleBufferRef buffer) {
    if (!buffer || !CMSampleBufferIsValid(buffer) || !CMSampleBufferDataIsReady(buffer)) return;
    CVPixelBufferRef pb = CMSampleBufferGetImageBuffer(buffer);
    CMTime pts = CMSampleBufferGetPresentationTimeStamp(buffer);

    @synchronized (s) {
        if (s->closed || s->paused || s->health.offline) return;
        if (!pb || CVPixelBufferGetPixelFormatType(pb) != s->format ||
            !CVPixelBufferGetIOSurface(pb) || !CMTIME_IS_NUMERIC(pts) ||
            (CMTIME_IS_VALID(s->cutoff) && CMTimeCompare(pts, s->cutoff) < 0)) {
            ++s->health.dropped; s->gap = YES; return;
        }
        uint32_t *gen = generations[s->bank - FirstBank];
        uint16_t i = 0;
        while (i < s->capacity && (s->slots[i].sample.token || gen[i] == UINT32_MAX)) ++i;
        if (i == s->capacity) { ++s->health.dropped; s->gap = YES; return; }
        uint64_t token = ((uint64_t)s->bank << 48) | ((uint64_t)i << 32) | ++gen[i];
        bool borrow = s->borrowed < 4;
        CVPixelBufferRef image = borrow ? pb : spill(s, pb);
        int rc = image ? blood_iosurf_bind_external(token, image) : -1;
        if (!borrow && image) CVPixelBufferRelease(image);
        if (rc) { ++s->health.dropped; s->gap = YES; return; }
        CMTime duration = CMSampleBufferGetDuration(buffer);
        if (!CMTIME_IS_NUMERIC(duration) || duration.value <= 0) duration = s->interval;
        Slot *slot = &s->slots[i];
        slot->sample = (Sample){token, s->epoch,
            CMTimeConvertScale(pts, Ticks, kCMTimeRoundingMethod_RoundTowardNegativeInfinity).value,
            CMTimeConvertScale(duration, Ticks, kCMTimeRoundingMethod_RoundTowardNegativeInfinity).value,
            (uint32_t)CVPixelBufferGetWidth(pb), (uint32_t)CVPixelBufferGetHeight(pb), s->gap};
        slot->queued = true;
    slot->borrowed = borrow;
    if (borrow) ++s->borrowed;
        s->fifo[(s->head + s->count++) % Slots] = i;
        s->gap = NO;
        ++s->health.captured;
        s->health.last = slot->sample.pts;
        s->lastUpdate = clock_gettime_nsec_np(CLOCK_MONOTONIC);
    }
}

@implementation BloodSCKSource
- (void)discardQueued {
    while (count) {
        unbind(self, &slots[fifo[head]]);
        head = (head + 1) % Slots;
        --count;
        ++health.dropped;
    }
    gap = YES;
}
- (void)disconnect {
    @synchronized (self) {
        if (closed || health.offline) return;
        [self discardQueued];
        health.offline = 1;
        disconnected = YES;
    }
}
- (void)stream:(SCStream *)stream didOutputSampleBuffer:(CMSampleBufferRef)buffer
        ofType:(SCStreamOutputType)type {
    @autoreleasepool {
        if (type != SCStreamOutputTypeScreen) return;
        NSArray *info = (__bridge NSArray *)CMSampleBufferGetSampleAttachmentsArray(buffer, false);
        NSNumber *status = info.firstObject[SCStreamFrameInfoStatus];
        if (status.integerValue == SCFrameStatusStopped) { [self disconnect]; return; }
        if (status && status.integerValue != SCFrameStatusComplete) return;
        on_sample_buffer(self, buffer);
    }
}
- (void)stream:(SCStream *)stream didStopWithError:(NSError *)error { [self disconnect]; }
- (void)stop {
    if (capture) {
        dispatch_semaphore_t done = dispatch_semaphore_create(0);
        [capture removeStreamOutput:self type:SCStreamOutputTypeScreen error:NULL];
        [capture stopCaptureWithCompletionHandler:^(NSError *error) {
            (void)error;
            dispatch_semaphore_signal(done);
        }];
        dispatch_semaphore_wait(done, dispatch_time(DISPATCH_TIME_NOW, 2 * NSEC_PER_SEC));
        capture = nil;
    }
    if (transfer) { VTPixelTransferSessionInvalidate(transfer); CFRelease(transfer); transfer = NULL; }
    if (pool) { CVPixelBufferPoolRelease(pool); pool = NULL; }
    if (appProcs) { free(appProcs); appProcs = NULL; appProcCount = 0; }
}
- (void)dealloc {
    if (appProcs) { free(appProcs); appProcs = NULL; }
}
@end

int32_t blood_sck_poll(uint64_t key, Sample *out) {
    @autoreleasepool {
        BloodSCKSource *s = lookup(key);
        if (!s || !out) return -1;
        @synchronized (s) {
            if (s->closed) return -1;
            if (s->disconnected) { s->disconnected = NO; return 2; }
            if (!s->count || s->paused) return 0;
            Slot *slot = &s->slots[s->fifo[s->head]];
            s->head = (s->head + 1) % Slots;
            --s->count;
            slot->queued = false;
            *out = slot->sample;
            return 1;
        }
    }
}

int32_t blood_sck_release(uint64_t key, uint64_t token) {
    @autoreleasepool {
        BloodSCKSource *s = lookup(key);
        if (!s) return -1;
        @synchronized (s) {
            uint16_t i = token >> 32;
            if (s->closed) return -1;
            if (!token || i >= s->capacity || s->slots[i].queued ||
                s->slots[i].sample.token != token) return -2;
            unbind(s, &s->slots[i]);
            return 0;
        }
    }
}

int32_t blood_sck_health(uint64_t key, Health *out) {
    @autoreleasepool {
        BloodSCKSource *s = lookup(key);
        if (!s || !out) return -1;
        @synchronized (s) {
            if (s->closed) return -1;
            if (s->appProcCount > 0 && !s->health.offline) {
                BOOL alive = NO;
                for (uint32_t i = 0; i < s->appProcCount; ++i) {
                    uint64_t sec = 0, usec = 0;
                    if (proc_start_time(s->appProcs[i].pid, &sec, &usec) &&
                        sec == s->appProcs[i].startSec && usec == s->appProcs[i].startUsec) {
                        alive = YES;
                        break;
                    }
                }
                if (!alive) {
                    [s discardQueued];
                    s->health.offline = 1;
                    s->disconnected = YES;
                }
            }
            *out = s->health;
            uint64_t elapsed = clock_gettime_nsec_np(CLOCK_MONOTONIC) - s->lastUpdate;
            out->stale = (uint32_t)MIN(elapsed / NSEC_PER_MSEC, UINT32_MAX);
            return 0;
        }
    }
}

/* A queue barrier orders the cut after callbacks already submitted. Reject
 * old host timestamps too: the framework may deliver a pre-cut image later. */
static int32_t cut(uint64_t key, uint64_t epoch, int pause) {
    @autoreleasepool {
        BloodSCKSource *s = lookup(key);
        if (!s) return -1;
        CMTime now = CMClockGetTime(CMClockGetHostTimeClock());
        __block int rc = 0;
        dispatch_sync(s->queue, ^{
            @synchronized (s) {
                if (s->closed) { rc = -1; return; }
                if (pause < 0) {
                    if (epoch <= s->epoch) return;
                    s->epoch = epoch;
                } else {
                    if (s->paused == (pause != 0)) return;
                    s->paused = pause != 0;
                }
                s->cutoff = now;
                [s discardQueued];
            }
        });
        return rc;
    }
}

int32_t blood_sck_set_epoch(uint64_t key, uint64_t epoch) { return cut(key, epoch, -1); }
int32_t blood_sck_set_paused(uint64_t key, uint32_t paused) { return cut(key, 0, !!paused); }

void blood_sck_close(uint64_t key) {
    @autoreleasepool {
        BloodSCKSource *s = lookup(key);
        if (!s) return;
        @synchronized (s) {
            if (s->closed) return;
            s->closed = YES;
            for (uint16_t i = 0; i < s->capacity; ++i)
                if (s->slots[i].sample.token) unbind(s, &s->slots[i]);
            s->count = 0;
        }
        [s stop];
        @synchronized (BloodSCKSource.class) {
            blood_iosurf_free_bank(s->bank);
            sources[s->bank - FirstBank] = nil;
        }
    }
}

/* Pure admission check for one candidate process in mode == 2 (application).
 * `selfHidden` / `respHidden` are evaluated against effective_hidden_for_pinned. */
static BOOL pinned_candidate_admitted(BloodPinnedApp *p, pid_t pid, pid_t resp,
                                      BOOL excludeSelf, pid_t own, pid_t owner,
                                      uint64_t startSec, uint64_t startUsec,
                                      NSString *actualBundle, NSString *actualName,
                                      BOOL hitGuarded, NSSet<NSString *> *bundles,
                                      BOOL selfHidden, BOOL respHidden) {
    if (!p || pid <= 0 || p->pid != pid) return NO;
    if (excludeSelf) {
        if (pid == own || (owner > 0 && pid == owner)) return NO;
        if (resp > 0 && (resp == own || (owner > 0 && resp == owner))) return NO;
    }
    if (!pinned_identity_matches(p, startSec, startUsec, actualBundle, actualName,
                                 hitGuarded, bundles.count > 0))
        return NO;
    if (selfHidden || respHidden) return NO;
    return YES;
}

static SCContentFilter *filterFor(SCShareableContent *list, NSString *uid, uint32_t mode,
                                  BOOL excludeSelf, NSSet<NSString *> *bundles,
                                  NSString *expectedOwner, uint32_t expectedPid,
                                  NSDictionary<NSNumber *, BloodPinnedApp *> *pinned,
                                  BoundProc **outProcs, uint32_t *outProcCount,
                                  CGDirectDisplayID *outDisplayId) {
    if (outProcs) *outProcs = NULL;
    if (outProcCount) *outProcCount = 0;
    if (outDisplayId) *outDisplayId = 0;
    pid_t own = getpid(), owner = own;
    if (excludeSelf && responsibility_get_pid_responsible_for_pid)
        owner = responsibility_get_pid_responsible_for_pid(own);
    if (mode == 1) {
        CGWindowID target = 0;
        if (!parse_window_uid(uid, &target)) return nil;
        SCWindow *matched = nil;
        NSUInteger hits = 0;
        for (SCWindow *w in list.windows) {
            if (w.windowID != target) continue;
            matched = w;
            ++hits;
        }
        if (hits != 1 || !matched || matched.windowLayer != 0 || CGRectIsEmpty(matched.frame))
            return nil;
        SCRunningApplication *app = matched.owningApplication;
        if (!app || app.processID <= 0) return nil;
        if (excludeSelf && (app.processID == own || (owner > 0 && app.processID == owner)))
            return nil;
        if (app_bundle_is_hidden(app.processID, app.bundleIdentifier, bundles))
            return nil;
        if (expectedPid != 0 && (uint32_t)app.processID != expectedPid) return nil;
        if (expectedOwner.length) {
            NSString *actual = effective_bundle_id(app);
            if (!actual.length || [expectedOwner caseInsensitiveCompare:actual] != NSOrderedSame)
                return nil;
        }
        return [[SCContentFilter alloc] initWithDesktopIndependentWindow:matched];
    }

    if (mode == 2) {
        if (!pinned.count) return nil;
        SCDisplay *targetDisplay = nil;
        for (SCDisplay *d in list.displays) {
            if (display_matches_uid(d, uid)) { targetDisplay = d; break; }
        }
        if (!targetDisplay) return nil;
        NSMutableDictionary<NSNumber *, NSString *> *directByPid = [NSMutableDictionary dictionary];
        if (bundles.count) {
            for (SCRunningApplication *app in list.applications) {
                if (app && app.processID > 0 && app.bundleIdentifier.length)
                    directByPid[@(app.processID)] = app.bundleIdentifier;
            }
        }
        BoundProc *procs = (BoundProc *)calloc(pinned.count, sizeof(BoundProc));
        if (!procs) return nil;
        uint32_t procCount = 0;
        NSMutableSet<NSNumber *> *seen = [NSMutableSet setWithCapacity:pinned.count];
        NSMutableArray<SCRunningApplication *> *matched = [NSMutableArray array];
        for (SCRunningApplication *app in list.applications) {
            if (!app || app.processID <= 0) continue;
            pid_t pid = app.processID;
            NSNumber *pidKey = @(pid);
            BloodPinnedApp *p = pinned[pidKey];
            if (!p || [seen containsObject:pidKey]) continue;
            uint64_t startSec = 0, startUsec = 0;
            if (!proc_start_time(pid, &startSec, &startUsec)) continue;
            BOOL isDirect = NO, hitGuarded = NO;
            NSString *bundle = effective_bundle_id_ex(app, &isDirect, &hitGuarded);
            NSString *name = app.applicationName ?: @"";
            pid_t resp = responsibility_get_pid_responsible_for_pid ?
                responsibility_get_pid_responsible_for_pid(pid) : pid;
            NSSet<NSString *> *rem = effective_hidden_for_pinned(bundles, p);
            BOOL selfHidden = rem.count && app_bundle_is_hidden(pid, app.bundleIdentifier, rem);
            BOOL respHidden = rem.count && resp > 0 && resp != pid &&
                app_bundle_is_hidden(resp, directByPid[@(resp)], rem);
            if (!pinned_candidate_admitted(p, pid, resp, excludeSelf, own, owner,
                                           startSec, startUsec, bundle, name,
                                           hitGuarded, bundles, selfHidden, respHidden))
                continue;
            [seen addObject:pidKey];
            [matched addObject:app];
            procs[procCount++] = (BoundProc){ pid, startSec, startUsec };
        }
        if (!matched.count) { free(procs); return nil; }
        if (outProcs) *outProcs = procs; else free(procs);
        if (outProcCount) *outProcCount = procCount;
        if (outDisplayId) *outDisplayId = targetDisplay.displayID;
        return [[SCContentFilter alloc] initWithDisplay:targetDisplay includingApplications:matched exceptingWindows:@[]];
    }

    if (mode != 0) return nil;
    NSMutableSet<NSNumber *> *excluded = [NSMutableSet set];
    if (excludeSelf) {
        [excluded addObject:@(own)];
        if (owner > 0) [excluded addObject:@(owner)];
    }
    for (SCRunningApplication *app in list.applications) {
        if (app_bundle_is_hidden(app.processID, app.bundleIdentifier, bundles) && app.processID > 0)
            [excluded addObject:@(app.processID)];
    }
    NSMutableArray<SCRunningApplication *> *hidden = [NSMutableArray array];
    for (SCRunningApplication *app in list.applications) {
        pid_t pid = app.processID;
        pid_t resp = excluded.count && responsibility_get_pid_responsible_for_pid ?
            responsibility_get_pid_responsible_for_pid(pid) : pid;
        if ([excluded containsObject:@(pid)] || [excluded containsObject:@(resp)]) {
            [hidden addObject:app];
            [excluded addObject:@(pid)];
        }
    }
    for (SCDisplay *d in list.displays)
        if (display_matches_uid(d, uid)) {
            if (outDisplayId) *outDisplayId = d.displayID;
            if (bundles.count) {
                // A PID denylist becomes unsafe when an excluded app
                // relaunches. Only admit processes in this snapshot.
                NSMutableArray *visible = [NSMutableArray array];
                for (SCRunningApplication *app in list.applications)
                    if (app.bundleIdentifier.length && ![excluded containsObject:@(app.processID)])
                        [visible addObject:app];
                if (!visible.count) return nil;
                return [[SCContentFilter alloc] initWithDisplay:d includingApplications:visible exceptingWindows:@[]];
            }
            return [[SCContentFilter alloc] initWithDisplay:d excludingApplications:hidden exceptingWindows:@[]];
        }
    return nil;
}

int32_t blood_sck_open(const uint8_t *device, size_t len, uint32_t width, uint32_t height,
                       uint32_t num, uint32_t den, uint32_t format, uint16_t capacity, uint64_t epoch,
                       uint32_t mode, uint32_t excludeSelf, uint32_t cursor,
                       const uint8_t *excluded, size_t bytes,
                       const uint8_t *expectedOwner, size_t expectedOwnerLen,
                       uint32_t expectedPid,
                       const uint8_t *pinnedBuf, size_t pinnedLen,
                       uint64_t *key) {
    @autoreleasepool {
        BOOL exactSize = (mode & 4u) != 0;
        uint32_t kindMode = mode & 3u;
        if (!key || !len || !num || num > INT32_MAX || !den || !width || !height ||
            !capacity || capacity > Slots || (mode & ~7u) != 0 || kindMode > 2) return -2;
        mode = kindMode;
        if ((bytes && !excluded) || (expectedOwnerLen && !expectedOwner) ||
            (pinnedLen && !pinnedBuf)) return -2;
        NSDictionary<NSNumber *, BloodPinnedApp *> *pinned = nil;
        if (mode == 2) {
            pinned = parse_pinned_apps(pinnedBuf, pinnedLen);
            if (!pinned) return -2;
        } else if (pinnedLen != 0) {
            return -2;
        }
        NSString *uid = [[NSString alloc] initWithBytes:device length:len encoding:NSUTF8StringEncoding];
        NSString *ids = bytes ? [[NSString alloc] initWithBytes:excluded length:bytes encoding:NSUTF8StringEncoding] : @"";
        NSString *ownerStr = expectedOwnerLen ? [[NSString alloc] initWithBytes:expectedOwner length:expectedOwnerLen encoding:NSUTF8StringEncoding] : @"";
        if (!uid || !ids || !ownerStr) return -2;
        NSMutableSet<NSString *> *bundles = [NSMutableSet set];
        if (bytes) {
            for (NSString *entry in [ids componentsSeparatedByString:@"\n"]) {
                if (entry.length) [bundles addObject:entry];
            }
        }
        SCShareableContent *list = content_with(mode == 2);
        if (!list) return -4;
        BoundProc *appProcs = NULL;
        uint32_t appProcCount = 0;
        CGDirectDisplayID displayId = 0;
        SCContentFilter *filter = filterFor(list, uid, mode, excludeSelf != 0, bundles, ownerStr, expectedPid,
                                            pinned, &appProcs, &appProcCount, &displayId);
        if (!filter) { free(appProcs); return -1; }
        BOOL yuv = format != kCVPixelFormatType_32BGRA;
        uint32_t outW = width, outH = height;
        if (!exactSize) {
            if (mode == 1) {
                CGRect rect = filter.contentRect;
                float scale = filter.pointPixelScale;
                if (!isfinite(scale) || scale <= 0.0f) scale = 1.0f;
                double pw = rect.size.width * (double)scale;
                double ph = rect.size.height * (double)scale;
                if (isfinite(pw) && isfinite(ph) && pw > 0.0 && ph > 0.0 && pw <= 16384.0 && ph <= 16384.0) {
                    uint32_t rw = (uint32_t)llround(pw);
                    uint32_t rh = (uint32_t)llround(ph);
                    if (rw > 0 && rh > 0 && rw <= 16384 && rh <= 16384) {
                        outW = even_dim(rw, yuv);
                        outH = even_dim(rh, yuv);
                    }
                }
            } else {
                CGDirectDisplayID targetId = displayId;
                if (targetId == 0) {
                    for (SCDisplay *d in list.displays) {
                        if (display_matches_uid(d, uid)) { targetId = d.displayID; break; }
                    }
                }
                if (targetId != 0) {
                    uint32_t nw = 0, nh = 0;
                    if (!native_display_size(targetId, &nw, &nh)) {
                        CGDisplayModeRef dm = CGDisplayCopyDisplayMode(targetId);
                        nw = (uint32_t)(dm ? CGDisplayModeGetPixelWidth(dm) : CGDisplayPixelsWide(targetId));
                        nh = (uint32_t)(dm ? CGDisplayModeGetPixelHeight(dm) : CGDisplayPixelsHigh(targetId));
                        if (dm) CGDisplayModeRelease(dm);
                    }
                    if (nw > 0 && nh > 0 && nw <= 16384 && nh <= 16384) {
                        outW = even_dim(nw, yuv);
                        outH = even_dim(nh, yuv);
                    }
                }
            }
        }
        SCStreamConfiguration *cfg = [SCStreamConfiguration new];
        cfg.width = outW;
        cfg.height = outH;
        cfg.minimumFrameInterval = CMTimeMake(den, (int32_t)num);
        cfg.queueDepth = 8;
        cfg.showsCursor = cursor != 0;
        cfg.capturesAudio = NO;
        cfg.excludesCurrentProcessAudio = excludeSelf != 0;
        cfg.scalesToFit = mode == 1;
        cfg.preservesAspectRatio = YES;
        cfg.pixelFormat = format;
        cfg.colorSpaceName = kCGColorSpaceITUR_709;
        if (format != kCVPixelFormatType_32BGRA) cfg.colorMatrix = kCGDisplayStreamYCbCrMatrix_ITU_R_709_2;
        BloodSCKSource *s = reserve(capacity, format, cfg.minimumFrameInterval, epoch);
        if (!s) { free(appProcs); return -3; }
        if (mode == 2 && appProcCount > 0) {
            s->appProcs = appProcs;
            s->appProcCount = appProcCount;
            appProcs = NULL;
        }
        free(appProcs);
        s->capture = [[SCStream alloc] initWithFilter:filter configuration:cfg delegate:s];
        NSError *error = nil;
        if (![s->capture addStreamOutput:s type:SCStreamOutputTypeScreen sampleHandlerQueue:s->queue error:&error]) {
            blood_sck_close(s->handle);
            return -2;
        }
        dispatch_semaphore_t done = dispatch_semaphore_create(0);
        __block BOOL started = NO;
        [s->capture startCaptureWithCompletionHandler:^(NSError *err) {
            started = !err;
            dispatch_semaphore_signal(done);
        }];
        if (dispatch_semaphore_wait(done, dispatch_time(DISPATCH_TIME_NOW, 5 * NSEC_PER_SEC)) || !started) {
            blood_sck_close(s->handle);
            return -4;
        }
        *key = s->handle;
        return 0;
    }
}
