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
#include <unistd.h>

enum { LOOK_EDIT = 1, LOOK_LOCKED = 2, LOOK_BUSY = 4 };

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
        BOOL gone = NO;
        why = engine_run(program, app, log, path, &gone);
        // One on its way out can hold its lock a moment longer than its socket.
        if (gone && why) { usleep(300000); why = engine_run(program, app, log, path, &gone); }
    }
    close(guard);
    return why ? [NSString stringWithFormat:@"%@. Its log is %@", why, log.stringByAbbreviatingWithTildeInPath] : nil;
}

// What the engine inside this app says it is. It's given a socket that can't exist,
// so one too old to know the question can't start, and five seconds to answer.
static void engine_identity(void) {
    NSString *app = nil, *program = engine_find(&app);
    if (!app || !engine_runs(program)) return;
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
    if (![task launchAndReturnError:nil]) return;
    if (dispatch_semaphore_wait(done, dispatch_time(DISPATCH_TIME_NOW, 5 * NSEC_PER_SEC)) != 0) { kill(task.processIdentifier, SIGKILL); return; }
    NSData *said = [out.fileHandleForReading readDataUpToLength:4096 error:nil];
    id json = said.length > 0 ? [NSJSONSerialization JSONObjectWithData:said options:0 error:nil] : nil;
    NSData *line = [json isKindOfClass:NSDictionary.class] ? [NSJSONSerialization dataWithJSONObject:json options:0 error:nil] : nil;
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
    NSString *what = item.representedObject;
    BOOL on = NO;
    if ([what isEqual:@"menu edit"]) on = (g_look & LOOK_EDIT) != 0;
    else if ([what isEqual:@"menu lock"]) on = (g_look & LOOK_LOCKED) != 0;
    else if ([what hasPrefix:@"layout "]) on = [what substringFromIndex:7].integerValue == (NSInteger)g_layout;
    item.state = on ? NSControlStateValueOn : NSControlStateValueOff;
    return !([what isEqual:@"menu edit"] && (g_look & LOOK_LOCKED));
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

static NSMenu *menu_view(NSArray<NSString *> *layouts) {
    NSMenu *menu = [[NSMenu alloc] initWithTitle:@"View"];
    menu_say(menu, @"Command Palette", @"menu palette", @"k", NSEventModifierFlagCommand);
    [menu addItem:NSMenuItem.separatorItem];
    for (NSUInteger i = 0; i < layouts.count && i < 9; i++)
        menu_say(menu, layouts[i], [NSString stringWithFormat:@"layout %lu", (unsigned long)i], [NSString stringWithFormat:@"%lu", (unsigned long)i + 1], NSEventModifierFlagControl);
    [menu addItem:NSMenuItem.separatorItem];
    menu_say(menu, @"Edit Layout", @"menu edit", @"e", NSEventModifierFlagCommand);
    menu_say(menu, @"Lock Layout", @"menu lock", @"", 0);
    menu_say(menu, @"Toggle Daylight", @"menu daylight", @"", 0);
    [menu addItem:NSMenuItem.separatorItem];
    [menu addItemWithTitle:@"Enter Full Screen" action:@selector(toggleFullScreen:) keyEquivalent:@"f"].keyEquivalentModifierMask = NSEventModifierFlagCommand | NSEventModifierFlagControl;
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
}

void ish_desktop_close(void) {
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
        tops[0].submenu = menu_app();
        for (NSMenuItem *top in tops) {
            if ([top.submenu.title isEqualToString:@"View"]) { g_view = top; top.submenu = menu_view(layouts); }
            else if ([top.submenu.title isEqualToString:@"Window"]) {
                [top.submenu addItem:NSMenuItem.separatorItem];
                [top.submenu addItemWithTitle:@"Bring All to Front" action:@selector(arrangeInFront:) keyEquivalent:@""];
            }
        }
        g_delegate = [IshDelegate new];
        g_delegate.next = NSApp.delegate;
        NSApp.delegate = g_delegate;
    }
}

// `flags`: 1 the layout is being edited, 2 it's locked, 4 recording or live.
void ish_desktop_look(uint32_t flags, uint32_t layout) {
    g_look = flags;
    g_layout = layout;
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
