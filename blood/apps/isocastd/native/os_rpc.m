// The control thread owns requests and helper processes. The media worker
// borrows one pixel buffer at a time; it never waits on a plugin or a prompt.
#import <Foundation/Foundation.h>
#import <ApplicationServices/ApplicationServices.h>
#import <AVFoundation/AVFoundation.h>
#import <CoreMediaIO/CoreMediaIO.h>
#import <CoreMediaIO/CMIOSampleBuffer.h>
#import <Security/Security.h>
#import <Security/AuthSession.h>
#import <SystemExtensions/SystemExtensions.h>
#import <VideoToolbox/VideoToolbox.h>
#import <ColorSync/ColorSync.h>
#include <mach/mach.h>
#include <dlfcn.h>
#include <errno.h>
#include <libproc.h>
#include <stdio.h>
#include "../../isocastd-core/native/obs_probe_posix.h"

extern bool iso_relay_start(const char *folder, size_t folder_len, const char *exe, size_t exe_len);
extern void iso_relay_stop(void);
extern void iso_relay_write_orig(const char *msg, size_t len);
extern size_t iso_relay_health_json(char *dst, size_t cap);
extern void iso_pointer_stop(void);
extern NSDictionary *iso_pointer_rpc(NSDictionary *args);
extern size_t blood_vt_health_snapshot(uint64_t *out, size_t max_rows, uint64_t *clock_ns, uint64_t *failures);
#include <dirent.h>
#include <fcntl.h>
#include <mach-o/dyld.h>
#include <os/lock.h>
#include <poll.h>
#include <pthread.h>
#include <signal.h>
#include <stdatomic.h>
#include <stddef.h>
#include <spawn.h>
#include <sys/socket.h>
#include "../../../pkg/reactor/posix/recv_bytes.h"
#include <sys/stat.h>
#include <sys/sysctl.h>
#include <sys/un.h>
#include <sys/wait.h>
#include <time.h>
#include <unistd.h>

static NSDictionary *failure(int code, NSString *message) {
    return @{@"code": @(code), @"message": message ?: @"Platform request failed"};
}

static NSString *text(id obj) {
    return [obj isKindOfClass:NSString.class] ? obj : @"";
}

static uint64_t nanos(void) { return clock_gettime_nsec_np(CLOCK_MONOTONIC_RAW); }

static NSString *permissionURL(NSString *kind) {
    NSString *pane = @{@"screen_recording": @"ScreenCapture", @"camera": @"Camera",
                       @"microphone": @"Microphone", @"system_audio": @"AudioCapture"}[kind];
    if (!pane) return nil;
    return [@"x-apple.systempreferences:com.apple.preference.security?Privacy_" stringByAppendingString:pane];
}

static NSString *mediaPermission(AVMediaType media) {
    switch ([AVCaptureDevice authorizationStatusForMediaType:media]) {
        case AVAuthorizationStatusAuthorized: return @"granted";
        case AVAuthorizationStatusDenied: return @"denied";
        case AVAuthorizationStatusNotDetermined: return @"not_determined";
        case AVAuthorizationStatusRestricted: return @"restricted";
        default: return @"unknown";
    }
}

// Core Audio process taps have their own consent, independent of screen
// capture. Use the same optional entry points as the platform tap backend.
static int (*audioPreflight)(CFStringRef, const void *);
static void (*audioRequest)(CFStringRef, const void *, void (^)(Boolean));

static NSString *audioPermission(void) {
    static dispatch_once_t once;
    dispatch_once(&once, ^{
        void *tcc = dlopen("/System/Library/PrivateFrameworks/TCC.framework/Versions/A/TCC", RTLD_LAZY | RTLD_LOCAL);
        if (tcc) {
            audioPreflight = dlsym(tcc, "TCCAccessPreflight");
            audioRequest = dlsym(tcc, "TCCAccessRequest");
        }
    });
    if (audioPreflight) {
        int result = audioPreflight(CFSTR("kTCCServiceAudioCapture"), NULL);
        if (result == 0) return @"granted";
        if (result == 1) return @"denied";
    }
    return @"not_determined";
}

// Permission indices: 0 screen_recording, 1 camera, 2 microphone, 3 system_audio.
static _Atomic bool g_perm_unasked[4];
static _Atomic uint64_t g_preflight_epoch = 0;
static pthread_mutex_t g_preflight_lock = PTHREAD_MUTEX_INITIALIZER;
static uint64_t g_preflight_cached_epoch = UINT64_MAX;
static uint64_t g_preflight_cached_at = 0;
static bool g_preflight_has_value = false;
static uint8_t g_preflight_granted_mask = 0;

static os_unfair_lock g_perm_lock = OS_UNFAIR_LOCK_INIT;
static bool g_perm_active = false;
static uint64_t g_perm_gen = 0;
static int g_perm_remaining = 0;
static uint64_t g_perm_deadline = 0;

static const uint8_t PREFLIGHT_TAG = 0x40;
static const uint8_t PREFLIGHT_MASK = 0x0f;

static bool graphicSession(void) {
    static dispatch_once_t once;
    static bool graphic = true;
    dispatch_once(&once, ^{
        SecuritySessionId sid = 0;
        SessionAttributeBits attrs = 0;
        OSStatus st = SessionGetInfo(callerSecuritySession, &sid, &attrs);
        graphic = (st != errSessionSuccess) || ((attrs & sessionHasGraphicAccess) != 0);
    });
    return graphic;
}

static void permissionAnswered(int idx, bool granted, uint64_t elapsed_ns) {
    if (idx < 0 || idx >= 4) return;
    bool unasked = !granted && elapsed_ns < 600000000ULL && graphicSession();
    atomic_store_explicit(&g_perm_unasked[idx], unasked, memory_order_relaxed);
    atomic_fetch_add_explicit(&g_preflight_epoch, 1, memory_order_acq_rel);
}

static void permissionStepDone(uint64_t gen) {
    os_unfair_lock_lock(&g_perm_lock);
    if (g_perm_active && g_perm_gen == gen && g_perm_remaining > 0) g_perm_remaining--;
    os_unfair_lock_unlock(&g_perm_lock);
}

static uint8_t preflightStatusByte(void) {
    uint8_t missing = 0;
    if (!CGPreflightScreenCaptureAccess()) missing |= (1u << 0);
    if (![mediaPermission(AVMediaTypeVideo) isEqual:@"granted"]) missing |= (1u << 1);
    if (![mediaPermission(AVMediaTypeAudio) isEqual:@"granted"]) missing |= (1u << 2);
    if (![audioPermission() isEqual:@"granted"]) missing |= (1u << 3);
    return (uint8_t)(PREFLIGHT_TAG | (missing & PREFLIGHT_MASK));
}

// Check which permissions a freshly started, disclaimed isocastd process sees
// granted, so grants made in System Settings report action "restart" instead of
// keeping the user stuck on "open_settings". Cached for 3 seconds.
static bool grantedAfterRestart(uint8_t *out_mask) {
    NSString *exe = NSBundle.mainBundle.executablePath;
    NSString *base = exe.lastPathComponent;
    if (![base isEqual:@"Isocast Engine"] && ![base isEqual:@"isocastd"] && ![base isEqual:@"isocastd-blood"]) return false;
    // Hold the mutex across spawn and wait so concurrent idle cache misses
    // coalesce onto one preflight child instead of spawning duplicates.
    pthread_mutex_lock(&g_preflight_lock);
    uint64_t epoch = atomic_load_explicit(&g_preflight_epoch, memory_order_acquire);
    uint64_t now = nanos();
    if (g_preflight_cached_epoch == epoch && now >= g_preflight_cached_at &&
        now - g_preflight_cached_at < 3000000000ULL) {
        bool ok = g_preflight_has_value;
        if (ok) *out_mask = g_preflight_granted_mask;
        pthread_mutex_unlock(&g_preflight_lock);
        return ok;
    }

    typedef int (*disclaim_fn)(posix_spawnattr_t *, int);
    static dispatch_once_t once;
    static disclaim_fn setdisclaim = NULL;
    dispatch_once(&once, ^{
        setdisclaim = (disclaim_fn)dlsym(RTLD_DEFAULT, "responsibility_spawnattrs_setdisclaim");
    });
    bool ok = false;
    uint8_t granted = 0;
    const char *prog = exe.fileSystemRepresentation;
    if (setdisclaim && prog && *prog) {
        posix_spawnattr_t attr;
        posix_spawn_file_actions_t actions;
        if (posix_spawnattr_init(&attr) == 0) {
            if (posix_spawn_file_actions_init(&actions) == 0) {
                if (posix_spawnattr_setflags(&attr, POSIX_SPAWN_CLOEXEC_DEFAULT) == 0 &&
                    setdisclaim(&attr, 1) == 0 &&
                    posix_spawn_file_actions_addopen(&actions, 0, "/dev/null", O_RDONLY, 0) == 0 &&
                    posix_spawn_file_actions_addopen(&actions, 1, "/dev/null", O_WRONLY, 0) == 0 &&
                    posix_spawn_file_actions_addopen(&actions, 2, "/dev/null", O_WRONLY, 0) == 0) {
                    char arg[] = "--preflight-permissions";
                    char *argv[3] = { (char *)prog, arg, NULL };
                    char *envp[1] = { NULL };
                    pid_t pid = 0;
                    if (posix_spawn(&pid, prog, &actions, &attr, argv, envp) == 0 && pid > 0) {
                        uint64_t limit = nanos() + 2000000000ULL;
                        int st = 0;
                        bool reaped = false;
                        while (nanos() < limit) {
                            pid_t r = waitpid(pid, &st, WNOHANG);
                            if (r == pid) { reaped = true; break; }
                            if (r < 0 && errno != EINTR) break;
                            struct timespec ts = {0, 10000000L};
                            nanosleep(&ts, NULL);
                        }
                        if (!reaped) {
                            (void)kill(pid, SIGKILL);
                            while (waitpid(pid, &st, 0) < 0 && errno == EINTR) {}
                        } else if (WIFEXITED(st)) {
                            uint8_t code = (uint8_t)WEXITSTATUS(st);
                            if ((code & (uint8_t)~PREFLIGHT_MASK) == PREFLIGHT_TAG) {
                                granted = (uint8_t)(~code & PREFLIGHT_MASK);
                                ok = true;
                            }
                        }
                    }
                }
                posix_spawn_file_actions_destroy(&actions);
            }
            posix_spawnattr_destroy(&attr);
        }
    }
    g_preflight_cached_epoch = epoch;
    g_preflight_cached_at = nanos();
    g_preflight_has_value = ok;
    g_preflight_granted_mask = granted;
    pthread_mutex_unlock(&g_preflight_lock);
    if (ok) *out_mask = granted;
    return ok;
}

static NSDictionary *permissionReport(bool check_restart) {
    NSBundle *outer = nil;
    NSString *path = NSBundle.mainBundle.executablePath;
    while (path.length > 1) {
        if ([path.pathExtension isEqual:@"app"]) outer = [NSBundle bundleWithPath:path];
        path = path.stringByDeletingLastPathComponent;
    }
    NSString *app = outer.bundlePath.lastPathComponent.stringByDeletingPathExtension ?: NSProcessInfo.processInfo.processName;
    // Accessibility is a separate trust domain. The v1 report enumerates
    // only capture permissions; never use AX trust as a substitute for one.
    (void)AXIsProcessTrusted();
    NSMutableDictionary *report = [@{@"app": app,
        @"screen_recording": CGPreflightScreenCaptureAccess() ? @"granted" : @"not_granted",
        @"camera": mediaPermission(AVMediaTypeVideo), @"microphone": mediaPermission(AVMediaTypeAudio),
        @"system_audio": audioPermission()} mutableCopy];
    NSArray<NSString *> *keys = @[@"screen_recording", @"camera", @"microphone", @"system_audio"];
    NSArray<NSString *> *labels = @[@"Screen recording", @"Camera", @"Microphone", @"System audio"];
    // Only a bundled engine with a decided refusal (denied or not_granted) can
    // have been flipped on in System Settings and be waiting on a restart.
    // Run the preflight child only when the caller explicitly opts in (idle
    // callers that surface the restart action), never from the media thread.
    bool any_decided_missing = false;
    if (check_restart && outer != nil) {
        for (NSString *key in keys) {
            NSString *st = report[key];
            if ([st isEqual:@"denied"] || [st isEqual:@"not_granted"]) {
                any_decided_missing = true;
                break;
            }
        }
    }
    uint8_t fresh_mask = 0;
    bool has_fresh = check_restart && any_decided_missing && grantedAfterRestart(&fresh_mask);
    NSMutableArray *details = [NSMutableArray array];
    NSDictionary *needs = @{@"screen_recording": @"displays, windows, apps and desktop audio",
        @"camera": @"cameras, capture cards and iPhone or iPad screens",
        @"microphone": @"microphones and audio interfaces",
        @"system_audio": @"system and app audio without screen recording (macOS 14.2+)"};
    for (NSUInteger i = 0; i < keys.count; ++i) {
        NSString *key = keys[i];
        NSString *state = report[key];
        BOOL granted = [state isEqual:@"granted"];
        BOOL screen = [key isEqual:@"screen_recording"];
        BOOL restart = screen && !granted;
        BOOL waiting = !granted && has_fresh && ((fresh_mask & (1u << i)) != 0);
        BOOL unasked = !granted && atomic_load_explicit(&g_perm_unasked[i], memory_order_relaxed);
        NSString *action = @"none", *next = nil;
        if (granted) {
            action = @"none";
        } else if (waiting) {
            action = @"restart";
            next = [NSString stringWithFormat:@"%@ is turned on in System Settings, but isocastd sees it only once it starts again: restart it (`isocast restart`).", labels[i]];
        } else if (screen) {
            action = @"open_settings";
            next = [NSString stringWithFormat:@"Allow %@%@ in System Settings > Privacy & Security (if it isn't listed, run isocast permissions --request screen_recording), then restart isocastd.",
                    app, outer ? @"" : @" or the app that launched it"];
        } else if (unasked) {
            action = @"open_settings";
            next = [NSString stringWithFormat:@"macOS refused %@ access without asking. Turn on %@ in System Settings > Privacy & Security or update %@.",
                    labels[i].lowercaseString, app, app];
        } else if ([state isEqual:@"restricted"]) {
            action = @"ask_administrator";
            next = @"Ask this Mac's administrator to allow access.";
        } else if ([state isEqual:@"not_determined"]) {
            action = @"request";
            next = [NSString stringWithFormat:@"Run isocast permissions --request %@ to ask for access.", key];
        } else {
            action = @"open_settings";
            next = [NSString stringWithFormat:@"Allow %@%@ in System Settings > Privacy & Security.", app,
                    outer ? @"" : @" or the app that launched it"];
        }
        NSMutableDictionary *detail = [@{@"permission": key, @"app": app, @"state": state, @"action": action,
            @"needed_for": needs[key], @"settings_url": permissionURL(key),
            @"restart_after_granting": @(restart), @"denied_without_prompt": @(unasked)} mutableCopy];
        if (outer) detail[@"app_path"] = outer.bundlePath;
        if (next) detail[@"next_step"] = next;
        [details addObject:detail];
    }
    report[@"details"] = details;
    return report;
}

static NSDictionary *permissionCall(NSString *method, NSDictionary *p) {
    if ([method isEqual:@"preflight_permissions"]) return @{@"status": @(preflightStatusByte())};
    bool check_restart = [p[@"check_restart"] isEqual:@YES];
    if ([method isEqual:@"permissions"]) return permissionReport(check_restart);
    if ([method isEqual:@"request_permissions_cancel"]) {
        os_unfair_lock_lock(&g_perm_lock);
        g_perm_gen++;
        g_perm_active = false;
        g_perm_remaining = 0;
        os_unfair_lock_unlock(&g_perm_lock);
        return @{@"ok": @YES};
    }
    if ([method isEqual:@"request_permissions_poll"]) {
        os_unfair_lock_lock(&g_perm_lock);
        bool done = !g_perm_active || g_perm_remaining <= 0 || nanos() >= g_perm_deadline;
        if (done) {
            g_perm_active = false;
            g_perm_remaining = 0;
        }
        os_unfair_lock_unlock(&g_perm_lock);
        if (!done) return @{@"pending": @YES};
        atomic_fetch_add_explicit(&g_preflight_epoch, 1, memory_order_acq_rel);
        return permissionReport(check_restart);
    }
    id only = p[@"permission"];
    if (only == NSNull.null) only = nil;
    NSString *url = only ? permissionURL(text(only)) : nil;
    if (only && !url) return failure(-32602, @"params.permission: unknown permission");
    if ([method isEqual:@"open_permission_settings"]) {
        if (!url) return failure(-32602, @"params.permission: required");
        NSError *err = nil;
        NSTask *task = [NSTask launchedTaskWithExecutableURL:[NSURL fileURLWithPath:@"/usr/bin/open"]
            arguments:@[url] error:&err terminationHandler:nil];
        if (!task) return failure(-32000, err.localizedDescription);
        [task waitUntilExit];
        if (task.terminationStatus) return failure(-32000, @"Could not open System Settings");
        atomic_fetch_add_explicit(&g_preflight_epoch, 1, memory_order_acq_rel);
        return @{@"url": url};
    }
    if (![method isEqual:@"request_permissions"] && ![method isEqual:@"request_permissions_start"]) {
        return failure(-32003, @"Unsupported permission request");
    }
    // TCC can terminate an executable which requests protected media
    // without the corresponding usage description. Check before any prompt.
    for (NSString *key in @[@"camera", @"microphone", @"system_audio"]) {
        if (only && ![only isEqual:key]) continue;
        BOOL camera = [key isEqual:@"camera"];
        BOOL audio = [key isEqual:@"system_audio"];
        NSString *state = audio ? audioPermission() : mediaPermission(camera ? AVMediaTypeVideo : AVMediaTypeAudio);
        NSString *usage = audio ? @"NSAudioCaptureUsageDescription" :
            camera ? @"NSCameraUsageDescription" : @"NSMicrophoneUsageDescription";
        if ([state isEqual:@"not_determined"] && !text([NSBundle.mainBundle objectForInfoDictionaryKey:usage]).length)
            return failure(-32003, [NSString stringWithFormat:@"request_permissions: run the bundled engine with %@ to request %@", usage, key]);
    }
    BOOL want_screen = (!only || [only isEqual:@"screen_recording"]) && !CGPreflightScreenCaptureAccess();
    BOOL want_cam = (!only || [only isEqual:@"camera"]) && [mediaPermission(AVMediaTypeVideo) isEqual:@"not_determined"];
    BOOL want_mic = (!only || [only isEqual:@"microphone"]) && [mediaPermission(AVMediaTypeAudio) isEqual:@"not_determined"];
    BOOL want_audio = (!only || [only isEqual:@"system_audio"]) && [audioPermission() isEqual:@"not_determined"] && audioRequest != NULL;
    int count = (want_screen ? 1 : 0) + (want_cam ? 1 : 0) + (want_mic ? 1 : 0) + (want_audio ? 1 : 0);
    if (count == 0) {
        atomic_fetch_add_explicit(&g_preflight_epoch, 1, memory_order_acq_rel);
        return permissionReport(check_restart);
    }
    os_unfair_lock_lock(&g_perm_lock);
    if (g_perm_active && g_perm_remaining > 0 && nanos() < g_perm_deadline) {
        os_unfair_lock_unlock(&g_perm_lock);
        return failure(-32001, @"request_permissions: another permission prompt is already open");
    }
    uint64_t gen = ++g_perm_gen;
    g_perm_active = true;
    g_perm_remaining = count;
    uint64_t started = nanos();
    g_perm_deadline = started + 60ULL * NSEC_PER_SEC;
    os_unfair_lock_unlock(&g_perm_lock);

    // Dispatch every prompt without blocking the daemon's reactor thread.
    if (want_screen) {
        dispatch_async(dispatch_get_global_queue(DISPATCH_QUEUE_PRIORITY_DEFAULT, 0), ^{
            (void)CGRequestScreenCaptureAccess();
            atomic_fetch_add_explicit(&g_preflight_epoch, 1, memory_order_acq_rel);
            permissionStepDone(gen);
        });
    }
    if (want_cam) {
        [AVCaptureDevice requestAccessForMediaType:AVMediaTypeVideo completionHandler:^(BOOL granted) {
            permissionAnswered(1, granted, nanos() - started);
            permissionStepDone(gen);
        }];
    }
    if (want_mic) {
        [AVCaptureDevice requestAccessForMediaType:AVMediaTypeAudio completionHandler:^(BOOL granted) {
            permissionAnswered(2, granted, nanos() - started);
            permissionStepDone(gen);
        }];
    }
    if (want_audio) {
        audioRequest(CFSTR("kTCCServiceAudioCapture"), NULL, ^(Boolean granted) {
            permissionAnswered(3, granted != 0, nanos() - started);
            permissionStepDone(gen);
        });
    }
    return @{@"pending": @YES};
}

static NSString *const cameraID = @"dev.isocast.isocastd.camera";

// Only the release engine, inside the installed app, may manage the
// extension. In particular, ad hoc signing a loose command is insufficient.
static NSString *embeddedCameraVersion(void) {
    static dispatch_once_t once;
    static NSString *cached;
    dispatch_once(&once, ^{
        NSBundle *engine = NSBundle.mainBundle;
        NSString *path = engine.bundlePath.stringByResolvingSymlinksInPath;
        if (![path hasPrefix:@"/Applications/"] || ![path.pathExtension isEqual:@"app"] ||
            ![path.pathComponents[2].pathExtension isEqual:@"app"] ||
            ![engine.bundleIdentifier isEqual:@"dev.isocast.isocastd"]) return;
        NSURL *url = [engine.bundleURL URLByAppendingPathComponent:
            @"Contents/Library/SystemExtensions/dev.isocast.isocastd.camera.systemextension"];
        NSBundle *extension = [NSBundle bundleWithURL:url];
        if (![extension.bundleIdentifier isEqual:cameraID]) return;
        SecCodeRef code = NULL;
        SecRequirementRef rule = NULL;
        OSStatus err = SecCodeCopySelf(kSecCSDefaultFlags, &code);
        if (!err) err = SecRequirementCreateWithString(CFSTR("anchor apple generic and identifier \"dev.isocast.isocastd\" and certificate leaf[subject.OU] = \"9G68SMNHEU\""), kSecCSDefaultFlags, &rule);
        if (!err) err = SecCodeCheckValidity(code, kSecCSDefaultFlags, rule);
        if (rule) CFRelease(rule);
        if (code) CFRelease(code);
        cached = err ? nil : [extension objectForInfoDictionaryKey:@"CFBundleVersion"];
    });
    return cached;
}

@interface IsoCameraRequest : NSObject <OSSystemExtensionRequestDelegate>
@property(strong) dispatch_semaphore_t done;
@property(copy) NSString *error;
@property(copy) NSArray<OSSystemExtensionProperties *> *builds;
@property BOOL removing;
@property BOOL restart;
@property BOOL absent;
@property BOOL needsApproval;
@property BOOL waitForApproval;
@property BOOL timedOut;
@end

@implementation IsoCameraRequest
- (void)requestNeedsUserApproval:(OSSystemExtensionRequest *)request {
    (void)request;
    if (self.removing) return;
    self.needsApproval = YES;
    if (self.waitForApproval) {
        fprintf(stderr, "Approve Isocast Virtual Camera in System Settings > General > Login Items & Extensions > Camera Extensions.\n");
        fputs("needs-approval\n", stdout);
        fflush(stdout);
        return;
    }
    self.error = @"Allow Isocast Virtual Camera in System Settings > General > Login Items & Extensions > Camera Extensions, then start it again.";
    dispatch_semaphore_signal(self.done);
}
- (OSSystemExtensionReplacementAction)request:(OSSystemExtensionRequest *)request
    actionForReplacingExtension:(OSSystemExtensionProperties *)old withExtension:(OSSystemExtensionProperties *)next {
    (void)request; (void)old; (void)next;
    return OSSystemExtensionReplacementActionReplace;
}
- (void)request:(OSSystemExtensionRequest *)request foundProperties:(NSArray<OSSystemExtensionProperties *> *)properties {
    (void)request;
    self.builds = properties;
    dispatch_semaphore_signal(self.done);
}
- (void)request:(OSSystemExtensionRequest *)request didFinishWithResult:(OSSystemExtensionRequestResult)result {
    (void)request;
    self.restart = result == OSSystemExtensionRequestWillCompleteAfterReboot;
    dispatch_semaphore_signal(self.done);
}
- (void)request:(OSSystemExtensionRequest *)request didFailWithError:(NSError *)err {
    (void)request;
    if (self.removing && [err.domain isEqual:OSSystemExtensionErrorDomain] && err.code == OSSystemExtensionErrorExtensionNotFound)
        self.absent = YES;
    else self.error = err.localizedDescription;
    dispatch_semaphore_signal(self.done);
}
@end

typedef enum { Inspect, Activate, Remove } ExtensionAction;

static IsoCameraRequest *extensionRequestWithWait(ExtensionAction action, BOOL waitForApproval) {
    dispatch_queue_t queue = dispatch_queue_create("dev.isocast.camera.request", DISPATCH_QUEUE_SERIAL);
    OSSystemExtensionRequest *request;
    if (action == Inspect) request = [OSSystemExtensionRequest propertiesRequestForExtension:cameraID queue:queue];
    else if (action == Activate) request = [OSSystemExtensionRequest activationRequestForExtension:cameraID queue:queue];
    else request = [OSSystemExtensionRequest deactivationRequestForExtension:cameraID queue:queue];
    IsoCameraRequest *observer = [IsoCameraRequest new];
    observer.done = dispatch_semaphore_create(0);
    observer.removing = action == Remove;
    observer.waitForApproval = action == Activate && waitForApproval;
    request.delegate = observer;
    [[OSSystemExtensionManager sharedManager] submitRequest:request];
    int64_t secs = observer.waitForApproval ? 900 : (action == Remove ? 240 : 15);
    if (dispatch_semaphore_wait(observer.done, dispatch_time(DISPATCH_TIME_NOW, secs * NSEC_PER_SEC))) {
        observer.timedOut = YES;
        observer.error = @"macOS did not answer the virtual camera request in time";
    }
    request.delegate = nil;
    return observer;
}

static IsoCameraRequest *extensionRequest(ExtensionAction action) {
    return extensionRequestWithWait(action, NO);
}

static NSString *sortedJsonLine(NSDictionary *values) {
    NSData *data = [NSJSONSerialization dataWithJSONObject:values options:NSJSONWritingSortedKeys error:NULL];
    if (!data) return @"";
    NSString *text = [[NSString alloc] initWithData:data encoding:NSUTF8StringEncoding] ?: @"";
    return [text stringByAppendingString:@"\n"];
}

static NSDictionary *cameraExtensionCli(NSString *method, NSDictionary *args) {
    NSString *embedded = embeddedCameraVersion();
    if ([method isEqual:@"camera_extension_state"]) {
        if (!embedded) {
            return @{@"status": @1, @"stdout": sortedJsonLine(@{@"error": @"this engine doesn't carry the camera extension"})};
        }
        IsoCameraRequest *query = extensionRequest(Inspect);
        if (query.error) {
            return @{@"status": @1, @"stdout": sortedJsonLine(@{@"error": query.error})};
        }
        NSMutableArray *builds = [NSMutableArray array];
        BOOL current = NO, waiting = NO, enabled = NO;
        for (OSSystemExtensionProperties *p in query.builds) {
            [builds addObject:@{
                @"version": p.bundleVersion ?: @"",
                @"short_version": p.bundleShortVersion ?: @"",
                @"enabled": @(p.isEnabled),
                @"awaiting_approval": @(p.isAwaitingUserApproval),
                @"uninstalling": @(p.isUninstalling),
            }];
            if (p.isUninstalling) continue;
            if (p.isEnabled) {
                enabled = YES;
                if ([p.bundleVersion isEqualToString:embedded]) current = YES;
            }
            if (p.isAwaitingUserApproval) waiting = YES;
        }
        NSString *state = current ? @"current" : enabled ? @"outdated" : waiting ? @"waiting" : @"absent";
        return @{@"status": @0, @"stdout": sortedJsonLine(@{@"state": state, @"embedded_version": embedded, @"builds": builds})};
    }
    if (!embedded) {
        return @{@"status": @1, @"stderr": @"Install the signed Isocast host app directly in /Applications first; see docs/virtual-camera.md.\n"};
    }
    if ([method isEqual:@"camera_extension_install"]) {
        BOOL wait = [args[@"wait"] isKindOfClass:NSNumber.class] && [args[@"wait"] boolValue];
        IsoCameraRequest *res = extensionRequestWithWait(Activate, wait);
        if (res.timedOut) return @{@"status": @2, @"stderr": @"Isocast camera request timed out; check System Settings and retry.\n"};
        if (res.needsApproval && !wait) return @{@"status": @2, @"stderr": @"Approve Isocast Virtual Camera in System Settings > General > Login Items & Extensions > Camera Extensions.\n"};
        if (res.error) return @{@"status": @1, @"stderr": [NSString stringWithFormat:@"Isocast camera activation failed: %@\n", res.error]};
        if (res.restart) return @{@"status": @2, @"stderr": @"Restart macOS to finish activating the Isocast camera; keep its host app until then.\n"};
        return @{@"status": @0, @"stderr": @"Isocast camera activated.\n"};
    }
    if ([method isEqual:@"camera_extension_uninstall"]) {
        IsoCameraRequest *query = extensionRequest(Inspect);
        if (query.error) return @{@"status": @1, @"stderr": [NSString stringWithFormat:@"Isocast camera deactivation failed: %@\n", query.error]};
        BOOL present = NO, current = NO;
        NSString *other = nil;
        for (OSSystemExtensionProperties *p in query.builds) {
            if (p.isUninstalling) continue;
            if (p.isEnabled || p.isAwaitingUserApproval) present = YES;
            if (p.isEnabled) {
                if ([p.bundleVersion isEqualToString:embedded]) current = YES;
                else other = p.bundleVersion;
            }
        }
        if (!present) return @{@"status": @0, @"stderr": @"Isocast camera is already absent.\n"};
        if (!current && other) {
            IsoCameraRequest *update = extensionRequest(Activate);
            if (update.error || update.restart) {
                return @{@"status": @1, @"stderr": [NSString stringWithFormat:@"Isocast camera deactivation failed: couldn't replace the active build %@ with this app's\n", other]};
            }
        }
        IsoCameraRequest *res = extensionRequest(Remove);
        if (res.timedOut) return @{@"status": @2, @"stderr": @"Isocast camera request timed out; check System Settings and retry.\n"};
        if (res.absent) return @{@"status": @0, @"stderr": @"Isocast camera is already absent from this deactivation request.\n"};
        if (res.error) return @{@"status": @1, @"stderr": [NSString stringWithFormat:@"Isocast camera deactivation failed: %@\n", res.error]};
        if (res.restart) return @{@"status": @2, @"stderr": @"Restart macOS to finish deactivating the Isocast camera; keep its host app until then.\n"};
        return @{@"status": @0, @"stderr": @"Isocast camera deactivated.\n"};
    }
    return @{@"status": @1};
}

// The same sink UID, stream, mode negotiation and sample tags as the
// platform camera transport. Render directly into its bounded BGRA pool.
#define CAMERA_UID CFSTR("D07A1962-6A48-4BD3-9074-DA9D25FC0141")
#define VCAM_POOL_LIMIT 8
typedef struct {
    CMIODeviceID device;
    CMIOStreamID stream;
    CMSimpleQueueRef queue;
    CMVideoFormatDescriptionRef format;
    CVPixelBufferPoolRef pool;
    CFDictionaryRef pool_aux;
    uint32_t width, height, fps;
    uint64_t sequence;
    uint64_t generation, sent, dropped, lastPTS, latency[256];
} IsocastCamera;

static CMIOObjectPropertyAddress address(CMIOObjectPropertySelector selector) {
    return (CMIOObjectPropertyAddress){selector, kCMIOObjectPropertyScopeGlobal, kCMIOObjectPropertyElementMain};
}
static OSStatus get(CMIOObjectID object, CMIOObjectPropertySelector selector, UInt32 size, void *value) {
    CMIOObjectPropertyAddress a = address(selector);
    UInt32 used = 0;
    return CMIOObjectGetPropertyData(object, &a, 0, NULL, size, &used, value);
}
static OSStatus set(CMIOObjectID object, CMIOObjectPropertySelector selector, UInt32 size, const void *value) {
    CMIOObjectPropertyAddress a = address(selector);
    return CMIOObjectSetPropertyData(object, &a, 0, NULL, size, value);
}
static CMIOObjectID *objects(CMIOObjectID parent, CMIOObjectPropertySelector selector, UInt32 *count) {
    CMIOObjectPropertyAddress a = address(selector);
    UInt32 size = 0;
    *count = 0;
    if (CMIOObjectGetPropertyDataSize(parent, &a, 0, NULL, &size) || size > 65536) return NULL;
    CMIOObjectID *ids = calloc(1, size);
    if (ids && !get(parent, selector, size, ids)) *count = size / sizeof(*ids);
    return ids;
}
static void altered(CMIOStreamID stream, void *element, void *context) {
    (void)stream; (void)element; (void)context;
}

static IsocastCamera *openCamera(uint32_t width, uint32_t height, uint32_t fps, int32_t *error, int32_t *stage) {
    *stage = 1;
    *error = -1; // Missing extension, distinct from native failures.
    IsocastCamera *camera = calloc(1, sizeof(*camera));
    if (!camera) { *error = -2; return NULL; }
    camera->width = width; camera->height = height; camera->fps = fps;
    UInt32 count = 0;
    CMIOObjectID *ids = objects(kCMIOObjectSystemObject, kCMIOHardwarePropertyDevices, &count);
    for (UInt32 i = 0; i < count; i++) {
        CFStringRef uid = NULL;
        if (!get(ids[i], kCMIODevicePropertyDeviceUID, sizeof(uid), &uid) && uid) {
            if (CFEqual(uid, CAMERA_UID)) camera->device = ids[i];
            CFRelease(uid);
        }
    }
    free(ids);
    if (!camera->device) { free(camera); return NULL; }
    *stage = 2;
    ids = objects(camera->device, kCMIODevicePropertyStreams, &count);
    for (UInt32 i = 0; i < count; i++) {
        UInt32 direction = 1;
        CFStringRef name = NULL;
        if (!get(ids[i], kCMIOStreamPropertyDirection, sizeof(direction), &direction) && direction == 0
            && !get(ids[i], kCMIOObjectPropertyName, sizeof(name), &name) && name) {
            if (CFEqual(name, CFSTR("Isocast Camera Sink"))) {
                if (camera->stream) { CFRelease(name); free(ids); free(camera); return NULL; }
                camera->stream = ids[i];
            }
            CFRelease(name);
        }
    }
    free(ids);
    if (!camera->stream) { free(camera); return NULL; }
    *stage = 3;
    CFArrayRef formats = NULL;
    *error = get(camera->stream, kCMIOStreamPropertyFormatDescriptions, sizeof(formats), &formats);
    if (!*error && !formats) *error = -3;
    CMFormatDescriptionRef selected = NULL;
    if (!*error && formats) {
        for (CFIndex i = 0; i < CFArrayGetCount(formats); i++) {
            CMFormatDescriptionRef format = (CMFormatDescriptionRef)CFArrayGetValueAtIndex(formats, i);
            CMVideoDimensions dims = CMVideoFormatDescriptionGetDimensions(format);
            if (dims.width == (int32_t)width && dims.height == (int32_t)height && CMFormatDescriptionGetMediaSubType(format) == kCVPixelFormatType_32BGRA) selected = format;
        }
        *error = selected ? set(camera->stream, kCMIOStreamPropertyFormatDescription, sizeof(selected), &selected) : -3;
        CFRelease(formats);
    }
    Float64 rate = fps;
    if (!*error) *stage = 4;
    if (!*error) *error = set(camera->stream, kCMIOStreamPropertyFrameRate, sizeof(rate), &rate);
    if (!*error) { *stage = 5; *error = CMIOStreamCopyBufferQueue(camera->stream, altered, NULL, &camera->queue); }
    bool started = false;
    if (!*error) {
        *stage = 6;
        *error = CMIODeviceStartStream(camera->device, camera->stream);
        started = (*error == 0);
    }
    // Re-read the active sink format and rate after starting to catch a race
    // with another caller's `setStreamProperties` before the sink locked.
    if (!*error) {
        CMFormatDescriptionRef active = NULL;
        OSStatus fs = get(camera->stream, kCMIOStreamPropertyFormatDescription, sizeof(active), &active);
        bool format_ok = false;
        if (!fs && active) {
            CMVideoDimensions dims = CMVideoFormatDescriptionGetDimensions(active);
            format_ok = dims.width == (int32_t)width && dims.height == (int32_t)height
                && CMFormatDescriptionGetMediaSubType(active) == kCVPixelFormatType_32BGRA;
            CFRelease(active);
        }
        Float64 active_rate = 0;
        OSStatus rs = get(camera->stream, kCMIOStreamPropertyFrameRate, sizeof(active_rate), &active_rate);
        bool rate_ok = !rs && fabs(active_rate - rate) < 0.01;
        if (!format_ok) { *stage = 3; *error = fs ? fs : -4; }
        else if (!rate_ok) { *stage = 4; *error = rs ? rs : -4; }
    }
    if (!*error) {
        @autoreleasepool {
            NSDictionary *attrs = @{
                (__bridge NSString *)kCVPixelBufferPixelFormatTypeKey: @(kCVPixelFormatType_32BGRA),
                (__bridge NSString *)kCVPixelBufferWidthKey: @(width),
                (__bridge NSString *)kCVPixelBufferHeightKey: @(height),
                (__bridge NSString *)kCVPixelBufferIOSurfacePropertiesKey: @{},
                (__bridge NSString *)kCVPixelBufferMetalCompatibilityKey: @YES,
            };
            CVReturn pr = CVPixelBufferPoolCreate(NULL, NULL, (__bridge CFDictionaryRef)attrs, &camera->pool);
            if (pr != kCVReturnSuccess || !camera->pool) {
                *stage = 5;
                *error = pr ? pr : -2;
            } else {
                NSDictionary *aux = @{
                    (__bridge NSString *)kCVPixelBufferPoolAllocationThresholdKey: @(VCAM_POOL_LIMIT),
                };
                camera->pool_aux = (CFDictionaryRef)CFBridgingRetain(aux);
            }
        }
    }
    if (*error) {
        if (started) CMIODeviceStopStream(camera->device, camera->stream);
        if (camera->pool) CFRelease(camera->pool);
        if (camera->pool_aux) CFRelease(camera->pool_aux);
        if (camera->queue) CFRelease(camera->queue);
        free(camera); return NULL;
    }
    return camera;
}

static CMSampleBufferRef sample(CVPixelBufferRef pixels, int64_t pts, uint32_t fps, CMVideoFormatDescriptionRef *cached) {
    if (!CVPixelBufferGetIOSurface(pixels) || CVPixelBufferGetPixelFormatType(pixels) != kCVPixelFormatType_32BGRA) return NULL;
    CVBufferSetAttachment(pixels, kCVImageBufferColorPrimariesKey, kCVImageBufferColorPrimaries_ITU_R_709_2, kCVAttachmentMode_ShouldPropagate);
    CVBufferSetAttachment(pixels, kCVImageBufferTransferFunctionKey, kCVImageBufferTransferFunction_ITU_R_709_2, kCVAttachmentMode_ShouldPropagate);
    CVBufferSetAttachment(pixels, kCVImageBufferYCbCrMatrixKey, kCVImageBufferYCbCrMatrix_ITU_R_709_2, kCVAttachmentMode_ShouldPropagate);
    CMVideoFormatDescriptionRef format = NULL;
    if (cached && *cached && CMVideoFormatDescriptionMatchesImageBuffer(*cached, pixels)) {
        format = (CMVideoFormatDescriptionRef)CFRetain(*cached);
    } else {
        if (CMVideoFormatDescriptionCreateForImageBuffer(NULL, pixels, &format)) return NULL;
        if (cached) {
            if (*cached) CFRelease(*cached);
            *cached = (CMVideoFormatDescriptionRef)CFRetain(format);
        }
    }
    CMSampleTimingInfo timing = { CMTimeMake(1, fps), CMTimeMake(pts, 1000000000), kCMTimeInvalid };
    CMSampleBufferRef buffer = NULL;
    OSStatus result = CMSampleBufferCreateReadyWithImageBuffer(NULL, pixels, format, &timing, &buffer);
    CFRelease(format);
    return result ? NULL : buffer;
}
static void closeCamera(IsocastCamera *camera) {
    // Drain only when stop succeeded; otherwise CMIO may still dequeue from
    // this single-consumer queue concurrently.
    if (CMIODeviceStopStream(camera->device, camera->stream) == 0) {
        const void *buffer;
        while ((buffer = CMSimpleQueueDequeue(camera->queue))) CFRelease(buffer);
    }
    if (camera->format) CFRelease(camera->format);
    if (camera->pool) {
        CVPixelBufferPoolFlush(camera->pool, kCVPixelBufferPoolFlushExcessBuffers);
        CFRelease(camera->pool);
    }
    if (camera->pool_aux) CFRelease(camera->pool_aux);
    CFRelease(camera->queue);
    free(camera);
}

extern int32_t blood_iosurf_bind_external(uint64_t, CVPixelBufferRef);
extern CVPixelBufferRef blood_iosurf_copy_pixel_buffer(uint64_t);
static os_unfair_lock cameraLock = OS_UNFAIR_LOCK_INIT;
static IsocastCamera *sink;
static NSDictionary *lastCamera;

static int compareLatency(const void *a, const void *b) {
    uint64_t x = *(const uint64_t *)a, y = *(const uint64_t *)b;
    return (x > y) - (x < y);
}

static NSDictionary *cameraCounters(IsocastCamera *camera) {
    uint64_t values[256];
    size_t count = MIN(camera->sent, 256);
    memcpy(values, camera->latency, count * sizeof(*values));
    qsort(values, count, sizeof(*values), compareLatency);
    return @{@"frames_sent": @(camera->sent), @"frames_dropped": @(camera->dropped),
             @"enqueue_latency_us": @{@"p50": @(count ? values[(count - 1) / 2] : 0),
                                      @"p99": @(count ? values[(count - 1) * 99 / 100] : 0)}};
}

static void stopCamera(void) {
    os_unfair_lock_lock(&cameraLock);
    IsocastCamera *camera = sink;
    sink = NULL;
    os_unfair_lock_unlock(&cameraLock);
    if (camera) {
        lastCamera = cameraCounters(camera);
        closeCamera(camera);
    }
}

// Negative PTS borrows a surface. The caller unbinds it on every return
// path. After the fence, CMIO retains the buffer until the consumer is done.
// A stop/start between the two operations invalidates the old generation.
bool iso_camera_frame(uint64_t generation, uint64_t token, int64_t pts) {
    if (!os_unfair_lock_trylock(&cameraLock)) return false;
    IsocastCamera *camera = sink;
    bool ok = false;
    if (camera && camera->generation == generation) {
        CVPixelBufferRef pixels = NULL;
        if (pts < 0) {
            if (CMSimpleQueueGetCount(camera->queue) < CMSimpleQueueGetCapacity(camera->queue) &&
                !CVPixelBufferPoolCreatePixelBufferWithAuxAttributes(NULL, camera->pool, camera->pool_aux, &pixels)) {
                ok = blood_iosurf_bind_external(token, pixels) == 0;
            }
            if (!ok) camera->dropped++;
        } else if ((uint64_t)pts > camera->lastPTS) {
            pixels = blood_iosurf_copy_pixel_buffer(token);
            CMSampleBufferRef buffer = pixels ? sample(pixels, pts, camera->fps, &camera->format) : NULL;
            if (buffer) {
                CMIOSampleBufferSetSequenceNumber(NULL, buffer, ++camera->sequence);
                CMIOSampleBufferSetDiscontinuityFlags(NULL, buffer, 0);
                ok = !CMSimpleQueueEnqueue(camera->queue, buffer);
                if (!ok) CFRelease(buffer);
            }
            if (ok) {
                uint64_t now = clock_gettime_nsec_np(CLOCK_UPTIME_RAW);
                camera->latency[camera->sent++ % 256] = now > (uint64_t)pts ? (now - (uint64_t)pts) / 1000 : 0;
                camera->lastPTS = (uint64_t)pts;
            } else camera->dropped++;
        }
        if (pixels) CFRelease(pixels);
    }
    os_unfair_lock_unlock(&cameraLock);
    return ok;
}

static NSDictionary *cameraCall(NSString *method, NSDictionary *args) {
    NSString *version = embeddedCameraVersion();
    BOOL install = [method isEqual:@"virtual_camera_install"];
    BOOL remove = [method isEqual:@"virtual_camera_remove"];
    BOOL start = [method isEqual:@"virtual_camera_start"];
    if ([method isEqual:@"virtual_camera_stop"]) stopCamera();
    if (remove) {
        if (!version) return failure(-32001, @"virtual_camera: this engine doesn't carry the camera extension; remove a development install with scripts/vcam-uninstall.sh");
        stopCamera();
        // macOS can only remove a matching build. Avoid an administrator
        // prompt when absent, and replace an older active build first.
        IsoCameraRequest *query = extensionRequest(Inspect);
        if (query.error) return failure(-32001, query.error);
        BOOL present = NO, outdated = NO;
        for (OSSystemExtensionProperties *build in query.builds) {
            if (build.isUninstalling) continue;
            if (build.isEnabled || build.isAwaitingUserApproval) present = YES;
            if (build.isEnabled && ![build.bundleVersion isEqual:version]) outdated = YES;
        }
        if (!present) return @{@"message": @"Isocast Virtual Camera isn't installed in macOS; nothing to remove.", @"restart_needed": @NO};
        if (outdated) {
            IsoCameraRequest *update = extensionRequest(Activate);
            if (update.error) return failure(-32001, update.error);
            if (update.restart) return failure(-32001, @"Restart macOS to finish updating Isocast Camera, then remove it.");
        }
        IsoCameraRequest *response = extensionRequest(Remove);
        if (response.error) return failure(-32001, response.error);
        NSString *message = response.restart ? @"Isocast Virtual Camera is removed when you restart your Mac." :
            response.absent ? @"Isocast Virtual Camera isn't installed in macOS; nothing to remove." :
            @"Isocast Virtual Camera was removed from macOS. Starting it again installs it again.";
        lastCamera = nil;
        return @{@"message": message, @"restart_needed": @(response.restart)};
    }
    if (install && !version) return failure(-32001, @"virtual_camera_install: this engine does not carry the signed Isocast Camera extension in /Applications.");
    if (install && sink) return failure(-32001, @"Stop the virtual camera before changing its registration.");
    if (start && !version) return failure(-32001, @"virtual_camera: Isocast Virtual Camera is not installed/approved; start the signed app in /Applications");
    if ((install || start) && version) {
        IsoCameraRequest *query = extensionRequest(Inspect);
        if (query.error) return failure(-32001, query.error);
        BOOL current = NO;
        for (OSSystemExtensionProperties *build in query.builds) {
            if (build.isEnabled && !build.isUninstalling && [build.bundleVersion isEqual:version]) current = YES;
        }
        if (!current) {
            if (![args[@"local"] boolValue]) return failure(-32002, @"virtual_camera: start it once on the engine computer to install or update it");
            IsoCameraRequest *response = extensionRequest(Activate);
            if (response.error) return failure(-32001, response.error);
            if (response.restart) return failure(-32001, @"Restart macOS to finish activating Isocast Camera.");
        }
        if (start && !sink) {
            int32_t error, stage;
            IsocastCamera *camera = openCamera([args[@"width"] unsignedIntValue], [args[@"height"] unsignedIntValue],
                                               [args[@"fps"] unsignedIntValue], &error, &stage);
            if (!camera) return failure(-32001, [NSString stringWithFormat:@"virtual_camera: CoreMediaIO sink failed at stage %d (%d); check the extension and start again", stage, error]);
            camera->generation = [args[@"generation"] unsignedLongLongValue];
            os_unfair_lock_lock(&cameraLock);
            sink = camera;
            os_unfair_lock_unlock(&cameraLock);
            lastCamera = nil;
        }
    }
    NSMutableDictionary *result = [@{@"state": sink ? @"running" : @"stopped", @"removable": version ? @YES : @NO} mutableCopy];
    if (!version) result[@"unavailable_reason"] = @"This engine does not carry the signed Isocast Camera extension in /Applications.";
    if (sink) {
        os_unfair_lock_lock(&cameraLock);
        IsocastCamera snapshot = *sink;
        os_unfair_lock_unlock(&cameraLock);
        [result addEntriesFromDictionary:cameraCounters(&snapshot)];
    } else if (lastCamera) [result addEntriesFromDictionary:lastCamera];
    return result;
}


// isocast-vst3-protocol v1: one JSON line on stdin, two private AF_UNIX
// streams, then 32-bit little-endian length + JSON on the control channel.
// Keep stdin open: EOF is the helper's parent-death watchdog.
enum { maxFrame = 4 * 1024 * 1024, maxHosts = 16 };

static NSString *helperPath(void) {
    char executable[PATH_MAX];
    uint32_t length = sizeof executable;
    if (_NSGetExecutablePath(executable, &length)) return nil;
    NSString *exe = [NSString stringWithUTF8String:executable].stringByResolvingSymlinksInPath;
    NSString *macos = exe.stringByDeletingLastPathComponent;
    NSString *engine = macos.stringByDeletingLastPathComponent.stringByDeletingLastPathComponent;
    NSString *override = NSProcessInfo.processInfo.environment[@"ISOCAST_VST3_BIN"];
    NSMutableArray *candidates = [NSMutableArray array];
    if (override) {
        if (!override.isAbsolutePath) return nil;
        [candidates addObject:override];
    } else {
        [candidates addObject:[macos stringByAppendingPathComponent:@"isocast-vst3"]];
        NSString *helpers = engine.stringByDeletingLastPathComponent;
        if ([macos.lastPathComponent isEqual:@"MacOS"] && [engine.pathExtension isEqual:@"app"] &&
            [helpers.lastPathComponent isEqual:@"Helpers"] && [helpers.stringByDeletingLastPathComponent.lastPathComponent isEqual:@"Contents"])
            [candidates addObject:[helpers.stringByDeletingLastPathComponent stringByAppendingPathComponent:@"MacOS/isocast-vst3"]];
    }
    struct stat own, info;
    if (stat(exe.fileSystemRepresentation, &own)) return nil;
    for (NSString *path in candidates) {
        if (lstat(path.fileSystemRepresentation, &info)) continue;
        if (!S_ISREG(info.st_mode) || (info.st_uid != own.st_uid && info.st_uid != 0) ||
            (info.st_mode & 06022) || access(path.fileSystemRepresentation, X_OK)) return nil;
        return path;
    }
    return nil;
}

static NSArray<NSString *> *vstFolders(void) {
    NSDictionary *env = NSProcessInfo.processInfo.environment;
    NSString *override = env[@"ISOCAST_VST3_PATH"];
    NSMutableOrderedSet *roots = [NSMutableOrderedSet orderedSet];
    if (override) {
        if ([override lengthOfBytesUsingEncoding:NSUTF8StringEncoding] > 65536) return @[];
        for (NSString *s in [override componentsSeparatedByString:@":"]) if (s.length) [roots addObject:s];
    } else {
        [roots addObject:@"/Library/Audio/Plug-Ins/VST3"];
        NSString *home = env[@"HOME"];
        if (home.length) [roots addObject:[home stringByAppendingPathComponent:@"Library/Audio/Plug-Ins/VST3"]];
    }
    return roots.array;
}

static NSString *canonicalDirectory(NSString *path) {
    char resolved[PATH_MAX];
    struct stat st;
    if (!path.length || [path rangeOfString:@"\0"].location != NSNotFound ||
        !realpath(path.fileSystemRepresentation, resolved) || stat(resolved, &st) || !S_ISDIR(st.st_mode)) return nil;
    return [NSString stringWithUTF8String:resolved];
}

static NSString *allowedBundle(NSString *path, NSArray<NSString *> *folders) {
    if (!path.isAbsolutePath || ![path.pathExtension.lowercaseString isEqual:@"vst3"]) return nil;
    NSString *bundle = canonicalDirectory(path);
    if (![bundle.pathExtension.lowercaseString isEqual:@"vst3"]) return nil;
    for (NSString *folder in folders) {
        NSString *root = canonicalDirectory(folder);
        if (root && [bundle hasPrefix:[root stringByAppendingString:@"/"]]) return bundle;
    }
    return nil;
}

static int listener(NSString *path) {
    struct sockaddr_un addr = {.sun_family = AF_UNIX};
    if (strlcpy(addr.sun_path, path.fileSystemRepresentation, sizeof addr.sun_path) >= sizeof addr.sun_path) return -1;
    int fd = socket(AF_UNIX, SOCK_STREAM, 0);
    if (fd < 0) return -1;
    if (fcntl(fd, F_SETFD, FD_CLOEXEC) || fcntl(fd, F_SETFL, O_NONBLOCK) ||
        bind(fd, (struct sockaddr *)&addr, sizeof addr) || listen(fd, 1)) {
        close(fd);
        return -1;
    }
    return fd;
}

static bool waitIO(int fd, short events, uint64_t deadline) {
    for (;;) {
        uint64_t now = nanos();
        if (now >= deadline) return false;
        struct pollfd p = {.fd = fd, .events = events};
        int n = poll(&p, 1, (int)((deadline - now + 999999) / 1000000));
        if (n < 0 && errno == EINTR) continue;
        return n > 0 && (p.revents & events);
    }
}

static bool transfer(int fd, void *bytes, size_t size, bool writing, uint64_t deadline) {
    uint8_t *p = bytes;
    while (size) {
        if (!waitIO(fd, writing ? POLLOUT : POLLIN, deadline)) return false;
        ssize_t n = writing ? send(fd, p, size, MSG_DONTWAIT) : blood_recv_bytes(fd, p, size, MSG_DONTWAIT);
        if (n < 0 && (errno == EINTR || errno == EAGAIN)) continue;
        if (n <= 0) return false;
        size -= (size_t)n;
        p += n;
    }
    return true;
}

static int acceptChannel(int server, pid_t expected, uint8_t role, NSString *token, uint64_t deadline) {
    while (nanos() < deadline) {
        if (!waitIO(server, POLLIN, MIN(deadline, nanos() + 50000000))) {
            siginfo_t info = {0};
            if (!waitid(P_PID, (id_t)expected, &info, WEXITED | WNOHANG | WNOWAIT) && info.si_pid) return -1;
            continue;
        }
        int fd = accept(server, NULL, NULL);
        if (fd < 0) return -1;
        pid_t peer = 0;
        socklen_t size = sizeof peer;
        uint8_t hello[41];
        int one = 1;
        if (!fcntl(fd, F_SETFD, FD_CLOEXEC) && !setsockopt(fd, SOL_SOCKET, SO_NOSIGPIPE, &one, sizeof one) &&
            !getsockopt(fd, SOL_LOCAL, LOCAL_PEERPID, &peer, &size) &&
            size == sizeof peer && peer == expected && transfer(fd, hello, sizeof hello, false, deadline) &&
            !memcmp(hello, "IV3H\1\0\0\0", 8) && hello[8] == role && !timingsafe_bcmp(hello+9, token.UTF8String, 32))
            return fd;
        close(fd);
        return -1;
    }
    return -1;
}

static NSDictionary *parseMessage(NSData *data) {
    id doc = [NSJSONSerialization JSONObjectWithData:data options:0 error:NULL];
    return [doc isKindOfClass:NSDictionary.class] ? doc : nil;
}

static NSDictionary *readMessage(int fd, uint64_t deadline) {
    uint32_t len = 0;
    if (!transfer(fd, &len, sizeof len, false, deadline) || !len || len > maxFrame) return nil;
    NSMutableData *data = [NSMutableData dataWithLength:len];
    if (!transfer(fd, data.mutableBytes, len, false, deadline)) return nil;
    return parseMessage(data);
}

static bool writeMessage(int fd, NSDictionary *message, uint64_t deadline) {
    NSData *data = [NSJSONSerialization dataWithJSONObject:message options:0 error:NULL];
    if (!data.length || data.length > maxFrame) return false;
    uint32_t len = (uint32_t)data.length;
    return transfer(fd, &len, sizeof len, true, deadline) && transfer(fd, (void *)data.bytes, len, true, deadline);
}

static pid_t spawnHelper(NSString *exe, int input) {
    // No shell, inherited service handles, stream credentials or daemon configuration.
    NSMutableArray *environment = [NSMutableArray array];
    NSDictionary *env = NSProcessInfo.processInfo.environment;
    for (NSString *key in @[@"HOME", @"USER", @"LOGNAME", @"TMPDIR", @"PATH", @"LANG", @"LC_ALL", @"LC_CTYPE", @"TZ", @"__CF_USER_TEXT_ENCODING"]) {
        if (env[key]) [environment addObject:[NSString stringWithFormat:@"%@=%@", key, env[key]]];
    }
    char *vars[12] = {0};
    for (NSUInteger i = 0; i < environment.count; i++) vars[i] = (char *)[environment[i] UTF8String];
    char *argv[] = {(char *)exe.fileSystemRepresentation, NULL};
    posix_spawn_file_actions_t files;
    posix_spawnattr_t attr;
    if (posix_spawn_file_actions_init(&files)) return -1;
    if (posix_spawnattr_init(&attr)) { posix_spawn_file_actions_destroy(&files); return -1; }
    pid_t pid = -1;
    if (posix_spawn_file_actions_adddup2(&files, input, STDIN_FILENO) ||
        posix_spawn_file_actions_addopen(&files, STDOUT_FILENO, "/dev/null", O_WRONLY, 0) ||
        posix_spawn_file_actions_addopen(&files, STDERR_FILENO, "/dev/null", O_WRONLY, 0) ||
        posix_spawnattr_setflags(&attr, POSIX_SPAWN_CLOEXEC_DEFAULT | POSIX_SPAWN_SETPGROUP) ||
        posix_spawnattr_setpgroup(&attr, 0) ||
        posix_spawn(&pid, argv[0], &files, &attr, argv, vars)) pid = -1;
    posix_spawnattr_destroy(&attr);
    posix_spawn_file_actions_destroy(&files);
    return pid;
}

static bool number(id v);
static BOOL copyState(NSMutableDictionary *dst, NSDictionary *src);

@interface IsoVstHost : NSObject {
@public
    pid_t pid;
    int input, ctrl, audio;
    uint64_t sequence;
    NSDictionary *ready, *config, *pending;
@private
    // After the initial hello there is exactly one reader. The only handoff
    // to the control thread is a reply paired with the edits preceding it.
    dispatch_queue_t controlQueue;
    dispatch_source_t reader;
    dispatch_semaphore_t received;
    uint32_t frameSize;
    size_t frameUsed;
    NSMutableData *payload;
    NSNumber *expected;
    NSDictionary *latest, *answer, *editsAtReply;
}
- (BOOL)startReader:(BOOL)commands;
- (void)stop;
- (BOOL)launch:(NSString *)exe mode:(NSDictionary *)mode until:(uint64_t)deadline;
- (NSDictionary *)command:(NSDictionary *)cmd;
@end

@implementation IsoVstHost
- (instancetype)init {
    if ((self = [super init])) input = ctrl = audio = -1;
    return self;
}
- (void)dealloc { [self stop]; }
- (void)stop {
    if (reader) dispatch_source_cancel(reader);
    if (ctrl >= 0) {
        if (audio >= 0) writeMessage(ctrl, @{@"cmd": @"shutdown", @"id": @(++sequence)}, nanos() + 20000000);
        close(ctrl);
        ctrl = -1;
    }
    if (audio >= 0) { close(audio); audio = -1; }
    if (input >= 0) { close(input); input = -1; }
    if (pid > 0) {
        // Never leave a process to outlive the owning filter, even if a
        // plugin wedges its own event loop. Reap only our direct child.
        uint64_t until = nanos() + 100000000;
        while (nanos() < until) {
            pid_t rc = waitpid(pid, NULL, WNOHANG);
            if (rc == pid || (rc < 0 && errno == ECHILD)) { pid = 0; return; }
            poll(NULL, 0, 2);
        }
        kill(-pid, SIGKILL);
        kill(pid, SIGKILL);
        while (waitpid(pid, NULL, 0) < 0 && errno == EINTR) {}
        pid = 0;
    }
}
- (BOOL)launch:(NSString *)exe mode:(NSDictionary *)mode until:(uint64_t)deadline {
    BOOL hosting = [mode[@"kind"] isEqual:@"host"];
    char dir[] = "/tmp/iv3-XXXXXXXX";
    if (!mkdtemp(dir)) return NO;
    NSString *root = [NSString stringWithUTF8String:dir];
    NSString *control = [root stringByAppendingPathComponent:@"c"];
    NSString *sound = [root stringByAppendingPathComponent:@"a"];
    int c = listener(control), a = hosting ? listener(sound) : -1;
    int pair[2];
    if (c >= 0 && (!hosting || a >= 0) && !socketpair(AF_UNIX, SOCK_STREAM, 0, pair)) {
        input = pair[0];
        int one = 1;
        setsockopt(input, SOL_SOCKET, SO_NOSIGPIPE, &one, sizeof one);
        fcntl(input, F_SETFD, FD_CLOEXEC);
        pid = spawnHelper(exe, pair[1]);
        close(pair[1]);
        if (pid > 0) {
            uint8_t random[16];
            arc4random_buf(random, sizeof random);
            NSMutableString *token = [NSMutableString stringWithCapacity:32];
            for (unsigned i = 0; i < sizeof random; i++) [token appendFormat:@"%02x", random[i]];
            NSMutableDictionary *init = [@{@"version": @1, @"token": token, @"mode": mode, @"ctrl_endpoint": control} mutableCopy];
            if (hosting) init[@"audio_endpoint"] = sound;
            NSMutableData *line = [[NSJSONSerialization dataWithJSONObject:init options:0 error:NULL] mutableCopy];
            [line appendBytes:"\n" length:1];
            if (line.length && line.length <= maxFrame && transfer(input, line.mutableBytes, line.length, true, deadline)) {
                ctrl = acceptChannel(c, pid, 1, token, deadline);
                if (ctrl >= 0 && hosting) audio = acceptChannel(a, pid, 2, token, deadline);
            }
        }
    }
    if (a >= 0) close(a);
    if (c >= 0) close(c);
    unlink(control.fileSystemRepresentation);
    unlink(sound.fileSystemRepresentation);
    rmdir(dir);
    if (ctrl >= 0 && (!hosting || audio >= 0)) ready = readMessage(ctrl, deadline);
    if (!ready) { [self stop]; return NO; }
    return YES;
}
- (BOOL)deliver:(NSDictionary *)message {
    if ([message[@"kind"] isEqual:@"event"]) {
        // In v1 all parameter edits arrive as full state_changed snapshots.
        // get_params re-reads values, editor status and latency. Audio-only
        // instances have no settings to save, but must still drain the wire.
        if (received && [message[@"event"] isEqual:@"state_changed"]) {
            NSMutableDictionary *snapshot = [NSMutableDictionary dictionary];
            if (!copyState(snapshot, message)) return NO;
            latest = snapshot;
        }
        return YES;
    }
    id tag = message[@"id"];
    NSDictionary *result = message[@"result"];
    if (![message[@"kind"] isEqual:@"reply"] || !number(tag) ||
        CFNumberIsFloatType((__bridge CFNumberRef)tag) || ![expected isEqual:tag] ||
        ![result isKindOfClass:NSDictionary.class]) return NO;
    expected = nil;
    answer = result;
    if (![result[@"status"] isEqual:@"err"]) {
        editsAtReply = latest;
        latest = nil;
    }
    dispatch_semaphore_signal(received);
    return YES;
}

// Keep one bounded frame across readiness callbacks. Yield after a frame
// or a short burst of reads so a busy peer cannot starve command setup.
- (BOOL)readControl:(int)fd {
    for (unsigned i = 0; i < 32; i++) {
        uint8_t *dst = payload ? payload.mutableBytes : (uint8_t *)&frameSize;
        size_t size = payload ? frameSize : sizeof frameSize;
        ssize_t n = blood_recv_bytes(fd, dst + frameUsed, size - frameUsed, MSG_DONTWAIT);
        if (n < 0 && errno == EINTR) continue;
        if (n < 0 && errno == EAGAIN) return YES;
        if (n <= 0) return NO;
        frameUsed += (size_t)n;
        if (frameUsed < size) continue;
        frameUsed = 0;
        if (payload) {
            NSDictionary *message = parseMessage(payload);
            payload = nil;
            return [self deliver:message];
        }
        if (!frameSize || frameSize > maxFrame) return NO;
        payload = [NSMutableData dataWithLength:frameSize];
    }
    return YES;
}

- (BOOL)startReader:(BOOL)commands {
    // Cancellation is asynchronous. Own a separate descriptor until the
    // last callback returns, even if stop closes ctrl and its number is reused.
    int fd = fcntl(ctrl, F_DUPFD_CLOEXEC, 0);
    if (fd < 0) return NO;
    controlQueue = dispatch_queue_create("dev.isocast.vst-control", DISPATCH_QUEUE_SERIAL);
    reader = dispatch_source_create(DISPATCH_SOURCE_TYPE_READ, fd, 0, controlQueue);
    if (!reader) { close(fd); return NO; }
    if (commands) received = dispatch_semaphore_create(0);
    __weak IsoVstHost *owner = self;
    dispatch_source_set_cancel_handler(reader, ^{ close(fd); });
    dispatch_source_set_event_handler(reader, ^{
        @autoreleasepool {
            IsoVstHost *host = owner;
            if (host && ![host readControl:fd]) {
                dispatch_source_cancel(host->reader);
                shutdown(fd, SHUT_RDWR);
                if (host->expected) dispatch_semaphore_signal(host->received);
            }
        }
    });
    dispatch_activate(reader);
    return YES;
}

- (NSDictionary *)command:(NSDictionary *)cmd {
    uint64_t deadline = nanos() + 10 * NSEC_PER_SEC;
    NSMutableDictionary *request = [cmd mutableCopy];
    NSNumber *tag = @(++sequence);
    request[@"id"] = tag;
    // Only the control thread issues commands, one at a time. Arm the
    // receiver before writing and keep the original end-to-end timeout.
    __block BOOL armed = NO;
    dispatch_sync(controlQueue, ^{
        if (!dispatch_source_testcancel(self->reader) && !self->expected) {
            self->expected = tag;
            armed = YES;
        }
    });
    if (!armed || !writeMessage(ctrl, request, deadline)) return nil;
    uint64_t now = nanos();
    if (now >= deadline || dispatch_semaphore_wait(received, dispatch_time(DISPATCH_TIME_NOW, deadline - now))) return nil;
    NSDictionary *result = answer;
    pending = editsAtReply;
    answer = editsAtReply = nil;
    return result;
}
@end

// The wire peer runs native third-party code. Validate its replies before
// forwarding them or persisting opaque state. Never load a plugin in-process.
static bool number(id v) {
    return [v isKindOfClass:NSNumber.class] && CFGetTypeID((__bridge CFTypeRef)v) != CFBooleanGetTypeID() &&
           isfinite([v doubleValue]);
}
static bool boolean(id v) { return v == (__bridge id)kCFBooleanTrue || v == (__bridge id)kCFBooleanFalse; }
static bool validU32(id v) { return number(v) && [v doubleValue] == [v unsignedIntValue]; }
static bool validID(NSString *s) {
    if (s.length != 32) return false;
    for (NSUInteger i = 0; i < 32; ++i) {
        unichar c = [s characterAtIndex:i];
        if (!(c >= '0' && c <= '9') && !(c >= 'A' && c <= 'F')) return false;
    }
    return true;
}

static bool validClass(NSDictionary *row) {
    if (![row isKindOfClass:NSDictionary.class] || !validID(text(row[@"class_id"])) ||
        ![row[@"name"] isKindOfClass:NSString.class] || !boolean(row[@"has_sidechain"])) return false;
    for (NSString *k in @[@"main_inputs", @"main_outputs", @"sidechain_inputs"]) if (!validU32(row[k])) return false;
    for (NSString *k in @[@"vendor", @"version"]) if (row[k] && ![row[k] isKindOfClass:NSString.class]) return false;
    if (row[@"subcategories"] && ![row[@"subcategories"] isKindOfClass:NSArray.class]) return false;
    for (id v in row[@"subcategories"]) if (![v isKindOfClass:NSString.class]) return false;
    return true;
}

static bool validParam(NSDictionary *p) {
    if (![p isKindOfClass:NSDictionary.class] || !validU32(p[@"id"]) || !number(p[@"step_count"]) ||
        [p[@"step_count"] intValue] != [p[@"step_count"] doubleValue]) return false;
    for (NSString *key in @[@"title", @"display"]) if (![p[key] isKindOfClass:NSString.class]) return false;
    for (NSString *key in @[@"short_title", @"units"]) if (p[key] && ![p[key] isKindOfClass:NSString.class]) return false;
    for (NSString *key in @[@"value", @"default_value"]) {
        if (!number(p[key]) || [p[key] doubleValue] < 0 || [p[key] doubleValue] > 1) return false;
    }
    for (NSString *key in @[@"automatable", @"read_only", @"is_bypass", @"is_list", @"hidden"])
        if (!boolean(p[key])) return false;
    return true;
}

static BOOL copyState(NSMutableDictionary *dst, NSDictionary *src) {
    if (![src isKindOfClass:NSDictionary.class]) return NO;
    for (NSString *key in @[@"state", @"controller_state"]) {
        id value = src[key];
        if (!value || value == NSNull.null) { [dst removeObjectForKey:key]; continue; }
        if (![value isKindOfClass:NSString.class] || [value length] > 1398104) return NO;
        NSData *data = [[NSData alloc] initWithBase64EncodedString:value options:0];
        if (!data || data.length > 1048576) return NO;
        dst[key] = value;
    }
    return YES;
}

// Audio uses dedicated host instances. The editor has a different lifetime
// and may be inside a slow control request while the mixer is running.
static IsoVstHost *audioHost(NSData *data, bool isolated) {
    id filter = [NSJSONSerialization JSONObjectWithData:data options:0 error:NULL];
    if (![filter isKindOfClass:NSDictionary.class]) return nil;
    NSString *exe = helperPath(), *path = allowedBundle(text(filter[@"plugin"]), vstFolders());
    if (!exe || !path) return nil;
    NSMutableDictionary *mode = [@{@"kind": @"host", @"bundle_path": path, @"sample_rate": @48000,
        @"max_block_size": @480, @"sidechain_enabled": (!isolated && text(filter[@"sidechain_source"]).length) ? @YES : @NO,
        @"title": @"Isocast"} mutableCopy];
    if (filter[@"class_id"] && filter[@"class_id"] != NSNull.null) {
        NSString *uid = text(filter[@"class_id"]).uppercaseString;
        if (!validID(uid)) return nil;
        mode[@"class_id"] = uid;
    }
    if (!copyState(mode, filter)) return nil;
    IsoVstHost *host = [IsoVstHost new];
    if (![host launch:exe mode:mode until:nanos() + 2 * NSEC_PER_SEC]) return nil;
    NSDictionary *hello = host->ready;
    if (![hello[@"kind"] isEqual:@"ready"] || !validClass(hello[@"class"]) ||
        !validU32(hello[@"latency_samples"]) || [hello[@"latency_samples"] unsignedIntValue] > 48000 ||
        (mode[@"class_id"] && ![mode[@"class_id"] isEqual:hello[@"class"][@"class_id"]])) return nil;
    return [host startReader:NO] ? host : nil;
}

// The media task owns staging and playout. The audio queue owns launch,
// audio transfers and teardown. A slot is handed off once per 480 frames. Late
// replies can never move to another slot, bus or privacy generation.
enum { vstFrames = 480, vstDelay = 4, vstDepth = 16, vstBuses = 6 };
typedef struct {
    uint8_t magic[4];
    uint32_t number[2], flags;
    float main[vstFrames * 2], side[vstFrames * 2];
} VstRequest;
typedef struct {
    uint8_t magic[4];
    uint32_t number[2], latency, flags;
    float main[vstFrames * 2];
} VstReply;
_Static_assert(sizeof(VstRequest) == 7696 && sizeof(VstReply) == 3860, "VST3 v1 frame layout");
typedef struct {
    _Atomic bool busy;
    VstRequest request;
    VstReply reply;
} VstSlot;

static const uint64_t vstAudioIoNs = UINT64_C(200000000);
static const uint64_t vstWaitOneNs = UINT64_C(2000000);
static const uint64_t vstWaitBurstNs = UINT64_C(8000000);
static const uint64_t vstWaitMaxDebtNs = UINT64_C(20000000);
static const uint64_t vstCapGraceNs = UINT64_C(300000000);

// Shared per-media-thread wait budget: refills at 20% of real time up to an
// 8 ms burst across frame boundaries, capped at 2 ms per single wait.
static _Thread_local uint64_t vstWaitRefillNs;
static _Thread_local uint64_t vstWaitCreditNs;

static uint64_t mediaWaitBudgetNs(uint64_t now) {
    if (!vstWaitRefillNs) {
        vstWaitCreditNs = vstWaitBurstNs;
        vstWaitRefillNs = now;
    } else if (now > vstWaitRefillNs) {
        uint64_t gained = (now - vstWaitRefillNs) / 5;
        if (gained > vstWaitBurstNs - vstWaitCreditNs) vstWaitCreditNs = vstWaitBurstNs;
        else vstWaitCreditNs += gained;
        vstWaitRefillNs = now;
    }
    return vstWaitCreditNs < vstWaitOneNs ? vstWaitCreditNs : vstWaitOneNs;
}

static void mediaWaitSpent(uint64_t endNs, uint64_t spentNs) {
    if (spentNs <= vstWaitCreditNs) {
        vstWaitCreditNs -= spentNs;
        vstWaitRefillNs = endNs;
    } else {
        uint64_t over = spentNs - vstWaitCreditNs;
        if (over > vstWaitMaxDebtNs) over = vstWaitMaxDebtNs;
        vstWaitCreditNs = 0;
        vstWaitRefillNs = endNs + over * 5;
    }
}
// Backoffs total 4.2 s so a remapped replacement keeps retrying past a
// predecessor's worst-case 2 s launch deadline plus teardown grace (120 ms).
static const uint64_t vstRetryWindowNs = UINT64_C(4000000000);
static const uint32_t vstStartBackoffMs[6] = { 50, 150, 400, 800, 1200, 1600 };

@interface IsoVstAudio : NSObject {
@public
    dispatch_queue_t queue;
    dispatch_semaphore_t stopSem;
    IsoVstHost *host;
    pthread_mutex_t outMu;
    pthread_cond_t outCv;
    bool outSyncInit;
    _Atomic bool ready, failed, retired, bypassed, counted;
    _Atomic uint64_t mediaSerial;
    uint64_t workerLastNum;
    uint32_t bus, slotId;
    VstSlot ring[vstDepth];
    VstRequest staging;
    float dry[vstDelay][vstFrames * 2], playing[vstFrames * 2];
    uint64_t epoch, next, serial, lastUsedNs;
    unsigned pos, buffered;
    uint8_t silentMode;
    unsigned bypassRun;
    bool started, reset, waitArmed, everWet, no_worker, cap_wait;
}
@end
@implementation IsoVstAudio
- (void)dealloc {
    if (outSyncInit) {
        pthread_cond_destroy(&outCv);
        pthread_mutex_destroy(&outMu);
    }
}
@end

static IsoVstAudio *mixers[vstBuses][maxHosts];
enum { vstSilentNone = 0, vstSilentSoft = 1, vstSilentHard = 2, vstSoftMaxBypass = 8 };
static uint8_t vstMaxMode(uint8_t a, uint8_t b) { return a > b ? a : b; }
static uint8_t pendingSilent[vstBuses][maxHosts];
static bool pendingReopen[vstBuses][maxHosts];
static bool slotReserved[vstBuses][maxHosts];
static uint64_t capSince[vstBuses][maxHosts];
static uint32_t vstDemand[vstBuses] = { 0xffffu, 0xffffu, 0xffffu, 0xffffu, 0xffffu, 0xffffu };
static dispatch_group_t vstGroup;
static _Atomic unsigned vstWorkers;
static _Atomic unsigned vstRetiring;
static _Atomic unsigned slotRetiring[vstBuses][maxHosts];

static void releaseWorkerCount(IsoVstAudio *stream) {
    if (atomic_exchange(&stream->counted, false)) atomic_fetch_sub(&vstWorkers, 1);
}

static void retireAudio(IsoVstAudio *stream) {
    if (!stream) return;
    uint32_t b = stream->bus, i = stream->slotId;
    atomic_store(&stream->retired, true);
    if (stream->no_worker) return;
    if (stream->stopSem) dispatch_semaphore_signal(stream->stopSem);
    atomic_fetch_add(&vstRetiring, 1);
    atomic_fetch_add(&slotRetiring[b][i], 1);
    dispatch_group_async(vstGroup, stream->queue, ^{
        [stream->host stop];
        stream->host = nil;
        releaseWorkerCount(stream);
        atomic_fetch_sub(&slotRetiring[b][i], 1);
        atomic_fetch_sub(&vstRetiring, 1);
    });
}

static bool vstIsAdmitted(IsoVstAudio *s) {
    return s && !s->no_worker && atomic_load(&s->counted) && !atomic_load(&s->failed);
}

static unsigned vstReservedCount(void) {
    unsigned n = 0;
    for (uint32_t b = 0; b < vstBuses; b++) {
        if (b == 5) continue;
        for (uint32_t i = 0; i < maxHosts; i++) {
            if (slotReserved[b][i]) n++;
        }
    }
    return n;
}

static bool vstAtCap(uint32_t bus, uint32_t id) {
    unsigned w = atomic_load(&vstWorkers);
    if (w >= maxHosts) return true;
    if (bus != 5 && slotReserved[bus][id]) return false;
    return w + vstReservedCount() >= maxHosts;
}

static void retireVstSlot(uint32_t id, uint32_t bus, bool hard, bool knownWet) {
    IsoVstAudio *s = mixers[bus][id];
    uint8_t cur = vstMaxMode(pendingSilent[bus][id], s ? s->silentMode : vstSilentNone);
    uint8_t next = vstSilentNone;
    if (hard || cur == vstSilentHard) {
        next = vstSilentHard;
    } else if (knownWet || cur == vstSilentSoft || (s && s->everWet)) {
        next = vstSilentSoft;
    }
    bool demanded = (vstDemand[bus] & (1u << id)) != 0;
    bool keepRes = demanded && (slotReserved[bus][id] || vstIsAdmitted(s));
    retireAudio(s);
    mixers[bus][id] = nil;
    pendingSilent[bus][id] = next;
    pendingReopen[bus][id] = (next != vstSilentNone);
    slotReserved[bus][id] = keepRes;
    capSince[bus][id] = 0;
}

static bool evictIdleAudio(uint32_t skipBus, uint32_t skipId) {
    uint32_t bestB = 0, bestI = 0;
    uint64_t bestNs = UINT64_MAX;
    bool found = false;
    for (uint32_t b = 0; b < vstBuses; b++) {
        if (b == 5) continue;
        for (uint32_t i = 0; i < maxHosts; i++) {
            if (b == skipBus && i == skipId) continue;
            if ((vstDemand[b] & (1u << i)) != 0) continue;
            IsoVstAudio *cand = mixers[b][i];
            if (!cand || !atomic_load(&cand->counted) || atomic_load(&cand->retired)) continue;
            if (!found || cand->lastUsedNs < bestNs) {
                bestNs = cand->lastUsedNs;
                bestB = b;
                bestI = i;
                found = true;
            }
        }
    }
    if (!found) return false;
    IsoVstAudio *victim = mixers[bestB][bestI];
    uint8_t cur = vstMaxMode(pendingSilent[bestB][bestI], victim->silentMode);
    if (cur == vstSilentHard) pendingSilent[bestB][bestI] = vstSilentHard;
    else if (cur == vstSilentSoft || victim->everWet) pendingSilent[bestB][bestI] = vstSilentSoft;
    pendingReopen[bestB][bestI] = true;
    retireAudio(victim);
    mixers[bestB][bestI] = nil;
    return true;
}

void iso_vst_retire(uint32_t id, uint32_t bus) {
    if (id >= maxHosts || bus >= vstBuses || bus == 5) return;
    retireVstSlot(id, bus, true, false);
}

void iso_vst_restart(uint32_t id, uint32_t bus, bool knownWet) {
    if (id >= maxHosts || bus >= vstBuses || bus == 5) return;
    retireVstSlot(id, bus, false, knownWet);
}

bool iso_vst_latched(uint32_t id, uint32_t bus) {
    if (id >= maxHosts || bus >= vstBuses || bus == 5) return false;
    if (pendingSilent[bus][id] == vstSilentHard) return true;
    IsoVstAudio *s = mixers[bus][id];
    return s != nil && s->silentMode == vstSilentHard;
}

bool iso_vst_was_wet(uint32_t id, uint32_t bus) {
    if (id >= maxHosts || bus >= vstBuses || bus == 5) return false;
    if (pendingSilent[bus][id] == vstSilentSoft) return true;
    IsoVstAudio *s = mixers[bus][id];
    return s != nil && (s->everWet || s->silentMode == vstSilentSoft);
}

void iso_vst_demand(uint32_t bus, uint32_t mask) {
    if (bus >= vstBuses || bus == 5) return;
    uint32_t m = mask & 0xffffu;
    vstDemand[bus] = m;
    for (unsigned i = 0; i < maxHosts; i++) {
        if ((m & (1u << i)) == 0) slotReserved[bus][i] = false;
    }
}

void iso_vst_close(uint32_t bus) {
    for (unsigned j = 0; j < vstBuses; j++) {
        if (bus < vstBuses && bus != j) continue;
        vstDemand[j] = 0xffffu;
        for (unsigned i = 0; i < maxHosts; i++) {
            retireAudio(mixers[j][i]);
            mixers[j][i] = nil;
            pendingSilent[j][i] = vstSilentNone;
            pendingReopen[j][i] = false;
            slotReserved[j][i] = false;
            capSince[j][i] = 0;
        }
    }
}

static float safePcm(float x) {
    return !isfinite(x) ? 0 : fmaxf(-63.095734f, fminf(63.095734f, x));
}

static void fillUnready(float *block, size_t n, bool silent) {
    if (silent) memset(block, 0, n * sizeof(float));
    else for (size_t i = 0; i < n; i++) block[i] = safePcm(block[i]);
}

static void submitVst(IsoVstAudio *s, bool side) {
    VstSlot *slot = &s->ring[s->serial % vstDepth];
    uint64_t number = ++s->serial;
    atomic_store(&s->mediaSerial, number);
    if (s->no_worker || atomic_load(&slot->busy) || atomic_load(&s->failed) || !atomic_load(&s->ready)) { s->reset = true; return; }
    memcpy(s->staging.magic, "V3AQ", 4);
    memcpy(s->staging.number, &number, 8);
    s->staging.flags = (side ? 1u : 0u) | (s->reset ? 2u : 0u);
    s->reset = false;
    slot->request = s->staging;
    atomic_store(&slot->busy, true);
    dispatch_async(s->queue, ^{
        uint64_t curSerial = atomic_load(&s->mediaSerial);
        bool expired = curSerial >= vstDelay && number <= curSerial - vstDelay;
        if (!expired && !atomic_load(&s->retired) && !atomic_load(&s->failed) && s->host) {
            if (s->workerLastNum != 0 && number != s->workerLastNum + 1) slot->request.flags |= 2u;
            s->workerLastNum = number;
            uint64_t deadline = nanos() + vstAudioIoNs;
            VstReply *reply = &slot->reply;
            size_t n = side ? sizeof(VstRequest) : offsetof(VstRequest, side);
            int fd = s->host->audio;
            if (!transfer(fd, &slot->request, n, true, deadline) ||
                !transfer(fd, reply, sizeof(*reply), false, deadline) ||
                memcmp(reply->magic, "V3AR", 4) || memcmp(reply->number, &number, 8) ||
                reply->latency > 48000 || (reply->flags & ~1u)) {
                memset(reply, 0, sizeof(*reply));
                pthread_mutex_lock(&s->outMu);
                atomic_store(&s->failed, true);
                pthread_cond_broadcast(&s->outCv);
                pthread_mutex_unlock(&s->outMu);
                [s->host stop];
                s->host = nil;
                releaseWorkerCount(s);
            } else if (reply->flags & 1u) {
                atomic_store(&s->bypassed, true);
            }
        }
        pthread_mutex_lock(&s->outMu);
        atomic_store(&slot->busy, false);
        pthread_cond_broadcast(&s->outCv);
        pthread_mutex_unlock(&s->outMu);
    });
}

static void launchVstWorker(IsoVstAudio *s, uint32_t bus, const uint8_t *json, size_t len, bool retryStart) {
    if (!vstGroup) vstGroup = dispatch_group_create();
    s->no_worker = false;
    s->cap_wait = false;
    atomic_store(&s->failed, false);
    atomic_store(&s->bypassed, false);
    atomic_store(&s->ready, false);
    s->reset = true;
    s->waitArmed = true;
    s->workerLastNum = 0;
    if (!s->outSyncInit) {
        pthread_mutex_init(&s->outMu, NULL);
        pthread_cond_init(&s->outCv, NULL);
        s->outSyncInit = true;
    }
    if (!s->stopSem) s->stopSem = dispatch_semaphore_create(0);
    dispatch_queue_attr_t attr = dispatch_queue_attr_make_with_qos_class(DISPATCH_QUEUE_SERIAL, QOS_CLASS_USER_INITIATED, 0);
    s->queue = dispatch_queue_create("dev.isocast.vst-audio", attr);
    NSData *data = [[NSData alloc] initWithBytes:json length:len];
    atomic_store(&s->counted, true);
    atomic_fetch_add(&vstWorkers, 1);
    dispatch_async(s->queue, ^{
        unsigned maxAttempts = retryStart ? 7u : 1u;
        uint64_t retryUntil = nanos() + vstRetryWindowNs;
        IsoVstHost *opened = nil;
        for (unsigned attempt = 0; attempt < maxAttempts; attempt++) {
            if (atomic_load(&s->retired)) break;
            if (attempt > 0) {
                dispatch_time_t until = dispatch_time(DISPATCH_TIME_NOW, (int64_t)vstStartBackoffMs[attempt - 1] * (int64_t)NSEC_PER_MSEC);
                (void)dispatch_semaphore_wait(s->stopSem, until);
                if (atomic_load(&s->retired)) break;
            }
            bool lastTry = attempt > 0 && nanos() >= retryUntil;
            @autoreleasepool {
                opened = audioHost(data, bus == 5);
            }
            if (opened || lastTry) break;
        }
        if (atomic_load(&s->retired)) {
            [opened stop];
            return;
        }
        if (opened) {
            s->host = opened;
            atomic_store(&s->ready, true);
        } else {
            atomic_store(&s->failed, true);
            releaseWorkerCount(s);
        }
    });
}

bool iso_vst_pcm(uint32_t id, uint32_t bus, uint64_t epoch, uint64_t at, const uint8_t *json, size_t len,
                 float *block, size_t n, const float *side, size_t count) {
    if (id >= maxHosts || bus >= vstBuses || n != 256 || (count && count != 256) || len > maxFrame) return false;
    uint64_t now = nanos();
    IsoVstAudio *s = mixers[bus][id];
    if (s && s->started && bus != 5 && epoch != s->epoch) {
        // Privacy boundary: retire the old helper process off the media thread
        // and rebuild from saved configuration once it exits; stay silent until wet.
        retireVstSlot(id, bus, true, false);
        s = nil;
    }
    bool capGrace = false;
    if (!s || s->cap_wait) {
        uint8_t pm = (bus != 5) ? vstMaxMode(pendingSilent[bus][id], s ? s->silentMode : vstSilentNone)
                                : vstSilentNone;
        if (atomic_load(&slotRetiring[bus][id]) > 0) {
            fillUnready(block, n, pm != vstSilentNone);
            return true;
        }
        if (vstAtCap(bus, id)) {
            bool draining = atomic_load(&vstRetiring) > 0;
            if (!draining && evictIdleAudio(bus, id)) draining = true;
            if (capSince[bus][id] == 0) capSince[bus][id] = now;
            capGrace = draining || (now - capSince[bus][id] < vstCapGraceNs);
            if (pm == vstSilentHard || (pm == vstSilentSoft && capGrace)) {
                fillUnready(block, n, true);
                return capGrace;
            }
            if (pm == vstSilentSoft) {
                pendingSilent[bus][id] = vstSilentNone;
                slotReserved[bus][id] = false;
                if (s) s->silentMode = vstSilentNone;
            }
            if (!s) {
                // Keep the dry delay ring running even when all 16 worker slots are busy
                // so bypassed audio matches the mixer's VST3 latency compensation.
                s = [IsoVstAudio new];
                s->bus = bus;
                s->slotId = id;
                s->started = true;
                s->epoch = epoch;
                s->next = at;
                s->no_worker = true;
                s->cap_wait = true;
                atomic_store(&s->failed, true);
                s->reset = true;
                s->lastUsedNs = now;
                mixers[bus][id] = s;
            }
        } else {
            capSince[bus][id] = 0;
            bool retryStart = (pm != vstSilentNone) || pendingReopen[bus][id];
            pendingSilent[bus][id] = vstSilentNone;
            pendingReopen[bus][id] = false;
            slotReserved[bus][id] = false;
            if (!s) {
                s = [IsoVstAudio new];
                s->bus = bus;
                s->slotId = id;
                s->silentMode = pm;
                s->started = true;
                s->epoch = epoch;
                s->next = at;
                s->reset = true;
                s->lastUsedNs = now;
                s->stopSem = dispatch_semaphore_create(0);
                mixers[bus][id] = s;
            } else {
                s->silentMode = pm;
                s->bypassRun = 0;
            }
            launchVstWorker(s, bus, json, len, retryStart);
        }
    }
    s->lastUsedNs = now;
    if (!s->started) {
        s->started = true;
        s->epoch = epoch;
        s->pos = s->buffered = 0;
        s->reset = true;
    } else if (at != s->next) {
        s->pos = s->buffered = 0;
        s->reset = true;
    }
    s->next = at + 128;
    if (s->silentMode != vstSilentNone) {
        if (atomic_load(&s->failed)) {
            if (s->silentMode == vstSilentHard) {
                memset(block, 0, n * sizeof(float));
                return false;
            }
            s->silentMode = vstSilentNone;
        } else if (!atomic_load(&s->ready)) {
            memset(block, 0, n * sizeof(float));
            s->pos = s->buffered = 0;
            s->reset = true;
            return true;
        }
    }
    for (unsigned j = 0; j < 128; j++) {
        unsigned k = (unsigned)(s->serial % vstDelay);
        if (!s->pos && s->buffered == vstDelay) {
            uint64_t wanted = s->serial - vstDelay + 1;
            VstSlot *slot = &s->ring[(wanted - 1) % vstDepth];
            bool didWait = false;
            if (atomic_load(&slot->busy) && !memcmp(slot->request.number, &wanted, 8) &&
                s->waitArmed && s->outSyncInit &&
                atomic_load(&s->ready) && !atomic_load(&s->failed) && !atomic_load(&s->retired)) {
                uint64_t t0 = nanos();
                uint64_t avail = mediaWaitBudgetNs(t0);
                if (avail > 0) {
                    didWait = true;
                    uint64_t deadline = t0 + avail;
                    bool timedOut = false;
                    pthread_mutex_lock(&s->outMu);
                    while (atomic_load(&slot->busy) &&
                           !atomic_load(&s->failed) && !atomic_load(&s->retired)) {
                        uint64_t cur = nanos();
                        if (cur >= deadline) { timedOut = true; break; }
                        uint64_t rem = deadline - cur;
                        struct timespec rel = {
                            (time_t)(rem / UINT64_C(1000000000)),
                            (long)(rem % UINT64_C(1000000000)),
                        };
                        if (pthread_cond_timedwait_relative_np(&s->outCv, &s->outMu, &rel) == ETIMEDOUT) {
                            timedOut = true;
                            break;
                        }
                    }
                    pthread_mutex_unlock(&s->outMu);
                    uint64_t t1 = nanos();
                    mediaWaitSpent(t1, t1 > t0 ? t1 - t0 : 0);
                    if (timedOut && atomic_load(&slot->busy)) s->waitArmed = false;
                }
            }
            bool hasReply = !atomic_load(&slot->busy) && !memcmp(slot->reply.number, &wanted, 8);
            bool wet = hasReply && !slot->reply.flags;
            bool byp = hasReply && (slot->reply.flags & 1u) != 0;
            if (wet) {
                s->everWet = true;
                s->silentMode = vstSilentNone;
                s->bypassRun = 0;
                if (!didWait) s->waitArmed = true;
                memcpy(s->playing, slot->reply.main, sizeof(s->playing));
            } else {
                if (byp && s->silentMode == vstSilentSoft && ++s->bypassRun >= vstSoftMaxBypass) {
                    s->silentMode = vstSilentNone;
                }
                if (s->silentMode != vstSilentNone) {
                    memset(s->playing, 0, sizeof(s->playing));
                } else {
                    memcpy(s->playing, s->dry[k], sizeof(s->playing));
                }
            }
        }
        for (unsigned ch = 0; ch < 2; ch++) {
            unsigned i = ch*128 + j, p = s->pos*2 + ch;
            s->dry[k][p] = s->staging.main[p] = safePcm(block[i]);
            if (count) s->staging.side[p] = safePcm(side[i]);
            block[i] = s->buffered == vstDelay ? safePcm(s->playing[p]) : 0;
        }
        if (++s->pos == vstFrames) {
            submitVst(s, count != 0);
            s->pos = 0;
            if (s->buffered < vstDelay) ++s->buffered;
        }
    }
    if (s->cap_wait) return capGrace;
    return !atomic_load(&s->failed) && !atomic_load(&s->bypassed);
}

enum {
    vstMaxScanDepth = 8,
    vstMaxScanBundles = 1024,
    vstMaxScanDirs = 4096,
    vstMaxScanEntries = 32768,
    vstMaxScanStats = 16384,
    vstSortKeyMax = 256,
    vstSortPathMax = 1024,
};

static _Atomic bool vstScanCancel = false;
static pthread_mutex_t vstListMu = PTHREAD_MUTEX_INITIALIZER;
static NSMutableDictionary<NSString *, NSDictionary *> *probeCache;
static NSDictionary *cachedListSnapshot;
static NSArray<NSString *> *cachedListFolders;
static BOOL cachedListAvailable;
static uint64_t cachedListGen;
static uint64_t probeCacheGen;
static NSMutableDictionary<NSArray *, IsoVstHost *> *hosts;

static bool hasVst3ExtCStr(const char *s, size_t n) {
    if (n < 5) return false;
    char c1 = s[n - 4], c2 = s[n - 3], c3 = s[n - 2];
    if (c1 >= 'A' && c1 <= 'Z') c1 = (char)(c1 + 32);
    if (c2 >= 'A' && c2 <= 'Z') c2 = (char)(c2 + 32);
    if (c3 >= 'A' && c3 <= 'Z') c3 = (char)(c3 + 32);
    return s[n - 5] == '.' && c1 == 'v' && c2 == 's' && c3 == 't' && s[n - 1] == '3';
}

static NSArray<NSString *> *canonicalRoots(NSArray<NSString *> *folders) {
    NSMutableOrderedSet<NSString *> *out = [NSMutableOrderedSet orderedSet];
    for (NSString *folder in folders) {
        NSString *root = canonicalDirectory(folder);
        if (root) [out addObject:root];
    }
    return out.array;
}

static NSArray<NSString *> *rootPrefixes(NSArray<NSString *> *roots) {
    NSMutableArray<NSString *> *out = [NSMutableArray arrayWithCapacity:roots.count];
    for (NSString *root in roots) {
        [out addObject:[root isEqual:@"/"] ? @"/" : [root stringByAppendingString:@"/"]];
    }
    return out;
}

static BOOL pathInsidePrefixes(NSString *canon, NSArray<NSString *> *prefixes) {
    for (NSString *prefix in prefixes) {
        if (canon.length > prefix.length && [canon hasPrefix:prefix]) return YES;
    }
    return NO;
}

// Breadth-first bounded discovery using hashed visited/bundle sets and POSIX
// directory scans so background reads stay thread-safe and bounded.
static NSArray<NSString *> *discover(NSArray<NSString *> *roots, NSArray<NSString *> *prefixes,
                                     uint64_t deadline, BOOL *truncatedOut) {
    NSMutableSet<NSString *> *visited = [NSMutableSet set];
    NSMutableSet<NSString *> *bundles = [NSMutableSet set];
    NSMutableArray<NSString *> *queueDirs = [NSMutableArray array];
    NSMutableArray<NSNumber *> *queueDepths = [NSMutableArray array];
    NSUInteger qhead = 0, entriesSeen = 0, statsSeen = 0;
    BOOL truncated = NO;

    for (NSString *root in roots) {
        if (visited.count >= vstMaxScanDirs) { truncated = YES; break; }
        if (![visited containsObject:root]) {
            [visited addObject:root];
            [queueDirs addObject:root];
            [queueDepths addObject:@0];
        }
    }

    while (qhead < queueDirs.count) @autoreleasepool {
        if (bundles.count >= vstMaxScanBundles || entriesSeen >= vstMaxScanEntries || statsSeen >= vstMaxScanStats) {
            truncated = YES;
            break;
        }
        if (nanos() >= deadline || atomic_load_explicit(&vstScanCancel, memory_order_acquire)) {
            truncated = YES;
            break;
        }
        NSString *dirPath = queueDirs[qhead];
        NSUInteger depth = [queueDepths[qhead] unsignedIntegerValue];
        qhead += 1;
        if (depth > vstMaxScanDepth) continue;

        DIR *d = opendir(dirPath.fileSystemRepresentation);
        if (!d) continue;
        NSMutableArray<NSString *> *vst3Names = [NSMutableArray array];
        NSMutableArray<NSString *> *subNames = [NSMutableArray array];
        struct dirent *ent;
        while ((ent = readdir(d)) != NULL) {
            const char *name = ent->d_name;
            if ((name[0] == '.' && name[1] == '\0') ||
                (name[0] == '.' && name[1] == '.' && name[2] == '\0')) continue;
            if (entriesSeen >= vstMaxScanEntries) { truncated = YES; break; }
            entriesSeen += 1;
            if ((entriesSeen & 63) == 0 &&
                (nanos() >= deadline || atomic_load_explicit(&vstScanCancel, memory_order_acquire))) {
                truncated = YES;
                break;
            }
            size_t nlen = strlen(name);
            if (hasVst3ExtCStr(name, nlen)) {
                NSString *ns = [[NSString alloc] initWithBytes:name length:nlen encoding:NSUTF8StringEncoding];
                if (ns) [vst3Names addObject:ns];
            } else if (depth < vstMaxScanDepth && ent->d_type != DT_REG) {
                if (visited.count < vstMaxScanDirs) {
                    NSString *ns = [[NSString alloc] initWithBytes:name length:nlen encoding:NSUTF8StringEncoding];
                    if (ns) [subNames addObject:ns];
                } else {
                    truncated = YES;
                }
            }
        }
        closedir(d);

        if (nanos() >= deadline || atomic_load_explicit(&vstScanCancel, memory_order_acquire)) {
            truncated = YES;
            break;
        }
        [vst3Names sortUsingSelector:@selector(compare:)];
        for (NSString *name in vst3Names) {
            if (bundles.count >= vstMaxScanBundles) { truncated = YES; break; }
            if (statsSeen >= vstMaxScanStats) { truncated = YES; break; }
            statsSeen += 1;
            if ((statsSeen & 63) == 0 &&
                (nanos() >= deadline || atomic_load_explicit(&vstScanCancel, memory_order_acquire))) {
                truncated = YES;
                break;
            }
            NSString *full = [dirPath stringByAppendingPathComponent:name];
            NSString *canon = canonicalDirectory(full);
            if (!canon) continue;
            const char *cstr = canon.UTF8String;
            if (!cstr || !hasVst3ExtCStr(cstr, strlen(cstr))) continue;
            if (!pathInsidePrefixes(canon, prefixes)) continue;
            [bundles addObject:canon];
        }
        if (nanos() >= deadline || atomic_load_explicit(&vstScanCancel, memory_order_acquire)) {
            truncated = YES;
            break;
        }
        if (bundles.count >= vstMaxScanBundles || entriesSeen >= vstMaxScanEntries || statsSeen >= vstMaxScanStats) {
            if (subNames.count > 0 || qhead < queueDirs.count) truncated = YES;
            break;
        }
        if (depth >= vstMaxScanDepth || visited.count >= vstMaxScanDirs) {
            if (depth < vstMaxScanDepth && subNames.count > 0) truncated = YES;
            continue;
        }

        [subNames sortUsingSelector:@selector(compare:)];
        for (NSString *name in subNames) {
            if (visited.count >= vstMaxScanDirs || statsSeen >= vstMaxScanStats) { truncated = YES; break; }
            statsSeen += 1;
            if ((statsSeen & 63) == 0 &&
                (nanos() >= deadline || atomic_load_explicit(&vstScanCancel, memory_order_acquire))) {
                truncated = YES;
                break;
            }
            NSString *full = [dirPath stringByAppendingPathComponent:name];
            NSString *canon = canonicalDirectory(full);
            if (!canon || [visited containsObject:canon] || !pathInsidePrefixes(canon, prefixes)) continue;
            [visited addObject:canon];
            [queueDirs addObject:canon];
            [queueDepths addObject:@(depth + 1)];
        }
    }
    if (truncatedOut) *truncatedOut = truncated;
    return [bundles.allObjects sortedArrayUsingSelector:@selector(compare:)];
}

typedef struct {
    NSUInteger index;
    size_t off[4];
    size_t len[4];
} VstSortItem;

static void appendLowerKey(NSMutableData *arena, NSString *value, size_t cap, size_t *outOff, size_t *outLen) {
    *outOff = arena.length;
    const char *utf8 = value.UTF8String;
    if (!utf8 || !utf8[0]) { *outLen = 0; return; }
    size_t n = strlen(utf8);
    if (n > cap) {
        n = cap;
        while (n > 0 && (((unsigned char)utf8[n]) & 0xC0) == 0x80) --n;
    }
    uint8_t stack[vstSortPathMax];
    for (size_t i = 0; i < n; ++i) {
        uint8_t b = (uint8_t)utf8[i];
        stack[i] = (b >= 'A' && b <= 'Z') ? (uint8_t)(b + 32) : b;
    }
    [arena appendBytes:stack length:n];
    *outLen = n;
}

static int compareKeySlice(const uint8_t *base, size_t aOff, size_t aLen, size_t bOff, size_t bLen) {
    size_t common = aLen < bLen ? aLen : bLen;
    int cmp = common ? memcmp(base + aOff, base + bOff, common) : 0;
    if (cmp != 0) return cmp;
    return (aLen > bLen) - (aLen < bLen);
}

static NSArray<NSDictionary *> *sortPlugins(NSArray<NSDictionary *> *plugins) {
    NSUInteger count = plugins.count;
    if (count < 2) return plugins;
    VstSortItem *items = calloc(count, sizeof(VstSortItem));
    if (!items) return plugins;
    NSMutableData *arena = [NSMutableData dataWithCapacity:count * 96];
    static NSString *const keys[4] = {@"name", @"vendor", @"class_id", @"path"};
    static const size_t caps[4] = {vstSortKeyMax, vstSortKeyMax, 64, vstSortPathMax};
    for (NSUInteger i = 0; i < count; ++i) {
        NSDictionary *row = plugins[i];
        items[i].index = i;
        for (int k = 0; k < 4; ++k) {
            appendLowerKey(arena, text(row[keys[k]]), caps[k], &items[i].off[k], &items[i].len[k]);
        }
    }
    const uint8_t *base = arena.bytes;
    mergesort_b(items, count, sizeof(VstSortItem), ^int(const void *pa, const void *pb) {
        const VstSortItem *a = (const VstSortItem *)pa;
        const VstSortItem *b = (const VstSortItem *)pb;
        for (int k = 0; k < 4; ++k) {
            int cmp = compareKeySlice(base, a->off[k], a->len[k], b->off[k], b->len[k]);
            if (cmp != 0) return cmp;
        }
        return 0;
    });
    NSMutableArray<NSDictionary *> *sorted = [NSMutableArray arrayWithCapacity:count];
    for (NSUInteger i = 0; i < count; ++i) [sorted addObject:plugins[items[i].index]];
    free(items);
    return sorted;
}

static NSDictionary *probeBundle(NSString *exe, NSString *path, uint64_t deadline) {
    if (atomic_load_explicit(&vstScanCancel, memory_order_acquire))
        return @{@"error": @"shutdown: engine is stopping"};
    IsoVstHost *host = [IsoVstHost new];
    BOOL ok = [host launch:exe mode:@{@"kind": @"probe", @"bundle_path": path} until:deadline];
    NSDictionary *reply = host->ready;
    [host stop];
    if (!ok) return @{@"error": @"isocast-vst3 probe failed or timed out"};
    if ([reply[@"status"] isEqual:@"err"]) return @{@"error": text(reply[@"message"])};
    NSArray *classes = reply[@"classes"];
    if (![reply[@"status"] isEqual:@"ok"] || ![classes isKindOfClass:NSArray.class] || classes.count > 4096)
        return @{@"error": @"Invalid VST3 probe reply"};
    for (id row in classes) if (!validClass(row)) return @{@"error": @"Invalid VST3 class metadata"};
    return @{@"classes": sortPlugins(classes)};
}

static NSUInteger entryProbeBytes(NSDictionary *entry) {
    NSNumber *cached = entry[@"bytes"];
    if ([cached isKindOfClass:NSNumber.class]) return cached.unsignedIntegerValue;
    NSDictionary *probe = entry[@"probe"];
    return probe ? [NSJSONSerialization dataWithJSONObject:probe options:0 error:NULL].length : 0;
}

static BOOL stampMatches(NSArray *stamp, id cached) {
    return stamp.count > 0 && [stamp isEqual:cached];
}

// Stamp the bundle root, Info.plist locator, and the resolved in-bundle
// executable using the same CFBundle resolution as isocast-vst3. Returns @[]
// when the bundle directory exists but its executable cannot be resolved, so
// callers treat it as changed.
static NSArray<NSNumber *> *bundleStamp(NSString *path) {
    char root[PATH_MAX], exePath[PATH_MAX], binary[PATH_MAX];
    struct stat st;
    if (!realpath(path.fileSystemRepresentation, root) || stat(root, &st) || !S_ISDIR(st.st_mode)) return nil;
    const char *slash = strrchr(root, '/');
    const char *stem = slash ? slash + 1 : root;
    const char *ext = strrchr(stem, '.');
    if (!ext || ext == stem) return @[];

    CFURLRef url = CFURLCreateFromFileSystemRepresentation(NULL, (const UInt8 *)root, (CFIndex)strlen(root), true);
    CFBundleRef bundle = url ? CFBundleCreate(NULL, url) : NULL;
    if (url) CFRelease(url);
    if (!bundle) return @[];
    CFURLRef exe = CFBundleCopyExecutableURL(bundle);
    CFRelease(bundle);
    if (exe) {
        bool ok = CFURLGetFileSystemRepresentation(exe, true, (UInt8 *)exePath, sizeof exePath);
        CFRelease(exe);
        if (!ok) return @[];
    } else if (snprintf(exePath, sizeof exePath, "%s/Contents/MacOS/%.*s", root, (int)(ext - stem), stem) >= (int)sizeof exePath) {
        return @[];
    }

    size_t rlen = strlen(root);
    struct stat bst;
    if (!realpath(exePath, binary) || strncmp(binary, root, rlen) != 0 || binary[rlen] != '/' ||
        stat(binary, &bst) || !S_ISREG(bst.st_mode)) {
        return @[];
    }

    uint64_t plIno = 0, plSec = 0, plNsec = 0;
    uint64_t pIno = 0, pSec = 0, pNsec = 0, pSize = 0;
    char plistPath[PATH_MAX];
    if (snprintf(plistPath, sizeof plistPath, "%s/Contents/Info.plist", root) < (int)sizeof plistPath) {
        struct stat plst, pst;
        if (!lstat(plistPath, &plst)) {
            plIno = (uint64_t)plst.st_ino;
            plSec = (uint64_t)plst.st_mtimespec.tv_sec;
            plNsec = (uint64_t)plst.st_mtimespec.tv_nsec;
        }
        if (!stat(plistPath, &pst)) {
            pIno = (uint64_t)pst.st_ino;
            pSec = (uint64_t)pst.st_mtimespec.tv_sec;
            pNsec = (uint64_t)pst.st_mtimespec.tv_nsec;
            pSize = (uint64_t)pst.st_size;
        }
    }
    return @[@(st.st_ino), @(st.st_mtimespec.tv_sec), @(st.st_mtimespec.tv_nsec),
             @(plIno), @(plSec), @(plNsec),
             @(pIno), @(pSec), @(pNsec), @(pSize),
             @(bst.st_ino), @(bst.st_mtimespec.tv_sec), @(bst.st_mtimespec.tv_nsec), @(bst.st_size)];
}

static void emitProbeEntry(NSDictionary *probe, NSString *path, NSMutableArray *plugins, NSMutableArray *failed) {
    if (probe[@"error"]) [failed addObject:@{@"path": path, @"error": probe[@"error"]}];
    for (NSDictionary *row in probe[@"classes"]) {
        NSMutableDictionary *plugin = [row mutableCopy];
        plugin[@"path"] = path;
        [plugins addObject:plugin];
    }
}

static void sortFailedByPath(NSMutableArray *failed) {
    if (failed.count < 2) return;
    [failed sortUsingComparator:^NSComparisonResult(NSDictionary *a, NSDictionary *b) {
        return [text(a[@"path"]) compare:text(b[@"path"])];
    }];
}

static BOOL stageEntryFits(NSUInteger count, NSUInteger bytes, NSUInteger classes, NSUInteger addBytes, NSUInteger addClasses) {
    return count < vstMaxScanBundles &&
           addBytes <= maxFrame && bytes <= maxFrame - addBytes &&
           addClasses <= 4096 && classes <= 4096 - addClasses;
}

static NSDictionary *makeListResult(NSArray *folders, BOOL avail, NSArray *plugins, NSArray *failed, BOOL incomplete) {
    if (!incomplete) {
        return @{@"folders": folders, @"available": @(avail), @"plugins": plugins, @"failed": failed};
    }
    return @{@"folders": folders, @"available": @(avail), @"plugins": plugins, @"failed": failed, @"incomplete": @YES};
}

static NSDictionary *listPlugins(NSString *exe, NSArray *folders, BOOL local, BOOL rescan) {
    if (atomic_load_explicit(&vstScanCancel, memory_order_acquire))
        return failure(-32001, @"shutdown: engine is stopping");
    uint64_t startNs = nanos();
    uint64_t until = startNs + 30 * NSEC_PER_SEC;
    BOOL avail = exe != nil;

    pthread_mutex_lock(&vstListMu);
    NSDictionary<NSString *, NSDictionary *> *prior = probeCache ? [probeCache copy] : @{};
    uint64_t baseGen = probeCacheGen;
    NSDictionary *prevSnapshot = (cachedListSnapshot && cachedListGen == baseGen &&
                                  cachedListAvailable == avail && [cachedListFolders isEqual:folders])
        ? cachedListSnapshot : nil;
    pthread_mutex_unlock(&vstListMu);

    NSArray<NSString *> *roots = canonicalRoots(folders);
    NSArray<NSString *> *prefixes = rootPrefixes(roots);
    NSMutableArray *plugins = [NSMutableArray array], *failed = [NSMutableArray array];
    NSUInteger bytes = 0, stagedClasses = 0;

    // Non-local callers never probe uncached bundles; validate cached entries
    // directly without walking search folders.
    if (!local) {
        if (!prior.count) {
            return makeListResult(folders, avail, @[], @[], NO);
        }
        NSArray<NSString *> *cachedPaths = [prior.allKeys sortedArrayUsingSelector:@selector(compare:)];
        NSMutableArray<NSString *> *validPaths = [NSMutableArray arrayWithCapacity:cachedPaths.count];
        BOOL allMatched = YES, incomplete = NO;
        NSUInteger checked = 0;
        for (NSString *path in cachedPaths) @autoreleasepool {
            if (atomic_load_explicit(&vstScanCancel, memory_order_acquire))
                return failure(-32001, @"shutdown: engine is stopping");
            if (checked >= vstMaxScanBundles || nanos() >= until) {
                allMatched = NO;
                incomplete = YES;
                break;
            }
            checked += 1;
            NSString *canon = canonicalDirectory(path);
            if (!canon || ![canon isEqual:path] || !pathInsidePrefixes(canon, prefixes)) {
                allMatched = NO;
                continue;
            }
            NSArray *stamp = bundleStamp(canon);
            NSDictionary *entry = prior[path];
            if (!stampMatches(stamp, entry[@"stamp"])) { allMatched = NO; continue; }
            [validPaths addObject:path];
        }
        if (allMatched && !incomplete && prevSnapshot) return prevSnapshot;
        NSUInteger emitted = 0;
        for (NSString *path in validPaths) @autoreleasepool {
            NSDictionary *entry = prior[path];
            NSDictionary *probe = entry[@"probe"];
            NSUInteger addBytes = entryProbeBytes(entry);
            NSUInteger addClasses = [probe[@"classes"] count];
            if (!stageEntryFits(emitted, bytes, stagedClasses, addBytes, addClasses)) {
                pthread_mutex_lock(&vstListMu);
                [probeCache removeAllObjects];
                probeCacheGen += 1;
                cachedListSnapshot = nil;
                pthread_mutex_unlock(&vstListMu);
                return failure(-32000, @"VST3 catalog exceeds 4 MiB or 4096 classes; narrow ISOCAST_VST3_PATH");
            }
            bytes += addBytes;
            stagedClasses += addClasses;
            emitted += 1;
            emitProbeEntry(probe, path, plugins, failed);
        }
        sortFailedByPath(failed);
        return makeListResult(folders, avail, sortPlugins(plugins), failed, incomplete);
    }

    uint64_t discoverDeadline = MIN(until, startNs + 5 * NSEC_PER_SEC);
    BOOL truncated = NO;
    NSArray<NSString *> *paths = discover(roots, prefixes, discoverDeadline, &truncated);
    if (atomic_load_explicit(&vstScanCancel, memory_order_acquire))
        return failure(-32001, @"shutdown: engine is stopping");

    if (!rescan && !truncated && prevSnapshot != nil && paths.count == prior.count) {
        BOOL allUnchanged = YES;
        for (NSString *path in paths) @autoreleasepool {
            if (atomic_load_explicit(&vstScanCancel, memory_order_acquire))
                return failure(-32001, @"shutdown: engine is stopping");
            if (nanos() >= until) { allUnchanged = NO; break; }
            NSDictionary *entry = prior[path];
            if (!entry) { allUnchanged = NO; break; }
            NSArray *stamp = bundleStamp(path);
            if (!stampMatches(stamp, entry[@"stamp"])) { allUnchanged = NO; break; }
        }
        if (allUnchanged) return prevSnapshot;
    }

    // Stage the replacement cache so a cancelled or truncated scan (including
    // an explicit rescan) keeps every prior entry not confirmed changed or
    // invalid, giving known entries priority within the cache bounds.
    NSSet<NSString *> *pathSet = [NSSet setWithArray:paths];
    NSMutableDictionary<NSString *, NSDictionary *> *staged = [NSMutableDictionary dictionary];
    BOOL incomplete = truncated;
    BOOL dirty = NO;

    if (truncated && prior.count > 0) {
        NSArray<NSString *> *priorKeys = [prior.allKeys sortedArrayUsingSelector:@selector(compare:)];
        for (NSString *path in priorKeys) @autoreleasepool {
            if (atomic_load_explicit(&vstScanCancel, memory_order_acquire))
                return failure(-32001, @"shutdown: engine is stopping");
            if ([pathSet containsObject:path] || staged[path]) continue;
            NSDictionary *prev = prior[path];
            NSDictionary *probe = prev[@"probe"];
            NSUInteger pBytes = entryProbeBytes(prev);
            NSUInteger pCls = [probe[@"classes"] count];
            if (nanos() >= until) {
                incomplete = YES;
                if (stageEntryFits(staged.count, bytes, stagedClasses, pBytes, pCls)) {
                    staged[path] = prev;
                    bytes += pBytes;
                    stagedClasses += pCls;
                }
                continue;
            }
            NSString *canon = canonicalDirectory(path);
            if (!canon || ![canon isEqual:path] || !pathInsidePrefixes(canon, prefixes)) {
                dirty = YES;
                continue;
            }
            NSArray *stamp = bundleStamp(canon);
            if (!stampMatches(stamp, prev[@"stamp"])) {
                dirty = YES;
                continue;
            }
            if (!stageEntryFits(staged.count, bytes, stagedClasses, pBytes, pCls)) {
                incomplete = YES;
                dirty = YES;
                continue;
            }
            staged[path] = prev;
            bytes += pBytes;
            stagedClasses += pCls;
            emitProbeEntry(probe, path, plugins, failed);
        }
    }

    NSMutableArray<NSString *> *orderedPaths = [NSMutableArray arrayWithCapacity:paths.count];
    for (NSString *path in paths) if (prior[path]) [orderedPaths addObject:path];
    for (NSString *path in paths) if (!prior[path]) [orderedPaths addObject:path];

    for (NSString *path in orderedPaths) @autoreleasepool {
        if (atomic_load_explicit(&vstScanCancel, memory_order_acquire))
            return failure(-32001, @"shutdown: engine is stopping");
        NSDictionary *prev = prior[path];
        if (nanos() >= until) {
            incomplete = YES;
            [failed addObject:@{@"path": path, @"error": @"VST3 scan deadline reached; call vst3_list again"}];
            if (prev) {
                NSUInteger pBytes = entryProbeBytes(prev);
                NSUInteger pCls = [prev[@"probe"][@"classes"] count];
                if (stageEntryFits(staged.count, bytes, stagedClasses, pBytes, pCls)) {
                    staged[path] = prev;
                    bytes += pBytes;
                    stagedClasses += pCls;
                }
            }
            continue;
        }
        NSArray *stamp = bundleStamp(path);
        if (!stamp) continue;
        NSDictionary *entry = (!rescan && prev && stampMatches(stamp, prev[@"stamp"])) ? prev : nil;
        if (!entry) {
            if (!exe) continue;
            if (nanos() >= until) {
                incomplete = YES;
                [failed addObject:@{@"path": path, @"error": @"VST3 scan deadline reached; call vst3_list again"}];
                if (prev && stampMatches(stamp, prev[@"stamp"])) {
                    NSUInteger pBytes = entryProbeBytes(prev);
                    NSUInteger pCls = [prev[@"probe"][@"classes"] count];
                    if (stageEntryFits(staged.count, bytes, stagedClasses, pBytes, pCls)) {
                        staged[path] = prev;
                        bytes += pBytes;
                        stagedClasses += pCls;
                    }
                }
                continue;
            }
            if (atomic_load_explicit(&vstScanCancel, memory_order_acquire))
                return failure(-32001, @"shutdown: engine is stopping");
            NSDictionary *probe = probeBundle(exe, path, MIN(until, nanos() + 10 * NSEC_PER_SEC));
            if (atomic_load_explicit(&vstScanCancel, memory_order_acquire))
                return failure(-32001, @"shutdown: engine is stopping");
            NSUInteger plen = [NSJSONSerialization dataWithJSONObject:probe options:0 error:NULL].length;
            entry = @{@"stamp": stamp, @"probe": probe, @"bytes": @(plen)};
            dirty = YES;
        }
        NSDictionary *probe = entry[@"probe"];
        NSUInteger addBytes = entryProbeBytes(entry);
        NSUInteger addClasses = [probe[@"classes"] count];
        if (!stageEntryFits(staged.count, bytes, stagedClasses, addBytes, addClasses)) {
            if (incomplete && !prev) {
                [failed addObject:@{@"path": path, @"error": @"VST3 catalog exceeds 4 MiB or 4096 classes; narrow ISOCAST_VST3_PATH"}];
                continue;
            }
            pthread_mutex_lock(&vstListMu);
            [probeCache removeAllObjects];
            probeCacheGen += 1;
            cachedListSnapshot = nil;
            pthread_mutex_unlock(&vstListMu);
            return failure(-32000, @"VST3 catalog exceeds 4 MiB or 4096 classes; narrow ISOCAST_VST3_PATH");
        }
        staged[path] = entry;
        bytes += addBytes;
        stagedClasses += addClasses;
        emitProbeEntry(probe, path, plugins, failed);
    }

    if (truncated) {
        [failed addObject:@{@"path": @"", @"error": @"VST3 discovery budget reached; results may be incomplete"}];
    }

    if (!dirty && staged.count != prior.count) dirty = YES;
    sortFailedByPath(failed);
    NSDictionary *result = makeListResult(folders, avail, sortPlugins(plugins), failed, incomplete);
    pthread_mutex_lock(&vstListMu);
    if (dirty || !probeCache) {
        probeCache = staged;
        probeCacheGen += 1;
    }
    if (!incomplete && staged.count == paths.count) {
        cachedListSnapshot = result;
        cachedListFolders = [folders copy];
        cachedListAvailable = avail;
        cachedListGen = probeCacheGen;
    } else {
        cachedListSnapshot = nil;
    }
    pthread_mutex_unlock(&vstListMu);
    return result;
}

static void discardHost(NSArray *key) {
    [hosts[key] stop];
    [hosts removeObjectForKey:key];
}

// A removed/replaced filter must not keep an editor, subprocess or old state.
static void reconcileHosts(NSArray *sources) {
    for (NSArray *key in hosts.allKeys) {
        IsoVstHost *host = hosts[key];
        BOOL keep = NO;
        for (NSDictionary *source in sources) {
            if (![source isKindOfClass:NSDictionary.class] || ![source[@"id"] isEqual:key[0]] ||
                ![source[@"audio_filters"] isKindOfClass:NSArray.class]) continue;
            for (NSDictionary *filter in source[@"audio_filters"]) {
                if (![filter isKindOfClass:NSDictionary.class] || ![filter[@"kind"] isEqual:@"vst3"]) continue;
                if ([(filter[@"id"] ?: @"vst3") isEqual:key[1]] && [host->config isEqual:filter]) keep = YES;
            }
        }
        if (!keep) discardHost(key);
    }
}

static NSDictionary *vstCall(NSString *method, NSDictionary *args) {
    NSString *exe = helperPath();
    NSArray *folders = vstFolders();
    BOOL local = [args[@"local"] boolValue];
    NSDictionary *p = [args[@"params"] isKindOfClass:NSDictionary.class] ? args[@"params"] : @{};
    if ([method isEqual:@"vst3_list"]) return listPlugins(exe, folders, local, [p[@"rescan"] boolValue]);
    NSDictionary *filter = args[@"config"];
    NSArray *key = @[p[@"source"], p[@"filter"]];
    BOOL close = [method isEqual:@"vst3_close_editor"], open = [method isEqual:@"vst3_open_editor"];
    BOOL change = [method isEqual:@"vst3_set_param"];
    if (!hosts) hosts = [NSMutableDictionary dictionary];
    IsoVstHost *host = hosts[key];
    if (host && ![host->config isEqual:filter]) { discardHost(key); host = nil; }
    if (!host && close) return @{@"result": @{@"source": key[0], @"filter": key[1], @"open": @NO}};
    NSString *name = text(filter[@"plugin_name"]);
    NSString *raw = text(filter[@"plugin"]);
    if (!name.length) name = raw.lastPathComponent.stringByDeletingPathExtension;
    NSString *title = [NSString stringWithFormat:@"%@ — %@", name.length ? name : @"VST3", text(args[@"label"])];
    if (!host) {
        if (!local && !open && [filter[@"enabled"] isEqual:@NO])
            return failure(-32001, @"VST3 filter is disabled; enable it first to access its parameters");
        if (!raw.length) return failure(-32000, [NSString stringWithFormat:@"VST3 filter %@/%@ has no plugin chosen", key[0], key[1]]);
        if (!exe) return failure(-32003, @"Install isocast-vst3 beside isocastd or set ISOCAST_VST3_BIN to a trusted executable.");
        NSString *path = allowedBundle(raw, folders);
        if (!path) return failure(-32000, @"VST3 plugin not found in the allowed folders; give an absolute .vst3 bundle path from `isocast vst3 list`");
        if (hosts.count >= maxHosts) return failure(-32001, @"VST3 helper limit reached");
        NSMutableDictionary *mode = [@{@"kind": @"host", @"bundle_path": path, @"sample_rate": @48000,
            @"max_block_size": @480, @"sidechain_enabled": text(filter[@"sidechain_source"]).length ? @YES : @NO, @"title": title} mutableCopy];
        if (filter[@"class_id"] && filter[@"class_id"] != NSNull.null) {
            NSString *uid = text(filter[@"class_id"]).uppercaseString;
            if (!validID(uid)) return failure(-32602, @"audio_filters.class_id: expected 32 hexadecimal digits");
            mode[@"class_id"] = uid;
        }
        if (!copyState(mode, filter)) return failure(-32602, @"audio_filters: expected base64 state up to 1 MiB");
        host = [IsoVstHost new];
        if (![host launch:exe mode:mode until:nanos() + 10 * NSEC_PER_SEC])
            return failure(-32000, @"isocast-vst3: helper failed to initialize or timed out");
        NSDictionary *hello = host->ready;
        if (![hello[@"kind"] isEqual:@"ready"] || !validClass(hello[@"class"]) ||
            !validU32(hello[@"latency_samples"]) || [hello[@"latency_samples"] unsignedIntValue] > 48000 ||
            (mode[@"class_id"] && ![mode[@"class_id"] isEqual:hello[@"class"][@"class_id"]])) {
            [host stop];
            NSString *error = text(hello[@"message"]);
            return failure(-32000, error.length ? error : @"isocast-vst3: invalid ready message");
        }
        if (![host startReader:YES]) return failure(-32000, @"isocast-vst3: cannot start control reader");
        host->config = filter;
        hosts[key] = host;
    }
    NSDictionary *cmd = change ? @{@"cmd": @"set_param", @"param_id": p[@"param_id"], @"value": p[@"value"]} :
        open ? @{@"cmd": @"open_editor", @"title": title} : close ? @{@"cmd": @"close_editor"} : @{@"cmd": @"get_params"};
    NSDictionary *reply = [host command:cmd];
    NSString *status = text(reply[@"status"]);
    if ([status isEqual:@"err"]) return failure(change ? -32602 : -32000, text(reply[@"message"]));
    NSMutableDictionary *result = [@{@"source": key[0], @"filter": key[1]} mutableCopy];
    NSDictionary *snapshot = host->pending;
    host->pending = nil;
    if (change) {
        if (![status isEqual:@"param_set"] || !validParam(reply[@"param"]) ||
            ![reply[@"param"][@"id"] isEqual:p[@"param_id"]] || ![reply[@"snapshot"] isKindOfClass:NSDictionary.class]) goto invalid;
        result = reply[@"param"];
        snapshot = reply[@"snapshot"];
    } else if (close || open) {
        if (![status isEqual:@"editor"] || !boolean(reply[@"open"])) goto invalid;
        result[@"open"] = reply[@"open"];
        for (NSString *k in @[@"width", @"height"]) {
            if (!reply[k]) continue;
            if (!validU32(reply[k])) goto invalid;
            result[k] = reply[k];
        }
    } else {
        NSDictionary *cls = host->ready[@"class"];
        NSArray *params = reply[@"params"];
        if (![status isEqual:@"params"] || ![params isKindOfClass:NSArray.class] || params.count > 4096 ||
            !boolean(reply[@"editor_open"]) || !validU32(reply[@"latency_samples"]) || [reply[@"latency_samples"] unsignedIntValue] > 48000) goto invalid;
        for (id param in params) if (!validParam(param)) goto invalid;
        [result addEntriesFromDictionary:@{@"plugin_name": cls[@"name"], @"class_id": cls[@"class_id"],
            @"running": @YES, @"editor_open": reply[@"editor_open"], @"has_sidechain": cls[@"has_sidechain"],
            @"latency_samples": reply[@"latency_samples"], @"params": params}];
    }
    if (snapshot) {
        NSMutableDictionary *next = [filter mutableCopy];
        if (!copyState(next, snapshot)) goto invalid;
        host->config = next;
        return @{@"result": result, @"snapshot": snapshot};
    }
    return @{@"result": result};
invalid:
    discardHost(key);
    return failure(-32000, @"isocast-vst3: unexpected, malformed or timed-out control reply");
}

static NSDictionary *appInfoAt(NSString *path) {
    NSBundle *bundle = [NSBundle bundleWithPath:path];
    if (!bundle) return nil;
    NSString *bid = bundle.bundleIdentifier;
    if (![bid isKindOfClass:NSString.class] || !bid.length || bid.length > 255) return nil;
    NSString *name = text([bundle objectForInfoDictionaryKey:@"CFBundleDisplayName"]);
    if (!name.length) name = text([bundle objectForInfoDictionaryKey:@"CFBundleName"]);
    if (!name.length) name = path.lastPathComponent.stringByDeletingPathExtension;
    return @{@"id": bid, @"name": name ?: @""};
}

static NSDictionary *findAppCall(NSDictionary *args) {
    NSString *query = [text(args[@"query"]) stringByTrimmingCharactersInSet:NSCharacterSet.whitespaceAndNewlineCharacterSet];
    if (!query.length || query.length > 255 || [query containsString:@"/"] ||
        [query containsString:@"\\"] || [query hasPrefix:@"~"] || [query containsString:@"\0"])
        return @{};
    NSString *home = NSHomeDirectory();
    NSMutableArray<NSString *> *folders = [NSMutableArray arrayWithObjects:
        @"/Applications", @"/Applications/Utilities",
        @"/System/Applications", @"/System/Applications/Utilities",
        @"/System/Library/CoreServices", nil];
    if (home.length) [folders addObject:[home stringByAppendingPathComponent:@"Applications"]];
    NSString *appFile = [query.lowercaseString hasSuffix:@".app"] ? query : [query stringByAppendingString:@".app"];
    for (NSString *dir in folders) {
        NSDictionary *hit = appInfoAt([dir stringByAppendingPathComponent:appFile]);
        if (hit) return hit;
    }
    NSFileManager *fm = NSFileManager.defaultManager;
    for (NSString *dir in folders) {
        NSArray<NSString *> *entries = [fm contentsOfDirectoryAtPath:dir error:nil];
        for (NSString *entry in entries) {
            if (![entry.pathExtension.lowercaseString isEqual:@"app"]) continue;
            NSDictionary *info = appInfoAt([dir stringByAppendingPathComponent:entry]);
            if (!info) continue;
            if ([info[@"id"] caseInsensitiveCompare:query] == NSOrderedSame ||
                [info[@"name"] caseInsensitiveCompare:query] == NSOrderedSame)
                return info;
        }
    }
    return @{};
}

static id awakeActivity = nil;

static atomic_int emergencyWdState = 0; /* 0 = idle, 1 = armed, 2 = disarmed */

static void *emergencyWdMain(void *arg) {
    uint32_t ms = (uint32_t)(uintptr_t)arg;
    struct timespec start;
    clock_gettime(CLOCK_MONOTONIC, &start);
    uint64_t end_ns = (uint64_t)start.tv_sec * 1000000000ull + (uint64_t)start.tv_nsec + (uint64_t)ms * 1000000ull;
    for (;;) {
        if (atomic_load_explicit(&emergencyWdState, memory_order_acquire) != 1) return NULL;
        struct timespec now;
        clock_gettime(CLOCK_MONOTONIC, &now);
        uint64_t now_ns = (uint64_t)now.tv_sec * 1000000000ull + (uint64_t)now.tv_nsec;
        if (now_ns >= end_ns) break;
        uint64_t rem = end_ns - now_ns;
        if (rem > 100000000ull) rem = 100000000ull;
        struct timespec step = { 0, (long)rem };
        (void)nanosleep(&step, NULL);
    }
    if (atomic_load_explicit(&emergencyWdState, memory_order_acquire) == 1) {
        static const char msg[] = "isocastd: emergency finalization timed out; durable fragments retained\n";
        ssize_t ignored = write(STDERR_FILENO, msg, sizeof msg - 1);
        (void)ignored;
        _exit(70);
    }
    return NULL;
}

uint64_t iso_os_rpc(const uint8_t *name, size_t n, const uint8_t *json, size_t len, uint8_t *dst, size_t capacity) {
    @autoreleasepool {
        NSString *method = [[NSString alloc] initWithBytes:name length:n encoding:NSUTF8StringEncoding];
        if ([method isEqual:@"obs_probe_read"]) {
            return iso_obs_probe_read(json, len, dst, capacity);
        }
        if ([method isEqual:@"emergency_watchdog"]) {
            if (len == 3 && json && memcmp(json, "arm", 3) == 0) {
                int expected = 0;
                if (atomic_compare_exchange_strong_explicit(&emergencyWdState, &expected, 1,
                                                            memory_order_acq_rel, memory_order_acquire)) {
                    pthread_attr_t attr;
                    if (pthread_attr_init(&attr) == 0) {
                        (void)pthread_attr_setdetachstate(&attr, PTHREAD_CREATE_DETACHED);
                        pthread_t th;
                        (void)pthread_create(&th, &attr, emergencyWdMain, (void *)(uintptr_t)10000u);
                        (void)pthread_attr_destroy(&attr);
                    }
                }
            } else {
                atomic_store_explicit(&emergencyWdState, 2, memory_order_release);
            }
            return 0;
        }
        if ([method isEqual:@"vst3_list_cancel"]) {
            atomic_store_explicit(&vstScanCancel, true, memory_order_release);
            return 0;
        }
        if ([method isEqual:@"os_close"]) {
            if (awakeActivity) {
                [NSProcessInfo.processInfo endActivity:awakeActivity];
                awakeActivity = nil;
            }
            iso_obs_probe_stop();
            iso_pointer_stop();
            iso_relay_stop();
            stopCamera();
            if (vstGroup) dispatch_group_wait(vstGroup, dispatch_time(DISPATCH_TIME_NOW, 3 * NSEC_PER_SEC));
            reconcileHosts(@[]);
            pthread_mutex_lock(&vstListMu);
            probeCache = nil;
            cachedListSnapshot = nil;
            cachedListFolders = nil;
            cachedListAvailable = NO;
            cachedListGen = 0;
            probeCacheGen = 0;
            pthread_mutex_unlock(&vstListMu);
            atomic_store_explicit(&vstScanCancel, false, memory_order_release);
            return 0;
        }
        if ([method isEqual:@"sync_vst3"] && !hosts.count) return 0;
        NSData *input = [NSData dataWithBytesNoCopy:(void *)json length:len freeWhenDone:NO];
        id args = [NSJSONSerialization JSONObjectWithData:input options:0 error:NULL];
        if (![args isKindOfClass:NSDictionary.class]) return 0;
        if ([method isEqual:@"encoder_topology"]) {
            // Same tier assumptions as media_engines.json. No calibration or device opens.
            char brand[128] = {0};
            size_t size = sizeof(brand) - 1;
            if (sysctlbyname("machdep.cpu.brand_string", brand, &size, NULL, 0) != 0) return 0;
            NSString *chip = [NSString stringWithUTF8String:brand];
            if (![chip hasPrefix:@"Apple M"]) return 0;
            unsigned engines = [chip hasSuffix:@" Ultra"] ? 4 : [chip hasSuffix:@" Max"] ? 2 : 1;
            uint64_t pixels = 500000000ULL;
            NSDictionary *topo = @{@"chip": chip, @"encode_engines": @(engines), @"engine_pixels_per_second": @(pixels)};
            NSData *body = [NSJSONSerialization dataWithJSONObject:topo options:NSJSONWritingWithoutEscapingSlashes error:NULL];
            if (!body.length || body.length > capacity) return 0;
            memcpy(dst, body.bytes, body.length);
            return body.length;
        }
        if ([method isEqual:@"sync_vst3"]) {
            reconcileHosts(args[@"sources"]);
            return 0;
        }
        NSDictionary *result;
        if ([method isEqual:@"relay_start"]) {
            NSString *folder = text(args[@"folder"]);
            NSString *exe = text(args[@"exe"]);
            const char *fp = folder.UTF8String;
            const char *ep = exe.UTF8String;
            bool ok = fp && ep && iso_relay_start(fp, strlen(fp), ep, strlen(ep));
            result = @{@"ok": @(ok)};
        }
        else if ([method isEqual:@"stderr_orig"]) {
            NSString *msg = text(args[@"message"]);
            const char *mp = msg.UTF8String;
            if (mp && mp[0]) iso_relay_write_orig(mp, strlen(mp));
            result = @{@"ok": @YES};
        }
        else if ([method isEqual:@"native_relay_status"]) {
            return (uint64_t)iso_relay_health_json((char *)dst, capacity);
        }
        else if ([method isEqual:@"machine_info"]) {
            char brand[128] = {0};
            size_t bsize = sizeof(brand) - 1;
            NSString *chip = sysctlbyname("machdep.cpu.brand_string", brand, &bsize, NULL, 0) == 0 && brand[0]
                ? [NSString stringWithUTF8String:brand] : @"unknown";
            uint64_t mem = 0;
            size_t msize = sizeof(mem);
            double mem_gb = sysctlbyname("hw.memsize", &mem, &msize, NULL, 0) == 0
                ? (double)mem / 1073741824.0 : 0.0;
            uint32_t cores = (uint32_t)NSProcessInfo.processInfo.activeProcessorCount;
            char osver[64] = {0};
            size_t osize = sizeof(osver) - 1;
            NSString *os_str = sysctlbyname("kern.osproductversion", osver, &osize, NULL, 0) == 0 && osver[0]
                ? [NSString stringWithFormat:@"macOS %s", osver] : @"macOS";
            NSMutableSet<NSString *> *hwSet = [NSMutableSet set];
            CFArrayRef encList = NULL;
            BOOL probed = NO;
            if (VTCopyVideoEncoderList(NULL, &encList) == noErr && encList) {
                probed = YES;
                CFIndex count = CFArrayGetCount(encList);
                for (CFIndex i = 0; i < count; ++i) {
                    CFDictionaryRef dict = (CFDictionaryRef)CFArrayGetValueAtIndex(encList, i);
                    if (!dict) continue;
                    CFBooleanRef hw = (CFBooleanRef)CFDictionaryGetValue(dict, kVTVideoEncoderList_IsHardwareAccelerated);
                    if (!hw || !CFBooleanGetValue(hw)) continue;
                    CFStringRef disp = (CFStringRef)CFDictionaryGetValue(dict, kVTVideoEncoderList_DisplayName);
                    if (disp && CFGetTypeID(disp) == CFStringGetTypeID()) {
                        [hwSet addObject:(__bridge NSString *)disp];
                    }
                }
                CFRelease(encList);
            }
            NSArray<NSString *> *hw = [hwSet.allObjects sortedArrayUsingSelector:@selector(compare:)];
            result = @{@"chip": chip, @"memory_gb": @(mem_gb), @"cores": @(cores), @"os": os_str,
                       @"hardware_encoders": hw, @"encoders_probed": @(probed)};
        }
        else if ([method isEqual:@"process_usage"]) {
            struct timespec cpu;
            if (clock_gettime(CLOCK_PROCESS_CPUTIME_ID, &cpu)) return 0;
            NSMutableDictionary *usage = [NSMutableDictionary dictionaryWithDictionary:@{
                @"cpu_us": @((uint64_t)cpu.tv_sec * 1000000 + cpu.tv_nsec / 1000),
                @"cores": @(NSProcessInfo.processInfo.activeProcessorCount),
            }];
            struct rusage_info_v4 ri;
            memset(&ri, 0, sizeof ri);
            if (proc_pid_rusage(getpid(), RUSAGE_INFO_V4, (rusage_info_t *)&ri) == 0) {
                usage[@"memory_bytes"] = @(ri.ri_phys_footprint);
            }
            result = usage;
        }
        else if ([method isEqual:@"keep_awake"]) {
            BOOL on = [args[@"on"] isKindOfClass:NSNumber.class] && [args[@"on"] boolValue];
            if (on && !awakeActivity) {
                awakeActivity = [NSProcessInfo.processInfo
                    beginActivityWithOptions:(NSActivityIdleDisplaySleepDisabled | NSActivityIdleSystemSleepDisabled)
                    reason:@"Isocast is active"];
            } else if (!on && awakeActivity) {
                [NSProcessInfo.processInfo endActivity:awakeActivity];
                awakeActivity = nil;
            }
            result = @{@"active": awakeActivity ? @YES : @NO,
                       @"reason": (on && !awakeActivity) ? @"macOS did not grant a display sleep assertion." : @""};
        }
        else if ([method isEqual:@"power_state"]) {
            BOOL low = NO;
            if (@available(macOS 12.0, *)) low = NSProcessInfo.processInfo.lowPowerModeEnabled;
            NSProcessInfoThermalState ts = NSProcessInfo.processInfo.thermalState;
            BOOL throttled = (ts == NSProcessInfoThermalStateSerious || ts == NSProcessInfoThermalStateCritical);
            result = @{@"battery": @NO, @"low_power": low ? @YES : @NO, @"throttled": throttled ? @YES : @NO};
        }
        else if ([method isEqual:@"load_sample"]) {
            static mach_port_t host_port = MACH_PORT_NULL;
            static dispatch_once_t once;
            dispatch_once(&once, ^{ host_port = mach_host_self(); });
            host_cpu_load_info_data_t info;
            mach_msg_type_number_t count = HOST_CPU_LOAD_INFO_COUNT;
            id cpu_ticks = [NSNull null];
            if (host_statistics(host_port, HOST_CPU_LOAD_INFO, (host_info_t)&info, &count) == KERN_SUCCESS &&
                count == HOST_CPU_LOAD_INFO_COUNT) {
                cpu_ticks = @[@(info.cpu_ticks[CPU_STATE_USER]), @(info.cpu_ticks[CPU_STATE_SYSTEM]),
                              @(info.cpu_ticks[CPU_STATE_IDLE]), @(info.cpu_ticks[CPU_STATE_NICE])];
            }
            uint64_t rows[32 * 6];
            uint64_t clock_ns = 0, failures = 0;
            size_t n = blood_vt_health_snapshot(rows, 32, &clock_ns, &failures);
            NSMutableArray *encs = [NSMutableArray arrayWithCapacity:n];
            for (size_t i = 0; i < n; ++i) {
                const uint64_t *r = rows + i * 6;
                [encs addObject:@{@"id": @(r[0]), @"frame_ns": @(r[1]), @"pending": @(r[2]),
                                  @"began": @(r[3]), @"completed": @(r[4]), @"peak_ns": @(r[5])}];
            }
            result = @{@"clock_ns": @(clock_ns),
                       @"thermal_state": @((uint32_t)NSProcessInfo.processInfo.thermalState),
                       @"failures": @(failures),
                       @"cpu_ticks": cpu_ticks,
                       @"encoders": encs};
        }
        else if ([method isEqual:@"sleeping_displays"]) {
            CGDirectDisplayID ids[32];
            uint32_t count = 0;
            NSMutableArray *awake = [NSMutableArray array];
            NSMutableArray *asleep = [NSMutableArray array];
            if (CGGetOnlineDisplayList(32, ids, &count) == kCGErrorSuccess) {
                CGDirectDisplayID sleep_ids[32], wake_ids[32];
                uint32_t sn = 0, wn = 0;
                for (uint32_t i = 0; i < count && i < 32; ++i) {
                    if (CGDisplayIsAsleep(ids[i])) sleep_ids[sn++] = ids[i];
                    else wake_ids[wn++] = ids[i];
                }
                for (uint32_t i = 0; i < wn; ++i) {
                    CGDirectDisplayID did = wake_ids[i];
                    CFUUIDRef u = CGDisplayCreateUUIDFromDisplayID(did);
                    NSString *uid = nil;
                    if (u) { CFStringRef s = CFUUIDCreateString(NULL, u); CFRelease(u); if (s) uid = CFBridgingRelease(s); }
                    if (!uid.length) uid = [NSString stringWithFormat:@"display-%u", (unsigned)did];
                    [awake addObject:@{@"id": uid, @"name": [NSString stringWithFormat:@"Display %u", i + 1],
                                       @"main": CGDisplayIsMain(did) ? @YES : @NO, @"built_in": CGDisplayIsBuiltin(did) ? @YES : @NO}];
                }
                for (uint32_t i = 0; i < sn; ++i) {
                    if (CGDisplayIsMain(sleep_ids[i]) && i > 0) {
                        CGDirectDisplayID tmp = sleep_ids[0]; sleep_ids[0] = sleep_ids[i]; sleep_ids[i] = tmp;
                        break;
                    }
                }
                for (uint32_t i = 0; i < sn; ++i) {
                    CGDirectDisplayID did = sleep_ids[i];
                    CFUUIDRef u = CGDisplayCreateUUIDFromDisplayID(did);
                    NSString *uid = nil;
                    if (u) { CFStringRef s = CFUUIDCreateString(NULL, u); CFRelease(u); if (s) uid = CFBridgingRelease(s); }
                    if (!uid.length) uid = [NSString stringWithFormat:@"display-%u", (unsigned)did];
                    [asleep addObject:@{@"id": uid, @"name": [NSString stringWithFormat:@"Display %u", wn + 1 + i],
                                        @"main": CGDisplayIsMain(did) ? @YES : @NO, @"built_in": CGDisplayIsBuiltin(did) ? @YES : @NO}];
                }
            }
            result = @{@"awake": awake, @"asleep": asleep};
        }
        else if ([method isEqual:@"pointer_sample"]) result = iso_pointer_rpc(args);
        else if ([method isEqual:@"find_app"]) result = findAppCall(args);
        else if ([method hasPrefix:@"camera_extension_"]) result = cameraExtensionCli(method, args);
        else if ([method hasPrefix:@"virtual_camera_"]) result = cameraCall(method, args);
        else if ([method hasPrefix:@"vst3_"]) result = vstCall(method, args);
        else result = permissionCall(method, args);
        NSData *body = [NSJSONSerialization dataWithJSONObject:result options:NSJSONWritingWithoutEscapingSlashes error:NULL];
        if (body.length > capacity) body = [NSJSONSerialization dataWithJSONObject:failure(-32000, @"Platform reply exceeds the size limit") options:0 error:NULL];
        if (!body.length || body.length > capacity) return 0;
        memcpy(dst, body.bytes, body.length);
        return body.length;
    }
}
