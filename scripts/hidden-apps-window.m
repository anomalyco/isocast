// The app scripts/hidden-apps-proof.py hides: a magenta window on each display
// for every file it is asked to open. File has the Open and Save dialogs for
// --by-hand. The script builds it; nothing of it is kept.
#import <Cocoa/Cocoa.h>

@interface Delegate : NSObject <NSApplicationDelegate>
@property NSMutableArray<NSWindow *> *windows;
@end

@implementation Delegate
- (void)application:(NSApplication *)app openURLs:(NSArray<NSURL *> *)files {
    CGFloat step = 30 * (self.windows.count / NSScreen.screens.count);
    for (NSUInteger i = 0; i < files.count; i++, step += 30) {
        for (NSScreen *screen in NSScreen.screens) {
            NSRect on = screen.frame;
            NSRect at = NSMakeRect(on.origin.x + on.size.width * .3 + step, on.origin.y + on.size.height * .3 - step,
                                   on.size.width * .4, on.size.height * .4);
            NSWindow *window =
                [[NSWindow alloc] initWithContentRect:at
                                            styleMask:NSWindowStyleMaskTitled | NSWindowStyleMaskClosable
                                              backing:NSBackingStoreBuffered
                                                defer:NO];
            window.releasedWhenClosed = NO;
            window.restorable = NO;
            window.title = @"Isocast test window";
            window.backgroundColor = [NSColor colorWithSRGBRed:1 green:0 blue:1 alpha:1];
            [window orderFrontRegardless];
            [self.windows addObject:window];
        }
    }
}

- (void)openFile:(id)sender {
    [[NSOpenPanel openPanel] beginWithCompletionHandler:^(NSModalResponse answer){}];
}

- (void)saveFile:(id)sender {
    NSWindow *window = NSApp.keyWindow ?: self.windows.lastObject;
    if (window) {
        [[NSSavePanel savePanel] beginSheetModalForWindow:window completionHandler:^(NSModalResponse answer){}];
    }
}
@end

int main(void) {
    @autoreleasepool {
        [NSUserDefaults.standardUserDefaults registerDefaults:@{@"ApplePersistenceIgnoreState" : @YES}];
        NSApplication *app = NSApplication.sharedApplication;
        Delegate *delegate = [Delegate new];
        delegate.windows = [NSMutableArray new];
        app.delegate = delegate;
        NSMenu *menus = [NSMenu new], *own = [NSMenu new], *file = [[NSMenu alloc] initWithTitle:@"File"];
        [own addItemWithTitle:@"Quit" action:@selector(terminate:) keyEquivalent:@"q"];
        [file addItemWithTitle:@"Open…" action:@selector(openFile:) keyEquivalent:@"o"];
        [file addItemWithTitle:@"Save…" action:@selector(saveFile:) keyEquivalent:@"s"];
        [menus addItemWithTitle:@"" action:nil keyEquivalent:@""].submenu = own;
        [menus addItemWithTitle:@"File" action:nil keyEquivalent:@""].submenu = file;
        app.mainMenu = menus;
        [app setActivationPolicy:NSApplicationActivationPolicyRegular];
        [app run];
    }
}
