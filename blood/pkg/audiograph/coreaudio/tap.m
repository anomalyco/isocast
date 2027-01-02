// A tap-only private aggregate has no physical sub-device (in particular,
// it cannot bring up the input side of the default output). Its IOProc
// uses exactly the same bounded HAL ring and timestamps as a microphone.
// Process-list updates run on a dedicated high-QoS serial queue; any failure
// to refresh an exclusion fails closed rather than capturing the excluded app.
#import <Foundation/Foundation.h>
#import <CoreFoundation/CoreFoundation.h>
#import <CoreAudio/CoreAudio.h>
#import <CoreAudio/AudioHardwareTapping.h>
#import <CoreAudio/CATapDescription.h>
#import <dispatch/dispatch.h>
#include <libproc.h>
#include <os/lock.h>
#include <time.h>
#include <stdatomic.h>
#include <stdbool.h>
#include <stdint.h>
#include <stdlib.h>
#include <string.h>
#include <sys/stat.h>
#include <unistd.h>

extern pid_t responsibility_get_pid_responsible_for_pid(pid_t) __attribute__((weak_import));

enum { CA_OK = 0, CA_STALE = -1, CA_DEVICE = -2, CA_DISABLED = -3, CA_INVALID = -4, CA_CAPACITY = -5 };
enum { CA_BUNDLE_CACHE_MAX = 256, CA_MAX_SCAN_PIDS = 4096 };

typedef struct {
    uint32_t channels, rate, transport, input, preferred, hfp, pid, playing, rate_count, device_screen;
    uint32_t rates[16];
    char uid[512], name[512], bundle_id[512], model[256], manufacturer[256], channel_names[1024];
} Device;

static NSString *const ISOCAST_APP_BUNDLE = @"dev.isocast.app";

static bool ca_get(AudioObjectID id, UInt32 key, void *dst, UInt32 size, OSStatus *err_out) {
    AudioObjectPropertyAddress a = {key, kAudioObjectPropertyScopeGlobal, kAudioObjectPropertyElementMain};
    UInt32 n = size;
    OSStatus st = AudioObjectGetPropertyData(id, &a, 0, NULL, &n, dst);
    if (err_out) *err_out = st;
    return st == noErr && n == size;
}

static NSString *ca_string(AudioObjectID id, UInt32 key) {
    CFStringRef s = NULL;
    if (!ca_get(id, key, &s, sizeof(s), NULL) || !s) return @"";
    NSString *copy = [(__bridge NSString *)s copy];
    CFRelease(s);
    return copy ? copy : @"";
}

static pid_t ca_responsible(pid_t pid) {
    if (responsibility_get_pid_responsible_for_pid) {
        pid_t owner = responsibility_get_pid_responsible_for_pid(pid);
        if (owner > 0) return owner;
    }
    return pid;
}

static NSString *ca_executable(pid_t pid) {
    char buf[256];
    int n = proc_name(pid, buf, (uint32_t)sizeof(buf));
    if (n <= 0) return @"";
    if ((size_t)n >= sizeof(buf)) n = (int)(sizeof(buf) - 1);
    buf[n] = '\0';
    NSString *s = [NSString stringWithUTF8String:buf];
    return s ? s : @"";
}

static NSString *ca_pidpath(pid_t pid) {
    char buf[PROC_PIDPATHINFO_MAXSIZE];
    int n = proc_pidpath(pid, buf, (uint32_t)sizeof(buf));
    if (n <= 0) return @"";
    if ((size_t)n >= sizeof(buf)) n = (int)(sizeof(buf) - 1);
    buf[n] = '\0';
    NSString *s = [NSString stringWithUTF8String:buf];
    return s ? s : @"";
}

static bool ca_stat_plist(NSString *appDir, struct stat *st_out, NSString **path_out) {
    NSString *nested = [appDir stringByAppendingPathComponent:@"Contents/Info.plist"];
    const char *nc = nested.fileSystemRepresentation;
    if (nc && stat(nc, st_out) == 0 && S_ISREG(st_out->st_mode)) {
        if (path_out) *path_out = nested;
        return true;
    }
    NSString *flat = [appDir stringByAppendingPathComponent:@"Info.plist"];
    const char *fc = flat.fileSystemRepresentation;
    if (fc && stat(fc, st_out) == 0 && S_ISREG(st_out->st_mode)) {
        if (path_out) *path_out = flat;
        return true;
    }
    return false;
}

static NSString *ca_enclosing_app_bundle(NSString *path) {
    NSString *cur = path;
    NSString *fallback = @"";
    while (cur.length > 1) {
        if ([cur.pathExtension caseInsensitiveCompare:@"app"] == NSOrderedSame) {
            struct stat st;
            if (ca_stat_plist(cur, &st, NULL)) return cur;
            if (!fallback.length) fallback = cur;
        }
        NSString *parent = cur.stringByDeletingLastPathComponent;
        if ([parent isEqualToString:cur]) break;
        cur = parent;
    }
    return fallback;
}

static NSString *ca_dict_name(NSDictionary *dict) {
    if (![dict isKindOfClass:NSDictionary.class]) return @"";
    id disp = dict[@"CFBundleDisplayName"];
    if ([disp isKindOfClass:NSString.class] && [(NSString *)disp length]) return disp;
    id name = dict[@"CFBundleName"];
    if ([name isKindOfClass:NSString.class] && [(NSString *)name length]) return name;
    return @"";
}

static os_unfair_lock ca_cache_lock = OS_UNFAIR_LOCK_INIT;
static NSMutableDictionary<NSString *, NSDictionary *> *ca_bundle_cache = nil;

// Resolve bundle identifier and localized display name using Foundation and
// CoreFoundation only (no AppKit linkage). Handles both standard Contents/
// bundles and flat bundles (e.g. iOS/iPadOS apps on Apple Silicon), plus
// InfoPlist.loctable and <lang>.lproj/InfoPlist.strings for the user's
// preferred languages even when the daemon itself has no localizations.
static void ca_bundle_info(NSString *appDir, NSArray<NSString *> *prefs,
                           NSString **outBid, NSString **outName) {
    *outBid = @"";
    *outName = @"";
    if (!appDir.length) return;
    struct stat st = {0};
    NSString *plistPath = nil;
    bool hasPlist = ca_stat_plist(appDir, &st, &plistPath);
    NSString *prefKey = prefs.count ? [prefs componentsJoinedByString:@","] : @"";
    NSString *cacheKey = hasPlist ? [NSString stringWithFormat:@"%@\n%@", appDir, prefKey] : nil;
    if (cacheKey) {
        os_unfair_lock_lock(&ca_cache_lock);
        NSDictionary *hit = ca_bundle_cache[cacheKey];
        if (hit &&
            [hit[@"ino"] unsignedLongLongValue] == (unsigned long long)st.st_ino &&
            [hit[@"mtime"] longLongValue] == (long long)st.st_mtimespec.tv_sec &&
            [hit[@"nsec"] longValue] == (long)st.st_mtimespec.tv_nsec) {
            *outBid = hit[@"bid"] ?: @"";
            *outName = hit[@"name"] ?: @"";
            os_unfair_lock_unlock(&ca_cache_lock);
            return;
        }
        os_unfair_lock_unlock(&ca_cache_lock);
    }

    NSBundle *bundle = [NSBundle bundleWithPath:appDir];
    NSDictionary *info = bundle.infoDictionary;
    if (![info isKindOfClass:NSDictionary.class] || !info.count) {
        if (plistPath.length) {
            NSDictionary *raw = [NSDictionary dictionaryWithContentsOfFile:plistPath];
            if ([raw isKindOfClass:NSDictionary.class]) info = raw;
        }
    }
    NSString *bid = bundle.bundleIdentifier ?: @"";
    if (!bid.length && [info[@"CFBundleIdentifier"] isKindOfClass:NSString.class]) {
        bid = info[@"CFBundleIdentifier"];
    }
    NSString *devLoc = bundle.developmentLocalization ?: @"";
    if (!devLoc.length && [info[@"CFBundleDevelopmentRegion"] isKindOfClass:NSString.class]) {
        devLoc = info[@"CFBundleDevelopmentRegion"];
    }

    NSString *resDir = bundle.resourcePath.length ? bundle.resourcePath : appDir;
    NSDictionary *loctable = [NSDictionary dictionaryWithContentsOfFile:
        [resDir stringByAppendingPathComponent:@"InfoPlist.loctable"]];
    if (![loctable isKindOfClass:NSDictionary.class] && ![resDir isEqualToString:appDir]) {
        loctable = [NSDictionary dictionaryWithContentsOfFile:
            [appDir stringByAppendingPathComponent:@"InfoPlist.loctable"]];
    }
    if (![loctable isKindOfClass:NSDictionary.class]) loctable = nil;

    NSMutableArray<NSString *> *avail = [NSMutableArray array];
    for (NSString *l in (bundle.localizations ?: @[])) {
        if ([l isKindOfClass:NSString.class] && l.length && ![avail containsObject:l]) [avail addObject:l];
    }
    if (loctable) {
        for (id k in loctable) {
            if ([k isKindOfClass:NSString.class] && [(NSString *)k length] &&
                ![(NSString *)k isEqualToString:@"LocProvenance"] &&
                [loctable[k] isKindOfClass:NSDictionary.class] &&
                ![avail containsObject:k]) {
                [avail addObject:k];
            }
        }
    }
    if (devLoc.length && ![avail containsObject:devLoc]) [avail addObject:devLoc];

    NSArray<NSString *> *chosen = nil;
    if (avail.count && prefs.count) {
        chosen = CFBridgingRelease(CFBundleCopyLocalizationsForPreferences(
            (__bridge CFArrayRef)avail, (__bridge CFArrayRef)prefs));
    }
    NSString *loc = @"";
    for (NSString *lang in chosen) {
        if (loctable) {
            loc = ca_dict_name(loctable[lang]);
            if (loc.length) break;
        }
        NSString *sp = bundle ? [bundle pathForResource:@"InfoPlist" ofType:@"strings"
                                            inDirectory:nil forLocalization:lang] : nil;
        if (!sp.length) {
            NSString *lproj = [resDir stringByAppendingPathComponent:[lang stringByAppendingPathExtension:@"lproj"]];
            sp = [lproj stringByAppendingPathComponent:@"InfoPlist.strings"];
        }
        if (sp.length) {
            loc = ca_dict_name([NSDictionary dictionaryWithContentsOfFile:sp]);
            if (loc.length) break;
        }
        if (devLoc.length && [lang caseInsensitiveCompare:devLoc] == NSOrderedSame) break;
    }
    if (!loc.length && !chosen.count && bundle) {
        loc = ca_dict_name(bundle.localizedInfoDictionary);
    }
    if (!loc.length) loc = ca_dict_name(info);
    if (!loc.length && bundle) {
        id d = [bundle objectForInfoDictionaryKey:@"CFBundleDisplayName"];
        if ([d isKindOfClass:NSString.class] && [(NSString *)d length]) loc = d;
        if (!loc.length) {
            id n = [bundle objectForInfoDictionaryKey:@"CFBundleName"];
            if ([n isKindOfClass:NSString.class] && [(NSString *)n length]) loc = n;
        }
    }
    if (!loc.length) loc = appDir.lastPathComponent.stringByDeletingPathExtension ?: @"";

    if (cacheKey) {
        NSDictionary *entry = @{
            @"ino": @((unsigned long long)st.st_ino),
            @"mtime": @((long long)st.st_mtimespec.tv_sec),
            @"nsec": @((long)st.st_mtimespec.tv_nsec),
            @"bid": [bid copy],
            @"name": [loc copy],
        };
        os_unfair_lock_lock(&ca_cache_lock);
        if (!ca_bundle_cache) ca_bundle_cache = [NSMutableDictionary dictionary];
        if (ca_bundle_cache.count >= CA_BUNDLE_CACHE_MAX) [ca_bundle_cache removeAllObjects];
        ca_bundle_cache[cacheKey] = entry;
        os_unfair_lock_unlock(&ca_cache_lock);
    }
    *outBid = bid;
    *outName = loc;
}

@interface BloodCaOwner : NSObject
@property (nonatomic) pid_t pid;
@property (nonatomic, copy) NSString *name;
@property (nonatomic, copy) NSString *bundleId;
@property (nonatomic, copy) NSString *executable;
@property (nonatomic, copy) NSString *processBundleId;
@end

@implementation BloodCaOwner
@end

@interface BloodCaProc : NSObject
@property (nonatomic) AudioObjectID object;
@property (nonatomic) pid_t pid;
@property (nonatomic, strong) BloodCaOwner *owner;
@property (nonatomic) BOOL playing;
@end

@implementation BloodCaProc
@end

static BloodCaOwner *ca_owner_for_path(pid_t pid, NSString *path, NSArray<NSString *> *prefs) {
    NSString *exe = ca_executable(pid);
    NSString *appDir = path.length ? ca_enclosing_app_bundle(path) : @"";
    NSString *loc = @"";
    NSString *bid = @"";
    if (appDir.length) ca_bundle_info(appDir, prefs, &bid, &loc);
    BloodCaOwner *o = [BloodCaOwner new];
    o.pid = pid;
    o.name = loc.length ? loc : exe;
    o.bundleId = bid;
    o.executable = exe;
    o.processBundleId = @"";
    return o;
}

static BloodCaOwner *ca_owner(pid_t pid, NSArray<NSString *> *prefs) {
    return ca_owner_for_path(pid, ca_pidpath(pid), prefs);
}

static BOOL ca_bundle_equals(NSString *a, NSString *b) {
    return a.length > 0 && b.length > 0 && [a caseInsensitiveCompare:b] == NSOrderedSame;
}

// Match identically to Rust tap.rs Owner::matches: bundle id, process bundle
// id, localized name, executable name (case-insensitive), or substring of
// localized name. Internal "app:" FFI framing is stripped once in parse_queries.
static BOOL ca_owner_matches(BloodCaOwner *o, NSString *rawQuery) {
    NSString *q = [rawQuery stringByTrimmingCharactersInSet:NSCharacterSet.whitespaceAndNewlineCharacterSet];
    if (!q.length) return NO;
    NSString *ql = q.lowercaseString;
    if (o.bundleId.length && [o.bundleId.lowercaseString isEqualToString:ql]) return YES;
    if (o.processBundleId.length && [o.processBundleId.lowercaseString isEqualToString:ql]) return YES;
    NSString *nl = o.name.lowercaseString;
    if (nl.length && [nl isEqualToString:ql]) return YES;
    NSString *el = o.executable.lowercaseString;
    if (el.length && [el isEqualToString:ql]) return YES;
    if (nl.length && [nl rangeOfString:ql].location != NSNotFound) return YES;
    return NO;
}

// Check whether a running .app bundle owned by this user matches `query` even
// before it opens an audio session (mirrors Rust tap.rs running_app without AppKit).
static BOOL ca_has_running_app(NSString *query) {
    if (!query.length) return NO;
    pid_t pids[CA_MAX_SCAN_PIDS];
    int bytes = proc_listpids(PROC_UID_ONLY, (uint32_t)getuid(), pids, (int)sizeof(pids));
    if (bytes <= 0) return NO;
    size_t count = (size_t)bytes / sizeof(pid_t);
    if (count > CA_MAX_SCAN_PIDS) count = CA_MAX_SCAN_PIDS;
    pid_t own = getpid();
    NSArray<NSString *> *prefs = NSLocale.preferredLanguages;
    for (size_t i = 0; i < count; ++i) {
        pid_t pid = pids[i];
        if (pid <= 0 || pid == own) continue;
        NSString *path = ca_pidpath(pid);
        if (!path.length) continue;
        NSString *appDir = ca_enclosing_app_bundle(path);
        if (!appDir.length) continue;
        BloodCaOwner *o = ca_owner_for_path(pid, path, prefs);
        if (ca_owner_matches(o, query)) return YES;
    }
    return NO;
}

static BOOL ca_is_isocast_app(BloodCaProc *p) {
    if (ca_bundle_equals(p.owner.processBundleId, ISOCAST_APP_BUNDLE)) return YES;
    return p.owner.pid == p.pid && ca_bundle_equals(p.owner.bundleId, ISOCAST_APP_BUNDLE);
}

// Returns nil on HAL error so exclusion callers fail closed instead of falling
// open with an empty list. Objects that vanished (kAudioHardwareBadObjectError)
// are skipped; any other PID read error fails closed.
static NSArray<BloodCaProc *> *ca_processes(void) {
    AudioObjectPropertyAddress a = {
        kAudioHardwarePropertyProcessObjectList,
        kAudioObjectPropertyScopeGlobal,
        kAudioObjectPropertyElementMain,
    };
    AudioObjectID *raw = NULL;
    size_t count = 0;
    UInt32 prev_bad = 0;
    bool have_prev_bad = false;
    bool got = false;
    for (int attempt = 0; attempt < 4; ++attempt) {
        UInt32 bytes = 0;
        OSStatus st = AudioObjectGetPropertyDataSize(kAudioObjectSystemObject, &a, 0, NULL, &bytes);
        if (st != noErr) return nil;
        if (bytes == 0) return @[];
        if (bytes > 1048576) return nil;
        bool exact = (attempt == 3 && have_prev_bad && prev_bad == bytes);
        UInt32 headroom = exact ? 0u : ((64u << attempt) > (bytes / 4u) ? (64u << attempt) : ((bytes / 4u) & ~15u));
        UInt32 cap = bytes + headroom;
        if (cap < bytes || cap > 2097152) return nil;
        raw = malloc(cap);
        if (!raw) return nil;
        UInt32 io = cap;
        st = AudioObjectGetPropertyData(kAudioObjectSystemObject, &a, 0, NULL, &io, raw);
        if (st == kAudioHardwareBadPropertySizeError) {
            free(raw);
            raw = NULL;
            prev_bad = bytes;
            have_prev_bad = true;
            continue;
        }
        if (st != noErr) { free(raw); return nil; }
        have_prev_bad = false;
        if (!exact && io >= cap) {
            free(raw);
            raw = NULL;
            continue;
        }
        count = (io < cap ? io : cap) / sizeof(AudioObjectID);
        got = true;
        break;
    }
    if (!got) { free(raw); return nil; }
    NSArray<NSString *> *prefs = NSLocale.preferredLanguages;
    NSMutableArray<BloodCaProc *> *out = [NSMutableArray arrayWithCapacity:count];
    for (size_t i = 0; i < count; ++i) {
        pid_t pid = 0;
        OSStatus pst = noErr;
        if (!ca_get(raw[i], kAudioProcessPropertyPID, &pid, sizeof(pid), &pst)) {
            if (pst == kAudioHardwareBadObjectError) continue;
            free(raw);
            return nil;
        }
        if (pid <= 0) continue;
        NSString *pbid = ca_string(raw[i], kAudioProcessPropertyBundleID);
        UInt32 playing = 0;
        ca_get(raw[i], kAudioProcessPropertyIsRunningOutput, &playing, sizeof(playing), NULL);
        BloodCaOwner *owner = ca_owner(ca_responsible(pid), prefs);
        if (!owner.bundleId.length) owner = ca_owner(pid, prefs);
        owner.processBundleId = pbid;
        BloodCaProc *p = [BloodCaProc new];
        p.object = raw[i];
        p.pid = pid;
        p.owner = owner;
        p.playing = playing != 0;
        [out addObject:p];
    }
    free(raw);
    return out;
}

static NSArray<NSNumber *> *ca_chosen(NSArray<BloodCaProc *> *all, BOOL system, NSArray<NSString *> *queries) {
    pid_t own = getpid();
    NSMutableArray<NSNumber *> *out = [NSMutableArray array];
    for (BloodCaProc *p in all) {
        BOOL take = NO;
        if (system) {
            take = (p.pid == own) || ca_is_isocast_app(p);
            if (!take) {
                for (NSString *q in queries) {
                    if (ca_owner_matches(p.owner, q)) { take = YES; break; }
                }
            }
        } else if (p.pid != own) {
            for (NSString *q in queries) {
                if (ca_owner_matches(p.owner, q)) { take = YES; break; }
            }
        }
        if (take) [out addObject:@(p.object)];
    }
    [out sortUsingSelector:@selector(compare:)];
    return out;
}

static void copy_str(char *dst, size_t cap, NSString *s) {
    if (!cap) return;
    dst[0] = '\0';
    if (!s.length) return;
    const char *u = s.UTF8String;
    if (!u) return;
    size_t n = strlen(u);
    if (n >= cap) {
        n = cap - 1;
        while (n > 0 && ((unsigned char)u[n] & 0xC0u) == 0x80u) --n;
    }
    memcpy(dst, u, n);
    dst[n] = '\0';
}

size_t blood_ca_list_apps(Device *dst, size_t capacity, size_t used) {
    @autoreleasepool {
        NSArray<BloodCaProc *> *all = ca_processes();
        if (!all) return used;
        pid_t own = getpid();
        NSMutableArray<NSMutableDictionary *> *merged = [NSMutableArray array];
        for (BloodCaProc *p in all) {
            BOOL tool = p.owner.bundleId.length == 0;
            if (p.pid == own || p.owner.pid == own || !p.owner.name.length || (tool && !p.playing)) {
                continue;
            }
            NSNumber *key = @(p.owner.pid);
            NSMutableDictionary *found = nil;
            for (NSMutableDictionary *row in merged) {
                if ([row[@"pid"] isEqualToNumber:key]) { found = row; break; }
            }
            if (found) {
                if (p.playing) found[@"playing"] = @YES;
            } else {
                NSString *stable = p.owner.bundleId.length ? p.owner.bundleId : p.owner.name;
                [merged addObject:[@{
                    @"pid": key,
                    @"id": stable,
                    @"name": p.owner.name,
                    @"bundle": p.owner.bundleId,
                    @"playing": @(p.playing),
                } mutableCopy]];
            }
        }
        [merged sortUsingComparator:^NSComparisonResult(NSDictionary *a, NSDictionary *b) {
            BOOL pa = [a[@"playing"] boolValue];
            BOOL pb = [b[@"playing"] boolValue];
            if (pa != pb) return pa ? NSOrderedAscending : NSOrderedDescending;
            return [a[@"name"] caseInsensitiveCompare:b[@"name"]];
        }];
        for (NSDictionary *row in merged) {
            NSString *stable = row[@"id"];
            NSString *uid = [@"app:" stringByAppendingString:stable];
            const char *uidUtf8 = uid.UTF8String;
            if (!uidUtf8 || strlen(uidUtf8) >= sizeof(((Device *)0)->uid)) continue;
            if (used < capacity) {
                Device d = {.input = 1, .channels = 2, .rate = 48000};
                d.pid = [row[@"pid"] unsignedIntValue];
                d.playing = [row[@"playing"] boolValue] ? 1u : 0u;
                copy_str(d.uid, sizeof(d.uid), uid);
                copy_str(d.name, sizeof(d.name), row[@"name"]);
                copy_str(d.bundle_id, sizeof(d.bundle_id), row[@"bundle"]);
                dst[used] = d;
            }
            ++used;
        }
        return used;
    }
}

@interface BloodCaTap : NSObject {
@public
    _Atomic int32_t broken;
    _Atomic bool listening;
    _Atomic bool closed;
    _Atomic bool refresh_pending;
    _Atomic uint64_t self_safe_epoch;
    _Atomic uint64_t self_want_epoch;
    _Atomic uint64_t next_check_ns;
}
@property (nonatomic) AudioObjectID tap;
@property (nonatomic) AudioObjectID aggregate;
@property (nonatomic, strong) CATapDescription *descriptionObj;
@property (nonatomic, copy) NSArray<NSNumber *> *lastObjects;
@property (nonatomic) BOOL system;
@property (nonatomic) BOOL strictExclude;
@property (nonatomic, copy) NSArray<NSString *> *queries;
@property (nonatomic, strong) dispatch_queue_t queue;
@property (nonatomic, copy) AudioObjectPropertyListenerBlock listener;
@property (nonatomic) BOOL selfExcluded;
@end

@implementation BloodCaTap
@end

static NSArray<NSString *> *parse_queries(const uint8_t *uid, size_t len, bool system,
                                          const uint8_t *exclude, size_t exclude_len, int32_t *rc) {
    NSMutableArray<NSString *> *out = [NSMutableArray array];
    if (!system) {
        if (len <= 4 || memcmp(uid, "app:", 4) != 0) { *rc = CA_INVALID; return nil; }
        if (memchr(uid + 4, 0, len - 4) != NULL) { *rc = CA_INVALID; return nil; }
        NSString *q = [[NSString alloc] initWithBytes:uid + 4 length:len - 4 encoding:NSUTF8StringEncoding];
        NSString *trimmed = [q stringByTrimmingCharactersInSet:NSCharacterSet.whitespaceAndNewlineCharacterSet];
        if (!trimmed.length) { *rc = CA_INVALID; return nil; }
        [out addObject:trimmed];
        return out;
    }
    if (exclude_len == 0) return out;
    size_t pos = 0;
    while (pos < exclude_len) {
        const uint8_t *nul = memchr(exclude + pos, 0, exclude_len - pos);
        size_t end = nul ? (size_t)(nul - exclude) : exclude_len;
        NSString *s = [[NSString alloc] initWithBytes:exclude + pos length:end - pos encoding:NSUTF8StringEncoding];
        NSString *trimmed = [s stringByTrimmingCharactersInSet:NSCharacterSet.whitespaceAndNewlineCharacterSet];
        if (!trimmed.length) { *rc = CA_INVALID; return nil; }
        [out addObject:trimmed];
        pos = end + 1;
    }
    return out;
}

static CATapDescription *make_description(BOOL system, NSArray<NSNumber *> *items) {
    CATapDescription *d = system ?
        [[CATapDescription alloc] initStereoGlobalTapButExcludeProcesses:items] :
        [[CATapDescription alloc] initStereoMixdownOfProcesses:items];
    d.name = @"Isocast audio capture";
    d.privateTap = YES;
    return d;
}

static void refresh_tap_with(BloodCaTap *t,
                             NSArray<BloodCaProc *> *(^fetch)(void),
                             BOOL (^apply)(CATapDescription *),
                             BOOL (^app_alive)(NSString *)) {
    if (atomic_load_explicit(&t->closed, memory_order_acquire)) return;
    NSArray<BloodCaProc *> *all = fetch();
    if (!all) {
        t.selfExcluded = NO;
        atomic_store_explicit(&t->self_safe_epoch, 0, memory_order_release);
        if (t.strictExclude) atomic_store_explicit(&t->broken, CA_DISABLED, memory_order_release);
        return;
    }
    BOOL sawOwn = NO;
    if (t.system) {
        pid_t own = getpid();
        for (BloodCaProc *p in all) {
            if (p.pid == own) { sawOwn = YES; break; }
        }
    }
    NSArray<NSNumber *> *next = ca_chosen(all, t.system, t.queries);
    if ([next isEqualToArray:t.lastObjects]) {
        t.selfExcluded = t.system && sawOwn;
        if (!t.selfExcluded) atomic_store_explicit(&t->self_safe_epoch, 0, memory_order_release);
        return;
    }
    if (!t.system && next.count == 0 && !(t.queries.count && app_alive(t.queries[0]))) {
        atomic_store_explicit(&t->broken, CA_DEVICE, memory_order_release);
        return;
    }
    CATapDescription *desc = make_description(t.system, next);
    desc.UUID = t.descriptionObj.UUID;
    if (!apply(desc)) {
        t.selfExcluded = NO;
        atomic_store_explicit(&t->self_safe_epoch, 0, memory_order_release);
        if (t.strictExclude) atomic_store_explicit(&t->broken, CA_DISABLED, memory_order_release);
        return;
    }
    t.descriptionObj = desc;
    t.lastObjects = next;
    t.selfExcluded = t.system && sawOwn;
    if (!t.selfExcluded) atomic_store_explicit(&t->self_safe_epoch, 0, memory_order_release);
}

static void refresh_tap(BloodCaTap *t) {
    refresh_tap_with(t,
        ^NSArray<BloodCaProc *> *{ return ca_processes(); },
        ^BOOL(CATapDescription *desc) {
            AudioObjectPropertyAddress addr = {
                kAudioTapPropertyDescription,
                kAudioObjectPropertyScopeGlobal,
                kAudioObjectPropertyElementMain,
            };
            CATapDescription *ptr = desc;
            return AudioObjectSetPropertyData(t.tap, &addr, 0, NULL, sizeof(ptr), &ptr) == noErr;
        },
        ^BOOL(NSString *q) { return ca_has_running_app(q); });
}

void *blood_ca_tap_retain(void *tap_handle) {
    if (!tap_handle) return NULL;
    CFRetain(tap_handle);
    return tap_handle;
}

void blood_ca_tap_release(void *tap_handle) {
    if (tap_handle) CFRelease(tap_handle);
}

/* Nonblocking barrier before the first non-silent monitor write for `epoch`:
 * returns true only when a strict system tap is actively listening, unbroken,
 * and has already published `self_safe_epoch >= epoch` (meaning this process's
 * CoreAudio process object was applied to its exclusion list). Otherwise
 * coalesces an asynchronous refresh on the tap queue and returns false so
 * `blood_ca_write` returns 0 (WouldBlock) without blocking or scanning. */
bool blood_ca_tap_check_self(void *tap_handle, uint64_t epoch) {
    if (!tap_handle || epoch == 0) return true;
    BloodCaTap *t = (__bridge BloodCaTap *)tap_handle;
    if (atomic_load_explicit(&t->closed, memory_order_acquire) || !t.system) return true;
    if (!t.strictExclude ||
        !atomic_load_explicit(&t->listening, memory_order_acquire) ||
        atomic_load_explicit(&t->broken, memory_order_acquire) != 0) {
        return false;
    }
    if (atomic_load_explicit(&t->self_safe_epoch, memory_order_acquire) >= epoch) {
        return true;
    }
    uint64_t prev = atomic_load_explicit(&t->self_want_epoch, memory_order_relaxed);
    bool newer = epoch > prev;
    while (prev < epoch &&
           !atomic_compare_exchange_weak_explicit(&t->self_want_epoch, &prev, epoch,
                                                  memory_order_release, memory_order_relaxed)) {
        newer = epoch > prev;
    }
    if (!t.queue) return false;
    if (!newer) {
        uint64_t now_ns = clock_gettime_nsec_np(CLOCK_UPTIME_RAW);
        if (now_ns < atomic_load_explicit(&t->next_check_ns, memory_order_relaxed)) return false;
    }
    if (!atomic_exchange_explicit(&t->refresh_pending, true, memory_order_acq_rel)) {
        dispatch_async(t.queue, ^{
            @autoreleasepool {
                for (;;) {
                    uint64_t want = atomic_load_explicit(&t->self_want_epoch, memory_order_acquire);
                    if (!atomic_load_explicit(&t->closed, memory_order_acquire) &&
                        t.system && t.strictExclude &&
                        atomic_load_explicit(&t->listening, memory_order_acquire) &&
                        atomic_load_explicit(&t->broken, memory_order_acquire) == 0) {
                        refresh_tap(t);
                        if (atomic_load_explicit(&t->broken, memory_order_acquire) == 0 &&
                            atomic_load_explicit(&t->listening, memory_order_acquire) &&
                            !atomic_load_explicit(&t->closed, memory_order_acquire) &&
                            t.selfExcluded) {
                            atomic_store_explicit(&t->self_safe_epoch, want, memory_order_release);
                        } else {
                            atomic_store_explicit(&t->self_safe_epoch, 0, memory_order_release);
                            uint64_t retry_at = clock_gettime_nsec_np(CLOCK_UPTIME_RAW) + 20000000ULL;
                            atomic_store_explicit(&t->next_check_ns, retry_at, memory_order_relaxed);
                        }
                    }
                    atomic_store_explicit(&t->refresh_pending, false, memory_order_release);
                    uint64_t latest = atomic_load_explicit(&t->self_want_epoch, memory_order_acquire);
                    if (latest <= want ||
                        atomic_exchange_explicit(&t->refresh_pending, true, memory_order_acq_rel)) {
                        break;
                    }
                }
            }
        });
    }
    return false;
}

void blood_ca_tap_close(void *tap_handle) {
    if (!tap_handle) return;
    @autoreleasepool {
        BloodCaTap *t = CFBridgingRelease(tap_handle);
        if (atomic_exchange_explicit(&t->listening, false, memory_order_acq_rel)) {
            AudioObjectPropertyAddress listAddr = {
                kAudioHardwarePropertyProcessObjectList,
                kAudioObjectPropertyScopeGlobal,
                kAudioObjectPropertyElementMain,
            };
            AudioObjectRemovePropertyListenerBlock(
                kAudioObjectSystemObject, &listAddr, t.queue, t.listener);
        }
        atomic_store_explicit(&t->self_safe_epoch, 0, memory_order_release);
        if (t.queue) {
            dispatch_sync(t.queue, ^{ atomic_store_explicit(&t->closed, true, memory_order_release); });
        } else {
            atomic_store_explicit(&t->closed, true, memory_order_release);
        }
        if (t.aggregate != kAudioObjectUnknown) {
            AudioHardwareDestroyAggregateDevice(t.aggregate);
            t.aggregate = kAudioObjectUnknown;
        }
        if (t.tap != kAudioObjectUnknown) {
            AudioHardwareDestroyProcessTap(t.tap);
            t.tap = kAudioObjectUnknown;
        }
    }
}

int32_t blood_ca_tap_open(const uint8_t *uid, size_t len, bool system, bool strict_self,
                          const uint8_t *exclude, size_t exclude_len,
                          AudioObjectID *device, uint32_t *tap_rate_out,
                          void **tap_handle, const _Atomic int32_t **broken_ptr) {
    *device = kAudioObjectUnknown;
    if (tap_rate_out) *tap_rate_out = 0;
    *tap_handle = NULL;
    *broken_ptr = NULL;
    @autoreleasepool {
        int32_t rc = CA_OK;
        NSArray<NSString *> *queries = parse_queries(uid, len, system, exclude, exclude_len, &rc);
        if (!queries) return rc;
        // Keep ordinary monitoring-off system taps (no named exclusions)
        // tolerant of transient tracking errors; enforce strict fail-closed
        // tracking for named exclusions and monitoring ("system-strict:").
        BOOL strictExclude = system && (strict_self || queries.count > 0);
        NSArray<BloodCaProc *> *all = ca_processes();
        if (!all) return strictExclude ? CA_DISABLED : CA_DEVICE;
        NSArray<NSNumber *> *items = ca_chosen(all, system ? YES : NO, queries);
        BOOL waitingApp = NO;
        if (!system && !items.count) {
            if (!ca_has_running_app(queries[0])) return CA_DEVICE;
            waitingApp = YES;
        }

        CATapDescription *description = make_description(system ? YES : NO, items);
        AudioObjectID tap = kAudioObjectUnknown;
        if (AudioHardwareCreateProcessTap(description, &tap) != noErr || tap == kAudioObjectUnknown) {
            return strictExclude ? CA_DISABLED : CA_DEVICE;
        }
        AudioStreamBasicDescription tf = {0};
        uint32_t tap_rate = 0;
        if (ca_get(tap, kAudioTapPropertyFormat, &tf, sizeof(tf), NULL) &&
            tf.mSampleRate >= 1.0 && tf.mSampleRate <= 1000000.0) {
            tap_rate = (uint32_t)(tf.mSampleRate + 0.5);
        }
        NSDictionary *properties = @{
            @kAudioAggregateDeviceNameKey: description.name,
            @kAudioAggregateDeviceUIDKey: [@"isocast.tap." stringByAppendingString:NSUUID.UUID.UUIDString],
            @kAudioAggregateDeviceIsPrivateKey: @1,
            @kAudioAggregateDeviceIsStackedKey: @0,
            @kAudioAggregateDeviceTapAutoStartKey: @1,
            @kAudioAggregateDeviceTapListKey: @[@{
                @kAudioSubTapUIDKey: description.UUID.UUIDString,
                @kAudioSubTapDriftCompensationKey: @1,
            }],
        };
        AudioObjectID agg = kAudioObjectUnknown;
        if (AudioHardwareCreateAggregateDevice((__bridge CFDictionaryRef)properties, &agg) != noErr ||
            agg == kAudioObjectUnknown) {
            AudioHardwareDestroyProcessTap(tap);
            return strictExclude ? CA_DISABLED : CA_DEVICE;
        }

        BloodCaTap *t = [BloodCaTap new];
        atomic_init(&t->broken, 0);
        t.tap = tap;
        t.aggregate = agg;
        t.descriptionObj = description;
        t.lastObjects = items;
        t.system = system ? YES : NO;
        t.strictExclude = strictExclude;
        t.queries = queries;
        dispatch_queue_attr_t attr = dispatch_queue_attr_make_with_qos_class(
            DISPATCH_QUEUE_SERIAL, QOS_CLASS_USER_INTERACTIVE, 0);
        t.queue = dispatch_queue_create("isocast.ca.tap", attr);
        if (!t.queue) {
            AudioHardwareDestroyAggregateDevice(agg);
            AudioHardwareDestroyProcessTap(tap);
            return strictExclude ? CA_DISABLED : CA_CAPACITY;
        }
        __weak BloodCaTap *weakTap = t;
        t.listener = ^(UInt32 inNumberAddresses, const AudioObjectPropertyAddress *inAddresses) {
            (void)inNumberAddresses; (void)inAddresses;
            @autoreleasepool {
                BloodCaTap *strong = weakTap;
                if (strong) refresh_tap(strong);
            }
        };
        AudioObjectPropertyAddress listAddr = {
            kAudioHardwarePropertyProcessObjectList,
            kAudioObjectPropertyScopeGlobal,
            kAudioObjectPropertyElementMain,
        };
        OSStatus lst = AudioObjectAddPropertyListenerBlock(
            kAudioObjectSystemObject, &listAddr, t.queue, t.listener);
        if (lst != noErr) {
            if (strictExclude || waitingApp) {
                AudioHardwareDestroyAggregateDevice(agg);
                AudioHardwareDestroyProcessTap(tap);
                return strictExclude ? CA_DISABLED : CA_DEVICE;
            }
        } else {
            atomic_store_explicit(&t->listening, true, memory_order_release);
            // Close the TOCTOU window between the initial ca_processes() scan
            // and listener registration before returning and starting IO (S1).
            dispatch_sync(t.queue, ^{ refresh_tap(t); });
            int32_t broken = atomic_load_explicit(&t->broken, memory_order_acquire);
            if (broken != 0) {
                blood_ca_tap_close((void *)CFBridgingRetain(t));
                return broken;
            }
        }

        *device = agg;
        if (tap_rate_out) *tap_rate_out = tap_rate;
        *broken_ptr = &t->broken;
        *tap_handle = (void *)CFBridgingRetain(t);
        return CA_OK;
    }
}

// Read-only self-test: verifies matching, localized and flat bundles, UTF-8
// truncation, post-listener refresh (S1), exclusion selection, query parsing
// and read-only process enumeration without creating any tap or opening hardware.
uint32_t blood_ca_tap_test(void) {
    @autoreleasepool {
        BloodCaOwner *chrome = [BloodCaOwner new];
        chrome.pid = 100;
        chrome.name = @"Google Chrome";
        chrome.bundleId = @"com.google.Chrome";
        chrome.executable = @"Google Chrome";
        chrome.processBundleId = @"com.google.Chrome.helper.renderer";

        if (!ca_owner_matches(chrome, @"com.google.chrome")) return 0;
        // User-facing matching does not strip "app:" (only parse_queries strips FFI framing once).
        if (ca_owner_matches(chrome, @"app:com.google.Chrome")) return 0;
        if (!ca_owner_matches(chrome, @"com.google.Chrome.helper.renderer")) return 0;
        if (!ca_owner_matches(chrome, @"Google Chrome")) return 0;
        if (!ca_owner_matches(chrome, @"chrome")) return 0;
        if (ca_owner_matches(chrome, @"Spotify")) return 0;
        if (ca_owner_matches(chrome, @"   ")) return 0;

        BloodCaOwner *canary = [BloodCaOwner new];
        canary.pid = 150;
        canary.name = @"Google Chrome Canary";
        canary.bundleId = @"com.google.Chrome.canary";
        canary.executable = @"Google Chrome Canary";
        canary.processBundleId = @"";

        BloodCaOwner *tool = [BloodCaOwner new];
        tool.pid = 200;
        tool.name = @"afplay";
        tool.bundleId = @"";
        tool.executable = @"afplay";
        tool.processBundleId = @"";
        if (!ca_owner_matches(tool, @"afplay")) return 0;
        if (!ca_owner_matches(tool, @"AFPLAY")) return 0;
        if (ca_owner_matches(tool, @"chrome")) return 0;

        // System tap always excludes own PID, dev.isocast.app exact bundle, and matching queries.
        BloodCaProc *pOwn = [BloodCaProc new];
        pOwn.object = 10; pOwn.pid = getpid(); pOwn.owner = tool;
        BloodCaProc *pChrome = [BloodCaProc new];
        pChrome.object = 20; pChrome.pid = 101; pChrome.owner = chrome;
        BloodCaProc *pCanary = [BloodCaProc new];
        pCanary.object = 25; pCanary.pid = 150; pCanary.owner = canary;
        BloodCaOwner *iso = [BloodCaOwner new];
        iso.pid = 300; iso.name = @"Isocast"; iso.bundleId = @"dev.isocast.app"; iso.executable = @"Isocast"; iso.processBundleId = @"";
        BloodCaProc *pIso = [BloodCaProc new];
        pIso.object = 30; pIso.pid = 300; pIso.owner = iso;
        BloodCaProc *pIsoChild = [BloodCaProc new];
        pIsoChild.object = 31; pIsoChild.pid = 301; pIsoChild.owner = iso;
        BloodCaProc *pTool = [BloodCaProc new];
        pTool.object = 40; pTool.pid = 200; pTool.owner = tool;

        NSArray<BloodCaProc *> *all = @[pTool, pIsoChild, pIso, pCanary, pChrome, pOwn];
        NSArray<NSNumber *> *sysChosen = ca_chosen(all, YES, @[@"chrome"]);
        NSArray<NSNumber *> *wantSys = @[@10, @20, @25, @30];
        if (![sysChosen isEqualToArray:wantSys]) return 0;

        // App tap mixes ALL matching processes (N4), and matches processBundleId/executable.
        NSArray<NSNumber *> *appAll = ca_chosen(all, NO, @[@"Chrome"]);
        NSArray<NSNumber *> *wantAppAll = @[@20, @25];
        if (![appAll isEqualToArray:wantAppAll]) return 0;
        if (![ca_chosen(all, NO, @[@"com.google.Chrome.helper.renderer"]) isEqualToArray:@[@20]]) return 0;
        if (![ca_chosen(all, NO, @[@"afplay"]) isEqualToArray:@[@40]]) return 0;

        // Query list parser rejects empty/whitespace/NUL entries and strips "app:" once.
        int32_t rc = CA_OK;
        const uint8_t good[] = "Music\0Spotify\0";
        NSArray<NSString *> *parsed = parse_queries((const uint8_t *)"system:", 7, true, good, sizeof(good) - 1, &rc);
        if (!parsed || parsed.count != 2 || ![parsed[0] isEqualToString:@"Music"] || ![parsed[1] isEqualToString:@"Spotify"]) return 0;
        const uint8_t bad[] = "Music\0   \0";
        if (parse_queries((const uint8_t *)"system:", 7, true, bad, sizeof(bad) - 1, &rc) != nil || rc != CA_INVALID) return 0;
        NSArray<NSString *> *appQ = parse_queries((const uint8_t *)"app: Music ", 11, false, NULL, 0, &rc);
        if (!appQ || appQ.count != 1 || ![appQ[0] isEqualToString:@"Music"]) return 0;
        NSArray<NSString *> *appLit = parse_queries((const uint8_t *)"app:app:Music", 13, false, NULL, 0, &rc);
        if (!appLit || appLit.count != 1 || ![appLit[0] isEqualToString:@"app:Music"]) return 0;

        // S1: post-listener refresh adds an excluded process that appeared between
        // initial scan and listener registration (preserving UUID), and fails closed
        // on fetch or apply error.
        BloodCaTap *sim = [BloodCaTap new];
        atomic_init(&sim->broken, 0);
        sim.system = YES;
        sim.strictExclude = YES;
        sim.queries = @[@"chrome"];
        sim.lastObjects = @[@10, @30];
        sim.descriptionObj = make_description(YES, sim.lastObjects);
        NSUUID *origUuid = sim.descriptionObj.UUID;
        __block NSUUID *appliedUuid = nil;
        __block NSArray<NSNumber *> *appliedProcs = nil;
        refresh_tap_with(sim,
            ^NSArray<BloodCaProc *> *{ return all; },
            ^BOOL(CATapDescription *d) { appliedUuid = d.UUID; appliedProcs = d.processes; return YES; },
            ^BOOL(NSString *q) { (void)q; return NO; });
        if (atomic_load(&sim->broken) != 0 || ![appliedUuid isEqual:origUuid] ||
            ![appliedProcs isEqualToArray:wantSys] || ![sim.lastObjects isEqualToArray:wantSys]) return 0;
        // Fetch failure fails closed with CA_DISABLED.
        refresh_tap_with(sim,
            ^NSArray<BloodCaProc *> *{ return nil; },
            ^BOOL(CATapDescription *d) { (void)d; return YES; },
            ^BOOL(NSString *q) { (void)q; return NO; });
        if (atomic_load(&sim->broken) != CA_DISABLED) return 0;
        // Apply failure fails closed with CA_DISABLED.
        atomic_store(&sim->broken, 0);
        sim.lastObjects = @[@10];
        refresh_tap_with(sim,
            ^NSArray<BloodCaProc *> *{ return all; },
            ^BOOL(CATapDescription *d) { (void)d; return NO; },
            ^BOOL(NSString *q) { (void)q; return NO; });
        if (atomic_load(&sim->broken) != CA_DISABLED || sim.selfExcluded) return 0;

        // Relaxed system tap (monitoring off, no named exclusions) preserves base
        // tolerance on transient fetch/apply failure while clearing selfExcluded.
        BloodCaTap *rel = [BloodCaTap new];
        atomic_init(&rel->broken, 0);
        rel.system = YES;
        rel.strictExclude = NO;
        rel.queries = @[];
        rel.lastObjects = @[];
        rel.descriptionObj = make_description(YES, @[]);
        refresh_tap_with(rel,
            ^NSArray<BloodCaProc *> *{ return nil; },
            ^BOOL(CATapDescription *d) { (void)d; return YES; },
            ^BOOL(NSString *q) { (void)q; return NO; });
        if (atomic_load(&rel->broken) != 0 || rel.selfExcluded) return 0;
        // Strict self-exclusion tap reports selfExcluded only once own PID is present and applied.
        BloodCaTap *st = [BloodCaTap new];
        atomic_init(&st->broken, 0);
        st.system = YES;
        st.strictExclude = YES;
        st.queries = @[];
        st.lastObjects = @[];
        st.descriptionObj = make_description(YES, @[]);
        refresh_tap_with(st,
            ^NSArray<BloodCaProc *> *{ return @[]; },
            ^BOOL(CATapDescription *d) { (void)d; return YES; },
            ^BOOL(NSString *q) { (void)q; return NO; });
        if (atomic_load(&st->broken) != 0 || st.selfExcluded) return 0;
        refresh_tap_with(st,
            ^NSArray<BloodCaProc *> *{ return all; },
            ^BOOL(CATapDescription *d) { (void)d; return YES; },
            ^BOOL(NSString *q) { (void)q; return NO; });
        if (atomic_load(&st->broken) != 0 || !st.selfExcluded) return 0;
        // Nonblocking check_self: relaxed/unlistening/unready/broken return false;
        // matching safe epoch and closed return true without blocking.
        if (blood_ca_tap_check_self((__bridge void *)rel, 1)) return 0;
        if (blood_ca_tap_check_self((__bridge void *)st, 1)) return 0; /* !listening */
        atomic_store(&st->listening, true);
        if (blood_ca_tap_check_self((__bridge void *)st, 1)) return 0; /* epoch not yet safe */
        atomic_store(&st->self_safe_epoch, 1);
        if (!blood_ca_tap_check_self((__bridge void *)st, 1)) return 0;
        if (blood_ca_tap_check_self((__bridge void *)st, 2)) return 0; /* newer epoch */
        atomic_store(&st->broken, CA_DISABLED);
        if (blood_ca_tap_check_self((__bridge void *)st, 1)) return 0;
        atomic_store(&st->closed, true);
        if (!blood_ca_tap_check_self((__bridge void *)st, 2)) return 0;

        // S2: localized InfoPlist.loctable (including Music.app when present) and flat bundle.
        NSFileManager *fm = NSFileManager.defaultManager;
        if ([fm fileExistsAtPath:@"/System/Applications/Music.app/Contents/Resources/InfoPlist.loctable"]) {
            NSString *bid = @"", *de = @"", *fr = @"", *ja = @"", *en = @"";
            ca_bundle_info(@"/System/Applications/Music.app", @[@"de-DE"], &bid, &de);
            ca_bundle_info(@"/System/Applications/Music.app", @[@"fr-FR"], &bid, &fr);
            ca_bundle_info(@"/System/Applications/Music.app", @[@"ja-JP"], &bid, &ja);
            ca_bundle_info(@"/System/Applications/Music.app", @[@"en-US"], &bid, &en);
            if (![bid isEqualToString:@"com.apple.Music"] ||
                ![de isEqualToString:@"Musik"] ||
                ![fr isEqualToString:@"Musique"] ||
                ![ja isEqualToString:@"\u30df\u30e5\u30fc\u30b8\u30c3\u30af"] ||
                ![en isEqualToString:@"Music"]) return 0;
        }
        NSString *tmpRoot = [NSTemporaryDirectory() stringByAppendingPathComponent:
            [@"isocast-ca-test-" stringByAppendingString:NSUUID.UUID.UUIDString]];
        NSString *flat = [tmpRoot stringByAppendingPathComponent:@"FlatApp.app"];
        NSString *flatDe = [flat stringByAppendingPathComponent:@"de.lproj"];
        NSString *locApp = [tmpRoot stringByAppendingPathComponent:@"LocApp.app"];
        NSString *locRes = [locApp stringByAppendingPathComponent:@"Contents/Resources"];
        BOOL ok = [fm createDirectoryAtPath:flatDe withIntermediateDirectories:YES attributes:nil error:nil] &&
                  [fm createDirectoryAtPath:locRes withIntermediateDirectories:YES attributes:nil error:nil];
        if (ok) {
            NSDictionary *flatInfo = @{
                @"CFBundleIdentifier": @"com.example.flat",
                @"CFBundleName": @"FlatApp",
                @"CFBundleDevelopmentRegion": @"en",
            };
            ok = [flatInfo writeToFile:[flat stringByAppendingPathComponent:@"Info.plist"] atomically:YES] &&
                 [@"\"CFBundleDisplayName\" = \"FlachApp\";\n"
                     writeToFile:[flatDe stringByAppendingPathComponent:@"InfoPlist.strings"]
                     atomically:YES encoding:NSUTF8StringEncoding error:nil];
            NSDictionary *locInfo = @{
                @"CFBundleIdentifier": @"com.example.loc",
                @"CFBundleName": @"SoundBox",
                @"CFBundleDevelopmentRegion": @"en",
            };
            NSDictionary *table = @{
                @"de": @{@"CFBundleDisplayName": @"Klang\u00dcber"},
                @"en": @{@"CFBundleDisplayName": @"SoundBox"},
            };
            ok = ok &&
                 [locInfo writeToFile:[locApp stringByAppendingPathComponent:@"Contents/Info.plist"] atomically:YES] &&
                 [table writeToFile:[locRes stringByAppendingPathComponent:@"InfoPlist.loctable"] atomically:YES];
        }
        if (ok) {
            NSString *fbid = @"", *fde = @"", *fen = @"";
            ca_bundle_info(flat, @[@"de-DE"], &fbid, &fde);
            ca_bundle_info(flat, @[@"en-US"], &fbid, &fen);
            NSString *lbid = @"", *lde = @"", *len = @"";
            ca_bundle_info(locApp, @[@"de-DE"], &lbid, &lde);
            ca_bundle_info(locApp, @[@"en-US"], &lbid, &len);
            BloodCaOwner *lo = [BloodCaOwner new];
            lo.pid = 77; lo.name = lde; lo.bundleId = lbid; lo.executable = @"SoundBox"; lo.processBundleId = @"";
            ok = [fbid isEqualToString:@"com.example.flat"] &&
                 [fde isEqualToString:@"FlachApp"] &&
                 [fen isEqualToString:@"FlatApp"] &&
                 [lbid isEqualToString:@"com.example.loc"] &&
                 [lde isEqualToString:@"Klang\u00dcber"] &&
                 [len isEqualToString:@"SoundBox"] &&
                 ca_owner_matches(lo, @"klang\u00fcber") &&
                 [[ca_enclosing_app_bundle([flat stringByAppendingPathComponent:@"FlatApp"]) stringByStandardizingPath]
                     isEqualToString:[flat stringByStandardizingPath]];
        }
        [fm removeItemAtPath:tmpRoot error:nil];
        if (!ok) return 0;

        // N6: copy_str truncates on UTF-8 codepoint boundaries (never mid-sequence).
        char small[5];
        copy_str(small, 3, @"a\u30df"); // "a" (1B) + U+30DF (3B) -> "a"
        if (strcmp(small, "a") != 0) return 0;
        copy_str(small, 5, @"a\u30df"); // fits with NUL
        if (strlen(small) != 4) return 0;

        // Read-only process list and running-app queries must succeed without opening hardware.
        if (ca_processes() == nil) return 0;
        if (ca_has_running_app(@"com.example.definitely-not-running-p67")) return 0;
        return 1;
    }
}
