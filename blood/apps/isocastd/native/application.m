// A LaunchServices-launched engine must claim its own registration before
// the first WebKit helper calls sharedApplication. Keep direct runs headless.
#import <AppKit/NSApplication.h>
#include <dlfcn.h>
#include <pthread.h>
#include <signal.h>
#include <unistd.h>

extern void iso_lift_nonui_task_role(void);

@interface IsoEngineDelegate : NSObject <NSApplicationDelegate>
@end

@implementation IsoEngineDelegate
// Accept the quit Apple event without letting AppKit exit or enter a modal
// termination loop: this same thread has to service the shutdown request.
- (void)quit:(NSAppleEventDescriptor *)event reply:(NSAppleEventDescriptor *)reply {
    (void)event;
    (void)reply;
    raise(SIGTERM);
}
- (NSApplicationTerminateReply)applicationShouldTerminate:(NSApplication *)sender {
    (void)sender;
    raise(SIGTERM);
    return NSTerminateCancel;
}
@end

static NSApplication *app;
static IsoEngineDelegate *delegate; // NSApplication's delegate is weak.

// Called once on the serving path after iso_signals installs SIGTERM,
// before any child processes or the hotkey wake worker are started.
void iso_app_checkin(void) {
    if (getppid() != 1 || !pthread_main_np()) return;
    @autoreleasepool {
        NSBundle *bundle = NSBundle.mainBundle;
        if (![bundle.bundleURL.pathExtension isEqualToString:@"app"] ||
            ![[bundle objectForInfoDictionaryKey:@"LSBackgroundOnly"] boolValue]) return;
        if (!dlopen("/System/Library/Frameworks/AppKit.framework/AppKit", RTLD_LAZY | RTLD_LOCAL)) return;
        app = [NSClassFromString(@"NSApplication") sharedApplication];
        [app setActivationPolicy:NSApplicationActivationPolicyProhibited];
        delegate = [IsoEngineDelegate new];
        app.delegate = delegate;
        [app finishLaunching];
        iso_lift_nonui_task_role(); // finishLaunching can restore TASK_NONUI_APPLICATION.
        [NSAppleEventManager.sharedAppleEventManager setEventHandler:delegate
            andSelector:@selector(quit:reply:) forEventClass:kCoreEventClass andEventID:kAEQuitApplication];
    }
}

bool iso_app_active(void) { return app != nil; }

// The control reactor owns the main thread. Drain without blocking it.
void iso_app_pump(void) {
    for (int i = 0; i < 64; ++i) {
        NSEvent *event = [app nextEventMatchingMask:NSEventMaskAny untilDate:NSDate.distantPast
                                            inMode:NSDefaultRunLoopMode dequeue:YES];
        if (!event) break;
        [app sendEvent:event];
    }
}