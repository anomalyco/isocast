// The app around the window: the menu bar, clicks on the Dock icon, updates and
// starting the engine. Nothing here calls into the app or waits on its thread.
// Whatever happens goes out as one line of text on the socket the app hands to
// ish_desktop_open, and the app's own event loop reads it when it gets there:
//
//   menu NAME, layout N, reopen      something was chosen, or the Dock icon clicked
//   engine starting                  a launch is under way
//   engine up                        it answers
//   engine down WHY                  it doesn't, and why
//   identity JSON                    the build of the engine inside this app
//   key NAME MODS                    a number pad or media key, while they're listened for
#import <AppKit/AppKit.h>
#include <errno.h>
#include <fcntl.h>
#include <os/lock.h>
#include <signal.h>
#include <spawn.h>
#include <stdatomic.h>
#include <sys/file.h>
#include <sys/socket.h>
#include <sys/un.h>
#include <sys/wait.h>
#include <time.h>
#include <unistd.h>
#import <IOKit/hidsystem/ev_keymap.h>
#import <objc/runtime.h>

enum {
    LOOK_EDIT = 1u,
    LOOK_LOCKED = 2u,
    LOOK_BUSY = 4u,
    LOOK_STUDIO = 8u,
    LOOK_STATUS = 16u,
    LOOK_SELECTED = 32u,
    LOOK_MODAL = 64u,
    LOOK_SCENES = 128u,
    LOOK_SOURCES = 256u,
    LOOK_MIXER = 512u,
    LOOK_TRANSITIONS = 1024u,
    LOOK_CONTROLS = 2048u,
    LOOK_VERTICAL = 4096u,
    LOOK_READY = 8192u,
    LOOK_PALETTE = 16384u,
    LOOK_CHAT = 32768u,
    LOOK_REMOTE = 65536u,
    LOOK_VCAM_AVAIL = 131072u,
    LOOK_VCAM_ON = 262144u,
    LOOK_VCAM_CAN = 524288u,
};

static NSMenuItem *g_vcam_item;
static NSMenuItem *g_vcam_sep;
static id g_menu_obs;
static id g_motion_obs;

static int g_out = -1;
static os_unfair_lock g_out_lock = OS_UNFAIR_LOCK_INIT;

static void desk_say(NSString *text) {
    NSString *flat = [[text componentsSeparatedByCharactersInSet:NSCharacterSet.newlineCharacterSet] componentsJoinedByString:@" "];
    NSData *line = [[flat stringByAppendingString:@"\n"] dataUsingEncoding:NSUTF8StringEncoding];
    os_unfair_lock_lock(&g_out_lock);
    size_t at = 0;
    while (g_out >= 0 && at < line.length) {
        ssize_t n = write(g_out, (const uint8_t *)line.bytes + at, line.length - at);
        if (n > 0) at += (size_t)n;
        else if (n < 0 && errno == EINTR) continue;
        else break;
    }
    os_unfair_lock_unlock(&g_out_lock);
}

static NSString *desk_string(const uint8_t *p, size_t n) {
    return n > 0 ? [[NSString alloc] initWithBytes:p length:n encoding:NSUTF8StringEncoding] ?: @"" : @"";
}

static NSString *desk_env(const char *name) {
    const char *v = getenv(name);
    return v && v[0] ? [NSFileManager.defaultManager stringWithFileSystemRepresentation:v length:strlen(v)] : nil;
}

// The folder this program is really in, past any symlink that started it.
static NSString *desk_exe_folder(void) {
    return NSBundle.mainBundle.executablePath.stringByResolvingSymlinksInPath.stringByDeletingLastPathComponent;
}

// --- The engine. ---

static dispatch_queue_t g_engine_q;
static _Atomic uint32_t g_starting;

static NSString *engine_app(void) {
    NSString *contents = desk_exe_folder().stringByDeletingLastPathComponent;
    if (![contents.lastPathComponent isEqualToString:@"Contents"]) return nil;
    NSString *app = [contents stringByAppendingPathComponent:@"Helpers/Isocast Engine.app"];
    return [NSBundle bundleWithPath:app].executablePath ? app : nil;
}

static BOOL engine_runs(NSString *path) {
    BOOL folder = NO;
    return path && [NSFileManager.defaultManager fileExistsAtPath:path isDirectory:&folder] && !folder && access(path.fileSystemRepresentation, X_OK) == 0;
}

// The engine to start: ISOCAST_DAEMON, the app inside this one, or a build beside this
// program. `app` is set when it's an app, which LaunchServices opens.
static NSString *engine_find(NSString **app) {
    NSString *chosen = desk_env("ISOCAST_DAEMON");
    if (chosen) return [chosen hasPrefix:@"/"] && engine_runs(chosen) ? chosen : nil;
    NSString *inside = engine_app();
    if (inside) { *app = inside; return [NSBundle bundleWithPath:inside].executablePath; }
    for (NSString *name in @[ @"isocastd-blood", @"isocastd" ]) {
        NSString *beside = [desk_exe_folder() stringByAppendingPathComponent:name];
        if (engine_runs(beside)) return beside;
    }
    return nil;
}

static BOOL engine_answers(const char *path) {
    struct sockaddr_un addr = { .sun_family = AF_UNIX };
    if (strlcpy(addr.sun_path, path, sizeof addr.sun_path) >= sizeof addr.sun_path) return NO;
    int fd = socket(AF_UNIX, SOCK_STREAM, 0);
    if (fd < 0) return NO;
    fcntl(fd, F_SETFD, FD_CLOEXEC);
    fcntl(fd, F_SETFL, fcntl(fd, F_GETFL) | O_NONBLOCK);
    BOOL ok = connect(fd, (struct sockaddr *)&addr, sizeof addr) == 0;
    close(fd);
    return ok;
}

// What the engine is told. An empty setting counts as none. LaunchServices starts it
// clean, so `few` keeps to where things are, the language and Isocast's own settings.
static NSDictionary<NSString *, NSString *> *engine_environment(NSString *log, BOOL few) {
    NSArray *names = @[ @"PATH", @"HOME", @"TMPDIR", @"USER", @"LOGNAME", @"LANG", @"TZ" ], *families = @[ @"ISOCAST_", @"LC_", @"XDG_", @"SSL_" ];
    NSMutableDictionary *env = [NSMutableDictionary dictionary];
    [NSProcessInfo.processInfo.environment enumerateKeysAndObjectsUsingBlock:^(NSString *k, NSString *v, BOOL *stop) {
        (void)stop;
        BOOL pass = !few || [names containsObject:k];
        for (NSString *f in families) if ([k hasPrefix:f]) pass = YES;
        if (pass && (v.length > 0 || ![k hasPrefix:@"ISOCAST_"])) env[k] = v;
    }];
    env[@"ISOCAST_BOOTSTRAP_LOG"] = few ? log : nil;
    return env;
}

static double engine_clock(void) { return NSProcessInfo.processInfo.systemUptime; }

// The engine's app when it's running, whoever opened it; its pid, or 0.
static pid_t engine_running(NSString *app) {
    NSString *want = app.stringByResolvingSymlinksInPath;
    for (NSRunningApplication *it in NSWorkspace.sharedWorkspace.runningApplications)
        if (!it.terminated && [it.bundleURL.path.stringByResolvingSymlinksInPath isEqualToString:want]) return it.processIdentifier;
    return 0;
}

// A running application that has ended says its pid is -1.
static BOOL engine_gone(pid_t pid) { return pid < 0 || (kill(pid, 0) != 0 && errno == ESRCH); }

// Opens the engine's app without bringing it forward; its pid, or 0 when it can't.
// LaunchServices can take seconds to call back about an app with no windows, so an
// engine that answers before that has started all the same.
static pid_t engine_open(NSString *app, NSString *log, const char *path) {
    NSWorkspaceOpenConfiguration *how = NSWorkspaceOpenConfiguration.configuration;
    how.activates = NO;
    how.hides = YES;
    how.addsToRecentItems = NO;
    how.createsNewApplicationInstance = YES;
    how.promptsUserIfNeeded = NO;
    how.environment = engine_environment(log, YES);
    dispatch_semaphore_t done = dispatch_semaphore_create(0);
    __block pid_t pid = 0;
    [NSWorkspace.sharedWorkspace openApplicationAtURL:[NSURL fileURLWithPath:app] configuration:how completionHandler:^(NSRunningApplication *it, NSError *error) {
        if (it && !error) pid = it.processIdentifier;
        dispatch_semaphore_signal(done);
    }];
    double end = engine_clock() + 5;
    pid_t seen = 0;
    while (dispatch_semaphore_wait(done, dispatch_time(DISPATCH_TIME_NOW, 20 * NSEC_PER_MSEC)) != 0) {
        if (!seen) seen = engine_running(app);
        if (engine_answers(path) || engine_clock() > end || (seen && engine_gone(seen))) return seen;
    }
    return pid;
}

// Starts the program in a session of its own, so quitting this window or closing a
// terminal leaves it recording; its pid, or 0.
static pid_t engine_spawn(NSString *program, NSString *log) {
    NSDictionary<NSString *, NSString *> *env = engine_environment(log, NO);
    char **vars = calloc(env.count + 1, sizeof *vars);
    if (!vars) return 0;
    size_t n = 0;
    for (NSString *k in env) vars[n++] = (char *)[NSString stringWithFormat:@"%@=%@", k, env[k]].UTF8String;
    posix_spawnattr_t attr;
    posix_spawn_file_actions_t files;
    if (posix_spawnattr_init(&attr) != 0) { free(vars); return 0; }
    if (posix_spawn_file_actions_init(&files) != 0) { posix_spawnattr_destroy(&attr); free(vars); return 0; }
    sigset_t none, all;
    sigemptyset(&none);
    sigfillset(&all);
    posix_spawnattr_setsigmask(&attr, &none);
    posix_spawnattr_setsigdefault(&attr, &all);
    posix_spawnattr_setflags(&attr, POSIX_SPAWN_SETSID | POSIX_SPAWN_CLOEXEC_DEFAULT | POSIX_SPAWN_SETSIGMASK | POSIX_SPAWN_SETSIGDEF);
    posix_spawn_file_actions_addopen(&files, 0, "/dev/null", O_RDONLY, 0);
    posix_spawn_file_actions_addopen(&files, 1, log.fileSystemRepresentation, O_WRONLY | O_CREAT | O_APPEND | O_NOFOLLOW, 0600);
    posix_spawn_file_actions_adddup2(&files, 1, 2);
    const char *path = program.fileSystemRepresentation;
    char *argv[] = { (char *)path, NULL };
    pid_t pid = 0;
    int rc = posix_spawn(&pid, path, &files, &attr, argv, vars);
    posix_spawn_file_actions_destroy(&files);
    posix_spawnattr_destroy(&attr);
    free(vars);
    return rc == 0 ? pid : 0;
}

// Collects a spawned engine when it exits, however long that takes.
static void engine_reap(pid_t pid) {
    dispatch_source_t s = dispatch_source_create(DISPATCH_SOURCE_TYPE_PROC, (uintptr_t)pid, DISPATCH_PROC_EXIT, dispatch_get_global_queue(QOS_CLASS_UTILITY, 0));
    dispatch_source_set_event_handler(s, ^{ waitpid(pid, NULL, WNOHANG); dispatch_source_cancel(s); });
    dispatch_resume(s);
    if (waitpid(pid, NULL, WNOHANG) == pid) dispatch_source_cancel(s);
}

// Runs the engine and waits up to 20 seconds for it to answer. Why it doesn't, or nil;
// `gone` when it ended instead.
static NSString *engine_run(NSString *program, NSString *app, NSString *log, const char *path, BOOL *gone) {
    *gone = NO;
    pid_t opened = app ? engine_open(app, log, path) : 0;
    if (engine_answers(path)) return nil;
    pid_t child = opened ? 0 : engine_spawn(program, log);
    if (!opened && !child) return [NSString stringWithFormat:@"Can't start %@", program.lastPathComponent];
    double end = engine_clock() + 20;
    useconds_t nap = 10000;
    while (!engine_answers(path)) {
        *gone = child ? waitpid(child, NULL, WNOHANG) == child : engine_gone(opened);
        if (*gone) return engine_answers(path) ? nil : @"It stopped as it was starting";
        if (engine_clock() > end) break;
        usleep(nap);
        nap = nap * 2 > 100000 ? 100000 : nap * 2;
    }
    if (child) engine_reap(child);
    return engine_answers(path) ? nil : @"It isn't answering";
}

// Where the engine says why it couldn't start: with its other logs, or beside a socket
// that isn't the usual one.
static NSString *engine_log(NSString *stem) {
    NSString *home = [NSHomeDirectory() stringByAppendingPathComponent:@"Library"];
    NSString *folder = desk_env("ISOCAST_LOG_DIR") ?: [home stringByAppendingPathComponent:@"Logs/Isocast"];
    if (![stem isEqualToString:[home stringByAppendingPathComponent:@"Application Support/Isocast/isocastd"]]) return [stem stringByAppendingString:@".log"];
    [NSFileManager.defaultManager createDirectoryAtPath:folder withIntermediateDirectories:YES attributes:@{ NSFilePosixPermissions: @0700 } error:nil];
    return [folder stringByAppendingPathComponent:@"launch.log"];
}

// Starts the engine for `socket` unless one answers there. Every app and command
// line that wants the engine takes the same lock first, and nobody removes the file:
// they must all be holding the same one.
static NSString *engine_start(NSString *socket) {
    const char *path = socket.fileSystemRepresentation;
    if (strlen(path) >= sizeof((struct sockaddr_un *)0)->sun_path) return @"The path of its socket is too long";
    if (engine_answers(path)) return nil;
    NSString *app = nil, *program = engine_find(&app);
    if (!engine_runs(program)) return desk_env("ISOCAST_DAEMON")
        ? @"ISOCAST_DAEMON must be an absolute path to an executable"
        : @"This copy of Isocast has no engine in it";
    NSString *stem = socket.stringByDeletingPathExtension, *log = engine_log(stem), *lock = [stem stringByAppendingString:@".launch.lock"];
    NSError *error = nil;
    if (![NSFileManager.defaultManager createDirectoryAtPath:socket.stringByDeletingLastPathComponent withIntermediateDirectories:YES attributes:nil error:&error]) return error.localizedDescription;
    int guard = open(lock.fileSystemRepresentation, O_RDWR | O_CREAT | O_CLOEXEC | O_NOFOLLOW, 0600);
    if (guard < 0) return [NSString stringWithFormat:@"Can't open %@: %s", lock.stringByAbbreviatingWithTildeInPath, strerror(errno)];
    double end = engine_clock() + 35;
    while (flock(guard, LOCK_EX | LOCK_NB) != 0) {
        BOOL held = errno == EWOULDBLOCK || errno == EINTR, up = engine_answers(path);
        if (up || !held || engine_clock() > end) { close(guard); return up ? nil : @"Another app is still starting it"; }
        usleep(25000);
    }
    NSString *why = nil;
    if (!engine_answers(path)) {
        // If an engine just accepted idle shutdown, wait briefly for its
        // instance lock to clear before launching the replacement.
        NSString *dlock = [stem stringByAppendingString:@".lock"];
        double lwait = engine_clock() + 10;
        while (!engine_answers(path) && engine_clock() < lwait) {
            int lfd = open(dlock.fileSystemRepresentation, O_RDONLY | O_NONBLOCK | O_NOFOLLOW | O_CLOEXEC);
            if (lfd < 0) break;
            BOOL held = flock(lfd, LOCK_SH | LOCK_NB) != 0 && errno == EWOULDBLOCK;
            close(lfd);
            if (!held) break;
            usleep(25000);
        }
    }
    if (!engine_answers(path)) {
        BOOL gone = NO;
        why = engine_run(program, app, log, path, &gone);
        // One on its way out can hold its lock a moment longer than its socket.
        if (gone && why) { usleep(300000); why = engine_run(program, app, log, path, &gone); }
    }
    close(guard);
    return why ? [NSString stringWithFormat:@"%@. Its log is %@", why, log.stringByAbbreviatingWithTildeInPath] : nil;
}

// What the engine installed for this app says it is. Given a socket path inside
// its own executable file so one too old to know the flag cannot bind a live socket.
static void engine_identity(void) {
    NSString *app = nil, *program = engine_find(&app);
    if (!engine_runs(program)) {
        desk_say(@"identity {\"error\":\"missing\"}");
        return;
    }
    NSString *canon = program.stringByResolvingSymlinksInPath ?: program;
    NSString *bundleBuild = (!desk_env("ISOCAST_DAEMON") && app)
        ? ([[NSBundle bundleWithPath:app] objectForInfoDictionaryKey:@"CFBundleVersion"] ?: @"")
        : @"";
    NSMutableDictionary *env = [NSProcessInfo.processInfo.environment mutableCopy];
    env[@"ISOCAST_SOCKET"] = [program stringByAppendingPathComponent:@"none"];
    env[@"ISOCAST_BOOTSTRAP_LOG"] = nil;
    NSTask *task = [NSTask new];
    NSPipe *out = NSPipe.pipe;
    task.executableURL = [NSURL fileURLWithPath:program];
    task.arguments = @[ @"--build-identity" ];
    task.environment = env;
    task.standardInput = task.standardError = NSFileHandle.fileHandleWithNullDevice;
    task.standardOutput = out;
    dispatch_semaphore_t done = dispatch_semaphore_create(0);
    task.terminationHandler = ^(NSTask *t) { (void)t; dispatch_semaphore_signal(done); };
    if (![task launchAndReturnError:nil]) {
        desk_say(@"identity {\"error\":\"failed\"}");
        return;
    }
    if (dispatch_semaphore_wait(done, dispatch_time(DISPATCH_TIME_NOW, 5 * NSEC_PER_SEC)) != 0) {
        kill(task.processIdentifier, SIGKILL);
        desk_say(@"identity {\"error\":\"timeout\"}");
        return;
    }
    if (task.terminationStatus != 0) {
        desk_say(@"identity {\"error\":\"failed\"}");
        return;
    }
    NSData *said = [out.fileHandleForReading readDataUpToLength:4096 error:nil];
    id json = said.length > 0 ? [NSJSONSerialization JSONObjectWithData:said options:0 error:nil] : nil;
    if (![json isKindOfClass:NSDictionary.class]) {
        desk_say(@"identity {\"error\":\"invalid\"}");
        return;
    }
    NSDictionary *wrap = @{ @"build": json, @"path": canon, @"bundle_build": bundleBuild };
    NSData *line = [NSJSONSerialization dataWithJSONObject:wrap options:0 error:nil];
    if (line) desk_say([@"identity " stringByAppendingString:[[NSString alloc] initWithData:line encoding:NSUTF8StringEncoding]]);
}

// --- Updates. Sparkle comes with the packaged app; without it there's no menu item. ---

@protocol IshUpdater <NSObject>
- (instancetype)initWithStartingUpdater:(BOOL)start updaterDelegate:(id)delegate userDriverDelegate:(id)driver;
- (id<IshUpdater>)updater;
- (NSURL *)clearFeedURLFromUserDefaults;
- (BOOL)startUpdater:(NSError **)error;
- (BOOL)canCheckForUpdates;
- (BOOL)automaticallyChecksForUpdates;
- (void)setAutomaticallyChecksForUpdates:(BOOL)on;
- (void)checkForUpdates:(id)sender;
@end

static uint32_t g_look, g_layout;
static id<IshUpdater> g_updates;

@interface IshUpdates : NSObject
@end
@implementation IshUpdates
// The daily check waits for the show to end, so its window never opens over one.
- (BOOL)updater:(id)updater mayPerformUpdateCheck:(NSInteger)check error:(NSError **)error {
    (void)updater;
    if (check == 0 || !(g_look & LOOK_BUSY)) return YES;
    if (error) *error = [NSError errorWithDomain:@"dev.isocast.update" code:1 userInfo:@{ NSLocalizedDescriptionKey: @"Isocast is recording or live" }];
    return NO;
}
@end

// Only local update tests may use cleartext without an explicit opt-in.
static BOOL updates_feed_ok(NSString *feed) {
    if (![feed isKindOfClass:NSString.class]) return NO;
    NSURLComponents *url = [NSURLComponents componentsWithString:feed];
    if (!url.URL || !url.host.length || url.user || url.password) return NO;
    if ([url.scheme.lowercaseString isEqualToString:@"https"]) return YES;
    return [url.scheme.lowercaseString isEqualToString:@"http"] &&
           ([url.host isEqualToString:@"127.0.0.1"] || [desk_env("ISOCAST_ALLOW_TEST_FEED") isEqualToString:@"1"]);
}

static void updates_start(void) {
    static IshUpdates *delegate;
    NSBundle *app = NSBundle.mainBundle;
    if (g_updates || !updates_feed_ok([app objectForInfoDictionaryKey:@"SUFeedURL"])) return;
    NSBundle *sparkle = [NSBundle bundleWithPath:[app.privateFrameworksPath stringByAppendingPathComponent:@"Sparkle.framework"]];
    if (![sparkle loadAndReturnError:nil]) return;
    Class made = NSClassFromString(@"SPUStandardUpdaterController");
    if (!made) return;
    delegate = [IshUpdates new];
    g_updates = [(id<IshUpdater>)[made alloc] initWithStartingUpdater:NO updaterDelegate:delegate userDriverDelegate:nil];
    // Only the feed in Info.plist counts, whatever an old setting says.
    id<IshUpdater> updater = g_updates.updater;
    if ([updater respondsToSelector:@selector(clearFeedURLFromUserDefaults)]) (void)[updater clearFeedURLFromUserDefaults];
    if (![updater startUpdater:nil]) g_updates = nil;
}

// --- The menu bar and the Dock. ---

@interface IshMenu : NSObject <NSMenuItemValidation>
@property(nonatomic, copy) NSString *version;
@end
@implementation IshMenu
- (void)choose:(NSMenuItem *)item { desk_say(item.representedObject); }
- (void)about:(id)sender {
    (void)sender;
    [NSApp activateIgnoringOtherApps:YES];
    NSString *packaged = [NSBundle.mainBundle objectForInfoDictionaryKey:@"CFBundleShortVersionString"];
    [NSApp orderFrontStandardAboutPanelWithOptions:@{ NSAboutPanelOptionApplicationName: @"Isocast", NSAboutPanelOptionApplicationVersion: packaged ?: self.version }];
}
- (void)updates:(id)sender { [g_updates checkForUpdates:sender]; }
- (BOOL)validateMenuItem:(NSMenuItem *)item {
    if (item.action == @selector(updates:)) return g_updates && g_updates.updater.canCheckForUpdates;
    if (item.action == @selector(about:)) return YES;
    NSString *what = item.representedObject;
    BOOL on = NO;
    if ([what isEqual:@"menu edit"]) on = (g_look & LOOK_EDIT) != 0;
    else if ([what isEqual:@"menu lock"]) on = (g_look & LOOK_LOCKED) != 0;
    else if ([what isEqual:@"menu studio"]) on = (g_look & LOOK_STUDIO) != 0;
    else if ([what isEqual:@"menu status-bar"]) on = (g_look & LOOK_STATUS) != 0;
    else if ([what isEqual:@"menu dock-scenes"]) on = (g_look & LOOK_SCENES) != 0;
    else if ([what isEqual:@"menu dock-sources"]) on = (g_look & LOOK_SOURCES) != 0;
    else if ([what isEqual:@"menu dock-mixer"]) on = (g_look & LOOK_MIXER) != 0;
    else if ([what isEqual:@"menu dock-transitions"]) on = (g_look & LOOK_TRANSITIONS) != 0;
    else if ([what isEqual:@"menu dock-controls"]) on = (g_look & LOOK_CONTROLS) != 0;
    else if ([what isEqual:@"menu dock-chat"]) on = (g_look & LOOK_CHAT) != 0;
    else if ([what isEqual:@"menu dock-vertical"]) on = (g_look & LOOK_VERTICAL) != 0;
    else if ([what hasPrefix:@"layout "]) on = [what substringFromIndex:7].integerValue == (NSInteger)g_layout;
    item.state = on ? NSControlStateValueOn : NSControlStateValueOff;
    if ([what isEqual:@"menu vcam"]) {
        BOOL avail = (g_look & LOOK_VCAM_AVAIL) != 0;
        item.hidden = !avail;
        if (g_vcam_sep) g_vcam_sep.hidden = !avail;
        item.title = (g_look & LOOK_VCAM_ON) ? @"Stop Virtual Camera" : @"Start Virtual Camera";
        if (!avail || (g_look & LOOK_MODAL)) return NO;
        return (g_look & LOOK_VCAM_CAN) != 0;
    }
    if ([what isEqual:@"menu palette"] && (g_look & LOOK_PALETTE)) return YES;
    if (g_look & LOOK_MODAL) return NO;
    if ((g_look & LOOK_REMOTE) && ([what isEqual:@"menu accounts"] || [what isEqual:@"menu projectors"] || [what isEqual:@"menu optimize"] || [what isEqual:@"menu permissions"])) return NO;
    if ([what isEqual:@"menu source-props"]) return (g_look & LOOK_SELECTED) != 0;
    if ([what isEqual:@"menu remove-source"]) return (g_look & LOOK_SELECTED) != 0 && (g_look & LOOK_READY) != 0;
    if ([what isEqual:@"menu add-scene"] || [what isEqual:@"menu add-source"] || [what isEqual:@"menu add-cue"]) return (g_look & LOOK_READY) != 0;
    if ((g_look & LOOK_LOCKED) &&
        ([what isEqual:@"menu edit"] || [what isEqual:@"menu dock-scenes"] ||
         [what isEqual:@"menu dock-sources"] || [what isEqual:@"menu dock-mixer"] ||
         [what isEqual:@"menu dock-controls"] || [what isEqual:@"menu dock-chat"] || [what isEqual:@"menu dock-vertical"])) return NO;
    return YES;
}
@end

// Stands in front of the window toolkit's own delegate, which still answers
// everything but a click on the Dock icon.
@interface IshDelegate : NSObject <NSApplicationDelegate>
@property(nonatomic, strong) id<NSApplicationDelegate> next;
@end
@implementation IshDelegate
- (BOOL)respondsToSelector:(SEL)what { return [super respondsToSelector:what] || [self.next respondsToSelector:what]; }
- (id)forwardingTargetForSelector:(SEL)what { (void)what; return self.next; }
- (BOOL)applicationShouldHandleReopen:(NSApplication *)app hasVisibleWindows:(BOOL)any {
    if (!any) desk_say(@"reopen");
    return [self.next applicationShouldHandleReopen:app hasVisibleWindows:any];
}
@end

static IshMenu *g_menu;
static NSMenuItem *g_view;
static IshDelegate *g_delegate;

static NSMenuItem *menu_say(NSMenu *menu, NSString *title, NSString *what, NSString *key, NSEventModifierFlags mods) {
    NSMenuItem *item = [menu addItemWithTitle:title action:@selector(choose:) keyEquivalent:key];
    item.target = g_menu;
    item.representedObject = what;
    if (key.length > 0) item.keyEquivalentModifierMask = mods;
    return item;
}

static NSMenu *menu_app(void) {
    NSMenu *menu = [[NSMenu alloc] initWithTitle:@"Isocast"];
    [menu addItemWithTitle:@"About Isocast" action:@selector(about:) keyEquivalent:@""].target = g_menu;
    if (g_updates) [menu addItemWithTitle:@"Check for Updates…" action:@selector(updates:) keyEquivalent:@""].target = g_menu;
    [menu addItem:NSMenuItem.separatorItem];
    menu_say(menu, @"Settings…", @"menu settings", @",", NSEventModifierFlagCommand);
    [menu addItem:NSMenuItem.separatorItem];
    [menu addItemWithTitle:@"Hide Isocast" action:@selector(hide:) keyEquivalent:@"h"];
    [menu addItemWithTitle:@"Hide Others" action:@selector(hideOtherApplications:) keyEquivalent:@"h"].keyEquivalentModifierMask = NSEventModifierFlagCommand | NSEventModifierFlagOption;
    [menu addItemWithTitle:@"Show All" action:@selector(unhideAllApplications:) keyEquivalent:@""];
    [menu addItem:NSMenuItem.separatorItem];
    [menu addItemWithTitle:@"Quit Isocast" action:@selector(terminate:) keyEquivalent:@"q"];
    return menu;
}

static NSMenu *menu_file(void) {
    NSMenu *menu = [[NSMenu alloc] initWithTitle:@"File"];
    menu_say(menu, @"Show Recordings", @"menu recordings", @"", 0);
    menu_say(menu, @"Past Shows\u2026", @"menu shows", @"", 0);
    [menu addItem:NSMenuItem.separatorItem];
    menu_say(menu, @"Add Scene\u2026", @"menu add-scene", @"n", NSEventModifierFlagCommand | NSEventModifierFlagShift);
    menu_say(menu, @"Add Source\u2026", @"menu add-source", @"a", NSEventModifierFlagCommand | NSEventModifierFlagShift);
    [menu addItem:NSMenuItem.separatorItem];
    menu_say(menu, @"Profiles and Scene Collections\u2026", @"menu library", @"", 0);
    menu_say(menu, @"Remote Engines\u2026", @"menu remote", @"", 0);
    [menu addItem:NSMenuItem.separatorItem];
    // Cmd+, stays on the application menu's Settings item to avoid duplicate key equivalents.
    menu_say(menu, @"Settings\u2026", @"menu settings", @"", 0);
    return menu;
}

static void menu_edit_extend(NSMenu *menu) {
    // Keep pkg/ui's Edit submenu instance (and its Undo/Redo/Cut/Copy/Paste/Select All)
    // intact so shell_mac.m keeps routing standard edit chords to Blood.
    [menu addItem:NSMenuItem.separatorItem];
    menu_say(menu, @"History\u2026", @"menu history", @"", 0);
    menu_say(menu, @"Source Properties\u2026", @"menu source-props", @"", 0);
    menu_say(menu, @"Advanced Audio Properties\u2026", @"menu audio-props", @"", 0);
    [menu addItem:NSMenuItem.separatorItem];
    menu_say(menu, @"Remove Selected Source", @"menu remove-source", @"", 0);
}

static NSMenu *menu_view(NSArray<NSString *> *layouts) {
    NSMenu *menu = [[NSMenu alloc] initWithTitle:@"View"];
    menu_say(menu, @"Search\u2026", @"menu palette", @"k", NSEventModifierFlagCommand);
    menu_say(menu, @"Studio Mode", @"menu studio", @"", 0);
    menu_say(menu, @"Projectors and Multiview\u2026", @"menu projectors", @"", 0);
    menu_say(menu, @"Status Bar", @"menu status-bar", @"", 0);
    [menu addItem:NSMenuItem.separatorItem];
    NSMenu *layout_menu = [[NSMenu alloc] initWithTitle:@"Window Layout"];
    for (NSUInteger i = 0; i < layouts.count && i < 9; i++)
        menu_say(layout_menu, layouts[i], [NSString stringWithFormat:@"layout %lu", (unsigned long)i], [NSString stringWithFormat:@"%lu", (unsigned long)i + 1], NSEventModifierFlagControl);
    NSMenuItem *layout_item = [[NSMenuItem alloc] initWithTitle:@"Window Layout" action:nil keyEquivalent:@""];
    layout_item.submenu = layout_menu;
    [menu addItem:layout_item];
    menu_say(menu, @"Edit Layout", @"menu edit", @"e", NSEventModifierFlagCommand);
    menu_say(menu, @"Toggle Daylight", @"menu daylight", @"", 0);
    [menu addItem:NSMenuItem.separatorItem];
    [menu addItemWithTitle:@"Enter Full Screen" action:@selector(toggleFullScreen:) keyEquivalent:@"f"].keyEquivalentModifierMask = NSEventModifierFlagCommand | NSEventModifierFlagControl;
    return menu;
}

static NSMenu *menu_docks(void) {
    NSMenu *menu = [[NSMenu alloc] initWithTitle:@"Docks"];
    menu_say(menu, @"Lock Docks", @"menu lock", @"", 0);
    menu_say(menu, @"Reset Docks", @"menu reset-docks", @"", 0);
    [menu addItem:NSMenuItem.separatorItem];
    menu_say(menu, @"Scenes", @"menu dock-scenes", @"", 0);
    menu_say(menu, @"Sources", @"menu dock-sources", @"", 0);
    menu_say(menu, @"Audio Mixer", @"menu dock-mixer", @"", 0);
    menu_say(menu, @"Scene Transitions", @"menu dock-transitions", @"", 0);
    menu_say(menu, @"Controls", @"menu dock-controls", @"", 0);
    menu_say(menu, @"Chat", @"menu dock-chat", @"", 0);
    [menu addItem:NSMenuItem.separatorItem];
    menu_say(menu, @"Extra Canvas", @"menu dock-vertical", @"", 0);
    return menu;
}

static NSMenu *menu_tools(void) {
    NSMenu *menu = [[NSMenu alloc] initWithTitle:@"Tools"];
    g_vcam_item = menu_say(menu, @"Start Virtual Camera", @"menu vcam", @"", 0);
    g_vcam_sep = [NSMenuItem separatorItem];
    [menu addItem:g_vcam_sep];
    g_vcam_item.hidden = YES;
    g_vcam_sep.hidden = YES;
    menu_say(menu, @"Auto-Configuration Wizard\u2026", @"menu optimize", @"", 0);
    menu_say(menu, @"Add Cue\u2026", @"menu add-cue", @"", 0);
    menu_say(menu, @"Accounts\u2026", @"menu accounts", @"", 0);
    menu_say(menu, @"Chat\u2026", @"menu chat", @"", 0);
    menu_say(menu, @"Permissions\u2026", @"menu permissions", @"", 0);
    menu_say(menu, @"Hotkeys\u2026", @"menu hotkeys", @"", 0);
    menu_say(menu, @"Diagnostics\u2026", @"menu diagnostics", @"", 0);
    return menu;
}

// --- Exports for isocast_ui.MacDesktop. ---

// Events go to `fd`, a non-blocking socket the caller keeps open until ish_desktop_close.
// An empty ISOCAST_ setting goes away here, because LaunchServices hands an engine
// this program's own settings on top of the ones it's given.
void ish_desktop_open(int32_t fd) {
    @autoreleasepool {
        [NSProcessInfo.processInfo.environment enumerateKeysAndObjectsUsingBlock:^(NSString *k, NSString *v, BOOL *stop) {
            (void)stop;
            if (v.length == 0 && [k hasPrefix:@"ISOCAST_"]) unsetenv(k.UTF8String);
        }];
    }
    int on = 1;
    setsockopt(fd, SOL_SOCKET, SO_NOSIGPIPE, &on, sizeof on);
    os_unfair_lock_lock(&g_out_lock);
    g_out = fd;
    os_unfair_lock_unlock(&g_out_lock);
    if (!g_engine_q) g_engine_q = dispatch_queue_create("isocast-ui.engine", dispatch_queue_attr_make_with_qos_class(DISPATCH_QUEUE_SERIAL, QOS_CLASS_USER_INITIATED, 0));
    @autoreleasepool {
        if (!g_menu_obs) {
            g_menu_obs = [NSNotificationCenter.defaultCenter
                addObserverForName:NSMenuDidBeginTrackingNotification
                object:nil
                queue:nil
                usingBlock:^(NSNotification *note) {
                    (void)note;
                    desk_say(@"menu-open");
                }];
        }
        if (!g_motion_obs) {
            g_motion_obs = [NSWorkspace.sharedWorkspace.notificationCenter
                addObserverForName:NSWorkspaceAccessibilityDisplayOptionsDidChangeNotification
                object:nil
                queue:NSOperationQueue.mainQueue
                usingBlock:^(NSNotification *note) {
                    (void)note;
                    desk_say(NSWorkspace.sharedWorkspace.accessibilityDisplayShouldReduceMotion ? @"motion reduced" : @"motion full");
                }];
        }
        if (NSWorkspace.sharedWorkspace.accessibilityDisplayShouldReduceMotion)
            desk_say(@"motion reduced");
    }
}

void ish_proc_stop_all(void);

void ish_desktop_close(void) {
    @autoreleasepool {
        if (g_menu_obs) {
            [NSNotificationCenter.defaultCenter removeObserver:g_menu_obs];
            g_menu_obs = nil;
        }
        if (g_motion_obs) {
            [NSWorkspace.sharedWorkspace.notificationCenter removeObserver:g_motion_obs];
            g_motion_obs = nil;
        }
    }
    ish_proc_stop_all();
    os_unfair_lock_lock(&g_out_lock);
    g_out = -1;
    os_unfair_lock_unlock(&g_out_lock);
}

// Writes the app's resource folder (0) or the folder its program is in (1); returns
// its length, 0 when it doesn't fit.
uint32_t ish_desktop_folder(uint32_t which, uint8_t *out, size_t cap) {
    @autoreleasepool {
        const char *path = (which == 0 ? NSBundle.mainBundle.resourcePath : desk_exe_folder()).fileSystemRepresentation;
        size_t n = path ? strlen(path) : 0;
        if (n > cap) return 0;
        if (n > 0) memcpy(out, path, n);
        return (uint32_t)n;
    }
}

// Fills the menu bar once the window is open, and again when `words` change: the
// version, then a line for each layout in the View menu.
void ish_desktop_menus(const uint8_t *words, size_t len) {
    @autoreleasepool {
        NSArray<NSMenuItem *> *tops = NSApp.mainMenu.itemArray;
        NSArray<NSString *> *lines = [desk_string(words, len) componentsSeparatedByString:@"\n"], *layouts = [lines subarrayWithRange:NSMakeRange(1, lines.count - 1)];
        if (tops.count == 0) return;
        if (g_menu) { g_view.submenu = menu_view(layouts); return; }
        g_menu = [IshMenu new];
        g_menu.version = lines[0];
        updates_start();
        NSMenu *bar = NSApp.mainMenu;
        tops[0].submenu = menu_app();
        NSMenuItem *win_top = nil;
        for (NSMenuItem *top in tops) {
            if ([top.submenu.title isEqualToString:@"Edit"]) { menu_edit_extend(top.submenu); }
            else if ([top.submenu.title isEqualToString:@"View"]) { g_view = top; top.submenu = menu_view(layouts); }
            else if ([top.submenu.title isEqualToString:@"Window"]) {
                win_top = top;
                [top.submenu addItem:NSMenuItem.separatorItem];
                [top.submenu addItemWithTitle:@"Bring All to Front" action:@selector(arrangeInFront:) keyEquivalent:@""];
            }
        }
        NSMenuItem *file_item = [[NSMenuItem alloc] init];
        file_item.submenu = menu_file();
        [bar insertItem:file_item atIndex:1];
        NSInteger before_win = win_top ? [bar indexOfItem:win_top] : (NSInteger)bar.numberOfItems;
        if (before_win < 0) before_win = (NSInteger)bar.numberOfItems;
        NSMenuItem *docks_item = [[NSMenuItem alloc] init];
        docks_item.submenu = menu_docks();
        [bar insertItem:docks_item atIndex:before_win];
        NSMenuItem *tools_item = [[NSMenuItem alloc] init];
        tools_item.submenu = menu_tools();
        [bar insertItem:tools_item atIndex:before_win + 1];
        g_delegate = [IshDelegate new];
        g_delegate.next = NSApp.delegate;
        NSApp.delegate = g_delegate;
    }
}

// `flags`: 1 the layout is being edited, 2 it's locked, 4 recording or live.
void ish_desktop_look(uint32_t flags, uint32_t layout) {
    g_look = flags;
    g_layout = layout;
    if (g_vcam_item) {
        BOOL avail = (flags & LOOK_VCAM_AVAIL) != 0;
        g_vcam_item.hidden = !avail;
        if (g_vcam_sep) g_vcam_sep.hidden = !avail;
        g_vcam_item.title = (flags & LOOK_VCAM_ON) ? @"Stop Virtual Camera" : @"Start Virtual Camera";
    }
}

// --- The pointer over a corner. ---

// The slanted resize pointer: 1 from the top left down, 2 from the bottom left up. macOS 15 has
// its own. Before that it's the sideways one, turned.
static NSCursor *slanted(uint32_t way) {
    if (@available(macOS 15.0, *))
        return [NSCursor frameResizeCursorFromPosition:way == 1 ? NSCursorFrameResizePositionTopLeft : NSCursorFrameResizePositionTopRight inDirections:NSCursorFrameResizeDirectionsAll];
    static NSCursor *made[2];
    NSUInteger i = way == 1 ? 0 : 1;
    if (!made[i]) {
        NSImage *flat = NSCursor.resizeLeftRightCursor.image;
        CGFloat side = ceil(hypot(flat.size.width, flat.size.height));
        NSImage *image = [NSImage imageWithSize:NSMakeSize(side, side) flipped:NO drawingHandler:^BOOL(NSRect box) {
            NSAffineTransform *turn = [NSAffineTransform transform];
            [turn translateXBy:NSMidX(box) yBy:NSMidY(box)];
            [turn rotateByDegrees:way == 1 ? -45 : 45];
            [turn concat];
            [flat drawInRect:NSMakeRect(-flat.size.width / 2, -flat.size.height / 2, flat.size.width, flat.size.height)];
            return YES;
        }];
        made[i] = [[NSCursor alloc] initWithImage:image hotSpot:NSMakePoint(side / 2, side / 2)];
    }
    return made[i];
}

// The window puts its own pointer back whenever it likes, so while this one is out the window's
// pointer areas are off.
void ish_desktop_slant(uint32_t way) {
    static uint32_t now;
    static __weak NSWindow *on;
    if (way == now) return;
    @autoreleasepool {
        if (way == 0) {
            [on enableCursorRects];
            [on resetCursorRects];
            [NSCursor.arrowCursor set];
            on = nil;
        } else {
            NSWindow *window = NSApp.keyWindow;
            if (!window) return;
            if (now == 0) { [window disableCursorRects]; on = window; }
            [slanted(way) set];
        }
    }
    now = way;
}

// --- Keys without a name in the window. ---

static NSString *pad_key(unsigned short code) {
    static NSString *const digits[] = {@"0", @"1", @"2", @"3", @"4", @"5", @"6", @"7", nil, @"8", @"9"};
    if (code >= 82 && code <= 92 && digits[code - 82]) return [@"numpad_" stringByAppendingString:digits[code - 82]];
    switch (code) {
        case 65: return @"numpad_decimal";
        case 67: return @"numpad_multiply";
        case 69: return @"numpad_plus";
        case 71: return @"numpad_clear";
        case 75: return @"numpad_divide";
        case 76: return @"numpad_enter";
        case 78: return @"numpad_minus";
        case 81: return @"numpad_equal";
        default: return nil;
    }
}

static NSString *media_key(NSEvent *e) {
    // Media keys come as a system event: the key, then whether it went down.
    if (e.subtype != 8 || ((e.data1 & 0xff00) >> 8) != NX_KEYDOWN) return nil;
    switch ((e.data1 & 0xffff0000) >> 16) {
        case NX_KEYTYPE_PLAY: return @"media_play_pause";
        case NX_KEYTYPE_NEXT: case NX_KEYTYPE_FAST: return @"media_next";
        case NX_KEYTYPE_PREVIOUS: case NX_KEYTYPE_REWIND: return @"media_previous";
        case NX_KEYTYPE_SOUND_UP: return @"media_volume_up";
        case NX_KEYTYPE_SOUND_DOWN: return @"media_volume_down";
        case NX_KEYTYPE_MUTE: return @"media_mute";
        default: return nil;
    }
}

static BOOL g_ear;
static NSEvent *(*g_next)(id, SEL, NSEventMask, NSDate *, NSRunLoopMode, BOOL);

// The window takes its key presses straight from here, so this is the only place to hear one before it does.
static NSEvent *next_heard(id app, SEL what, NSEventMask mask, NSDate *until, NSRunLoopMode mode, BOOL take) {
    NSEvent *e = g_next(app, what, mask, until, mode, take);
    if (!g_ear || !take || !e) return e;
    NSString *name = e.type == NSEventTypeKeyDown ? pad_key(e.keyCode) : e.type == NSEventTypeSystemDefined ? media_key(e) : nil;
    if (!name) return e;
    NSEventModifierFlags held = e.modifierFlags;
    int mods = (held & NSEventModifierFlagControl ? 1 : 0) | (held & NSEventModifierFlagOption ? 2 : 0) | (held & NSEventModifierFlagShift ? 4 : 0) | (held & NSEventModifierFlagCommand ? 8 : 0);
    desk_say([NSString stringWithFormat:@"key %@ %d", name, mods]);
    return nil;
}

// Says those keys as they're pressed, and keeps them from the window, until it's turned off.
void ish_desktop_listen(uint32_t on) {
    g_ear = on != 0;
    if (!g_ear || g_next) return;
    Method next = class_getInstanceMethod(NSApplication.class, @selector(nextEventMatchingMask:untilDate:inMode:dequeue:));
    g_next = (NSEvent *(*)(id, SEL, NSEventMask, NSDate *, NSRunLoopMode, BOOL))method_setImplementation(next, (IMP)next_heard);
}

// `ask`: 1 looks for a newer app now, 2 has it look by itself every day, 3 doesn't.
// The answer: 1 when there's anything to look with, and 2 when it looks by itself.
uint32_t ish_desktop_updates(uint32_t ask) {
    @autoreleasepool {
        id<IshUpdater> updater = g_updates.updater;
        if (!updater) return 0;
        if (ask == 1 && updater.canCheckForUpdates) [g_updates checkForUpdates:nil];
        if (ask > 1) updater.automaticallyChecksForUpdates = ask == 2;
        return updater.automaticallyChecksForUpdates ? 3 : 1;
    }
}

// Starts the engine for `socket` in the background unless a start is already under way.
void ish_engine_start(const uint8_t *socket, size_t len) {
    NSString *path = desk_string(socket, len);
    if (!g_engine_q || path.length == 0 || atomic_exchange(&g_starting, 1)) return;
    desk_say(@"engine starting");
    dispatch_async(g_engine_q, ^{
        @autoreleasepool {
            NSString *why = engine_start(path);
            atomic_store(&g_starting, 0);
            desk_say(why ? [@"engine down " stringByAppendingString:why] : @"engine up");
        }
    });
}

// Asks the engine inside this app what build it is; the answer comes as an event.
void ish_engine_identity(void) {
    if (g_engine_q) dispatch_async(g_engine_q, ^{ @autoreleasepool { engine_identity(); } });
}
// --- Projector child process primitives (portable ABI with Linux & Windows). ---

enum { ISH_PROC_MAX = 32 };

typedef struct {
    int32_t handle;
    pid_t pid;
    int stdin_fd;
    bool active;
    bool exited;
    bool stopping;
    int32_t exit_code;
} IshProc;

static IshProc g_procs[ISH_PROC_MAX];
static uint32_t g_proc_gen = 1;
static os_unfair_lock g_proc_lock = OS_UNFAIR_LOCK_INIT;

static IshProc *proc_find_locked(int32_t handle) {
    if (handle <= 0) return NULL;
    uint32_t idx = (uint32_t)((handle - 1) & 63);
    if (idx >= ISH_PROC_MAX) return NULL;
    IshProc *p = &g_procs[idx];
    return (p->active && p->handle == handle) ? p : NULL;
}

uint32_t ish_proc_executable(const uint8_t *path, size_t len) {
    @autoreleasepool {
        if (!path || len == 0 || memchr(path, 0, len)) return 0u;
        NSString *s = desk_string(path, len);
        return engine_runs(s) ? 1u : 0u;
    }
}

static char **proc_env(NSString *proj_id, NSString *sock, NSString *prefs) {
    NSMutableDictionary<NSString *, NSString *> *env = [NSMutableDictionary dictionary];
    [NSProcessInfo.processInfo.environment enumerateKeysAndObjectsUsingBlock:^(NSString *k, NSString *v, BOOL *stop) {
        (void)stop;
        if ([k isEqualToString:@"ISOCAST_ENGINE"]) return;
        if (v.length == 0 && [k hasPrefix:@"ISOCAST_"]) return;
        env[k] = v;
    }];
    if (proj_id.length > 0) env[@"ISOCAST_PROJECTOR_ID"] = proj_id;
    else [env removeObjectForKey:@"ISOCAST_PROJECTOR_ID"];
    if (sock.length > 0) env[@"ISOCAST_SOCKET"] = sock;
    if (prefs.length > 0) env[@"ISOCAST_UI_PREFS"] = prefs;
    NSMutableArray<NSString *> *pairs = [NSMutableArray arrayWithCapacity:env.count];
    [env enumerateKeysAndObjectsUsingBlock:^(NSString *k, NSString *v, BOOL *stop) {
        (void)stop;
        [pairs addObject:[NSString stringWithFormat:@"%@=%@", k, v]];
    }];
    char **vars = calloc(pairs.count + 1, sizeof *vars);
    if (!vars) return NULL;
    for (NSUInteger i = 0; i < pairs.count; i++) {
        vars[i] = strdup(pairs[i].UTF8String ?: "");
    }
    return vars;
}

static void proc_free_vec(char **v) {
    if (!v) return;
    for (size_t i = 0; v[i]; i++) free(v[i]);
    free(v);
}

int32_t ish_proc_spawn(
    const uint8_t *exe, size_t exe_len,
    const uint8_t *args_nul, size_t args_len,
    const uint8_t *id, size_t id_len,
    const uint8_t *socket, size_t socket_len,
    const uint8_t *prefs, size_t prefs_len)
{
    @autoreleasepool {
        if (!exe || exe_len == 0 || memchr(exe, 0, exe_len)) return 0;
        if ((id_len > 0 && (!id || memchr(id, 0, id_len))) ||
            (socket_len > 0 && (!socket || memchr(socket, 0, socket_len))) ||
            (prefs_len > 0 && (!prefs || memchr(prefs, 0, prefs_len)))) return 0;

        char *exe_s = malloc(exe_len + 1u);
        if (!exe_s) return 0;
        memcpy(exe_s, exe, exe_len);
        exe_s[exe_len] = '\0';

        char *argv_buf[20];
        size_t argc = 0;
        argv_buf[argc++] = exe_s;
        if (args_nul && args_len > 0) {
            size_t pos = 0;
            while (pos < args_len && argc < 19) {
                size_t end = pos;
                while (end < args_len && args_nul[end] != 0) end++;
                size_t part = end - pos;
                char *arg = malloc(part + 1u);
                if (!arg) {
                    for (size_t j = 0; j < argc; j++) free(argv_buf[j]);
                    return 0;
                }
                if (part > 0) memcpy(arg, args_nul + pos, part);
                arg[part] = '\0';
                argv_buf[argc++] = arg;
                pos = (end < args_len) ? (end + 1u) : args_len;
            }
        }
        argv_buf[argc] = NULL;

        char **envp = proc_env(desk_string(id, id_len), desk_string(socket, socket_len), desk_string(prefs, prefs_len));
        if (!envp) {
            for (size_t j = 0; j < argc; j++) free(argv_buf[j]);
            return 0;
        }

        int pfd[2] = { -1, -1 };
        if (pipe(pfd) != 0) {
            proc_free_vec(envp);
            for (size_t j = 0; j < argc; j++) free(argv_buf[j]);
            return 0;
        }
        fcntl(pfd[0], F_SETFD, FD_CLOEXEC);
        fcntl(pfd[1], F_SETFD, FD_CLOEXEC);
        fcntl(pfd[1], F_SETNOSIGPIPE, 1);
        fcntl(pfd[1], F_SETFL, fcntl(pfd[1], F_GETFL) | O_NONBLOCK);

        posix_spawnattr_t attr;
        posix_spawn_file_actions_t files;
        if (posix_spawnattr_init(&attr) != 0) {
            close(pfd[0]); close(pfd[1]);
            proc_free_vec(envp);
            for (size_t j = 0; j < argc; j++) free(argv_buf[j]);
            return 0;
        }
        if (posix_spawn_file_actions_init(&files) != 0) {
            posix_spawnattr_destroy(&attr);
            close(pfd[0]); close(pfd[1]);
            proc_free_vec(envp);
            for (size_t j = 0; j < argc; j++) free(argv_buf[j]);
            return 0;
        }
        sigset_t none, all;
        sigemptyset(&none);
        sigfillset(&all);
        posix_spawnattr_setsigmask(&attr, &none);
        posix_spawnattr_setsigdefault(&attr, &all);
        posix_spawnattr_setflags(&attr, POSIX_SPAWN_CLOEXEC_DEFAULT | POSIX_SPAWN_SETSIGMASK | POSIX_SPAWN_SETSIGDEF);
        posix_spawn_file_actions_adddup2(&files, pfd[0], 0);
        posix_spawn_file_actions_addopen(&files, 1, "/dev/null", O_WRONLY, 0);
        posix_spawn_file_actions_addinherit_np(&files, 2);

        pid_t pid = 0;
        int rc = posix_spawn(&pid, exe_s, &files, &attr, argv_buf, envp);
        posix_spawn_file_actions_destroy(&files);
        posix_spawnattr_destroy(&attr);
        close(pfd[0]);
        proc_free_vec(envp);
        for (size_t j = 0; j < argc; j++) free(argv_buf[j]);
        if (rc != 0 || pid <= 0) {
            close(pfd[1]);
            return 0;
        }

        int32_t handle = 0;
        os_unfair_lock_lock(&g_proc_lock);
        for (uint32_t i = 0; i < ISH_PROC_MAX; i++) {
            if (!g_procs[i].active) {
                uint32_t gen = g_proc_gen++;
                if (gen == 0 || gen >= 0x1000000u) { gen = 1; g_proc_gen = 2; }
                handle = (int32_t)((gen << 6) | i) + 1;
                g_procs[i] = (IshProc){
                    .handle = handle,
                    .pid = pid,
                    .stdin_fd = pfd[1],
                    .active = true,
                    .exited = false,
                    .stopping = false,
                    .exit_code = 0,
                };
                break;
            }
        }
        os_unfair_lock_unlock(&g_proc_lock);
        if (handle == 0) {
            close(pfd[1]);
            kill(pid, SIGKILL);
            int st = 0;
            while (waitpid(pid, &st, 0) < 0 && errno == EINTR) {}
            return 0;
        }

        dispatch_async(dispatch_get_global_queue(QOS_CLASS_UTILITY, 0), ^{
            int st = 0;
            while (waitpid(pid, &st, 0) < 0 && errno == EINTR) {}
            int32_t code = WIFEXITED(st) ? (int32_t)WEXITSTATUS(st)
                         : (WIFSIGNALED(st) ? (int32_t)(128 + WTERMSIG(st)) : 1);
            bool notify = false;
            int fd_to_close = -1;
            os_unfair_lock_lock(&g_proc_lock);
            IshProc *p = proc_find_locked(handle);
            if (p) {
                fd_to_close = p->stdin_fd;
                p->stdin_fd = -1;
                p->exited = true;
                p->exit_code = code;
                if (p->stopping) {
                    p->active = false;
                } else {
                    notify = true;
                }
            }
            os_unfair_lock_unlock(&g_proc_lock);
            if (fd_to_close >= 0) close(fd_to_close);
            if (notify) {
                @autoreleasepool {
                    desk_say([NSString stringWithFormat:@"projector-exit %d %d", handle, code]);
                }
            }
        });
        return handle;
    }
}

uint32_t ish_proc_write(int32_t handle, const uint8_t *data, size_t len) {
    if (handle <= 0 || (!data && len > 0)) return 0u;
    if (len == 0) return 1u;
    os_unfair_lock_lock(&g_proc_lock);
    IshProc *p = proc_find_locked(handle);
    int fd = (p && !p->exited && !p->stopping) ? p->stdin_fd : -1;
    size_t at = 0;
    bool ok = (fd >= 0);
    while (ok && at < len) {
        ssize_t n = write(fd, data + at, len - at);
        if (n > 0) {
            at += (size_t)n;
        } else if (n < 0 && errno == EINTR) {
            continue;
        } else {
            ok = false;
        }
    }
    os_unfair_lock_unlock(&g_proc_lock);
    return ok ? 1u : 0u;
}

int32_t ish_proc_poll_exit(int32_t handle) {
    if (handle <= 0) return -1;
    int32_t result = -1;
    os_unfair_lock_lock(&g_proc_lock);
    IshProc *p = proc_find_locked(handle);
    if (p && p->exited) {
        result = p->exit_code;
        p->active = false;
    }
    os_unfair_lock_unlock(&g_proc_lock);
    return result;
}

void ish_proc_stop(int32_t handle) {
    if (handle <= 0) return;
    int fd = -1;
    pid_t pid = 0;
    bool already_exited = false;
    os_unfair_lock_lock(&g_proc_lock);
    IshProc *p = proc_find_locked(handle);
    if (p) {
        fd = p->stdin_fd;
        p->stdin_fd = -1;
        p->stopping = true;
        pid = p->pid;
        already_exited = p->exited;
        if (already_exited) p->active = false;
    }
    os_unfair_lock_unlock(&g_proc_lock);
    if (fd >= 0) close(fd);
    if (pid > 0 && !already_exited) {
        dispatch_async(dispatch_get_global_queue(QOS_CLASS_UTILITY, 0), ^{
            for (int step = 0; step < 80; step++) {
                bool gone = false;
                os_unfair_lock_lock(&g_proc_lock);
                IshProc *q = proc_find_locked(handle);
                gone = (!q || q->exited);
                os_unfair_lock_unlock(&g_proc_lock);
                if (gone) return;
                usleep(25000);
            }
            bool kill_now = false;
            os_unfair_lock_lock(&g_proc_lock);
            IshProc *q = proc_find_locked(handle);
            kill_now = (q && !q->exited && q->pid == pid);
            os_unfair_lock_unlock(&g_proc_lock);
            if (kill_now) kill(pid, SIGKILL);
        });
    }
}

void ish_proc_stop_all(void) {
    int fds[ISH_PROC_MAX];
    size_t nfds = 0;
    os_unfair_lock_lock(&g_proc_lock);
    for (uint32_t i = 0; i < ISH_PROC_MAX; i++) {
        if (!g_procs[i].active) continue;
        g_procs[i].stopping = true;
        if (g_procs[i].stdin_fd >= 0) {
            fds[nfds++] = g_procs[i].stdin_fd;
            g_procs[i].stdin_fd = -1;
        }
        if (g_procs[i].exited) g_procs[i].active = false;
    }
    os_unfair_lock_unlock(&g_proc_lock);
    for (size_t i = 0; i < nfds; i++) close(fds[i]);

    for (int step = 0; step < 80; step++) {
        bool any = false;
        os_unfair_lock_lock(&g_proc_lock);
        for (uint32_t i = 0; i < ISH_PROC_MAX; i++) {
            if (g_procs[i].active && !g_procs[i].exited) { any = true; break; }
        }
        os_unfair_lock_unlock(&g_proc_lock);
        if (!any) return;
        usleep(25000);
    }

    os_unfair_lock_lock(&g_proc_lock);
    for (uint32_t i = 0; i < ISH_PROC_MAX; i++) {
        if (g_procs[i].active && !g_procs[i].exited && g_procs[i].pid > 0) {
            kill(g_procs[i].pid, SIGKILL);
        }
    }
    os_unfair_lock_unlock(&g_proc_lock);
}

int32_t ish_desktop_tz_offset(int64_t unix_sec) {
    time_t t = (time_t)unix_sec;
    struct tm lt;
    if (!localtime_r(&t, &lt)) return 0;
    return (int32_t)lt.tm_gmtoff;
}
