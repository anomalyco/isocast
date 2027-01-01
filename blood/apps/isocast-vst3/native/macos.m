#import <AppKit/AppKit.h>
#include "bridge.h"
#include <dlfcn.h>
#include <errno.h>
#include <fcntl.h>
#include <poll.h>
#include <signal.h>
#include <sys/socket.h>
#include <sys/stat.h>
#include <sys/un.h>
#include <unistd.h>

static int control = -1, audio = -1;
static _Atomic bool orphaned;
static bool launched;
static CFFileDescriptorRef descriptor;
static CFRunLoopSourceRef source, wake;
// A turn spans the plugin ABI calls made from Blood, including initialization.
static NSAutoreleasePool *turn;

bool main_thread(void) { return pthread_main_np() != 0; }
void wake_main(void) {
    // Created before starting any threads, retained for the process lifetime
    // because third-party threads can outlive component termination.
    CFRunLoopSourceSignal(wake);
    CFRunLoopWakeUp(CFRunLoopGetMain());
}

int32_t v3_stdin(uint8_t *data, size_t n) {
    ssize_t count;
    do { count = read(STDIN_FILENO, data, n); } while (count < 0 && errno == EINTR);
    return (int32_t)count;
}
static void *watch_parent(void *arg) {
    (void)arg;
    pthread_setname_np("vst3-watchdog");
    uint8_t discard[1024];
    while (v3_stdin(discard, sizeof discard) > 0) {}
    orphaned = true;
    wake_main();
    // Even a plugin wedged in initialization or teardown must not survive
    // the parent indefinitely.
    sleep(2);
    _exit(0);
}
static void perform(void *ctx) {
    (void)ctx;
    if (!launched) return;
    NSEvent *event = [NSEvent otherEventWithType:NSEventTypeApplicationDefined location:NSZeroPoint
        modifierFlags:0 timestamp:0 windowNumber:0 context:nil subtype:0 data1:0 data2:0];
    if (event) [NSApp postEvent:event atStart:YES];
}
static void ready(CFFileDescriptorRef fd, CFOptionFlags flags, void *ctx) {
    (void)fd; (void)flags;
    perform(ctx);
}
bool v3_watch(void) {
    signal(SIGPIPE, SIG_IGN);
    turn = [[NSAutoreleasePool alloc] init];
    CFRunLoopSourceContext context = { .perform = perform };
    wake = CFRunLoopSourceCreate(NULL, 0, &context);
    if (!wake) return false;
    CFRunLoopAddSource(CFRunLoopGetMain(), wake, kCFRunLoopDefaultMode);
    pthread_t thread;
    if (pthread_create(&thread, NULL, watch_parent, NULL)) return false;
    pthread_detach(thread);
    descriptor = CFFileDescriptorCreate(NULL, control, false, ready, NULL);
    if (!descriptor) return false;
    source = CFFileDescriptorCreateRunLoopSource(NULL, descriptor, 0);
    if (!source) return false;
    CFRunLoopAddSource(CFRunLoopGetMain(), source, kCFRunLoopDefaultMode);
    return true;
}
bool v3_pump(uint32_t ms) {
    [turn drain];
    turn = [[NSAutoreleasePool alloc] init];
    @autoreleasepool {
        if (orphaned) return false;
        CFFileDescriptorEnableCallBacks(descriptor, kCFFileDescriptorReadCallBack);
        if (launched) {
            NSDate *until = [NSDate dateWithTimeIntervalSinceNow:ms / 1000.0];
            NSEvent *event = [NSApp nextEventMatchingMask:NSEventMaskAny untilDate:until
                inMode:NSDefaultRunLoopMode dequeue:YES];
            if (event) [NSApp sendEvent:event];
            [NSApp updateWindows];
        } else {
            CFRunLoopRunInMode(kCFRunLoopDefaultMode, ms / 1000.0, true);
        }
        return !orphaned;
    }
}
static bool send_bytes(int fd, const uint8_t *data, size_t n) {
    while (n) {
        ssize_t count = send(fd, data, n, 0);
        if (count < 0 && errno == EINTR) continue;
        if (count <= 0) return false;
        data += count;
        n -= count;
    }
    return true;
}
bool v3_connect(uint8_t role, const uint8_t *path, size_t n, const uint8_t *hello, size_t len) {
    struct sockaddr_un addr = { .sun_family = AF_UNIX, .sun_len = sizeof addr };
    if (!n || n >= sizeof addr.sun_path || memchr(path, 0, n)) return false;
    memcpy(addr.sun_path, path, n);
    int fd = socket(AF_UNIX, SOCK_STREAM, 0);
    if (fd < 0) return false;
    int one = 1, err;
    socklen_t size = sizeof err;
    struct timeval timeout = {.tv_sec = 10};
    if (fcntl(fd, F_SETFD, FD_CLOEXEC) || fcntl(fd, F_SETFL, O_NONBLOCK) ||
        setsockopt(fd, SOL_SOCKET, SO_NOSIGPIPE, &one, sizeof one)) goto fail;
    if (connect(fd, (struct sockaddr *)&addr, sizeof addr)) {
        if (errno != EINPROGRESS) goto fail;
        struct pollfd wait = { .fd = fd, .events = POLLOUT };
        if (poll(&wait, 1, 10000) <= 0 || getsockopt(fd, SOL_SOCKET, SO_ERROR, &err, &size) || err) goto fail;
    }
    if (fcntl(fd, F_SETFL, 0) || setsockopt(fd, SOL_SOCKET, SO_SNDTIMEO, &timeout, sizeof timeout) ||
        !send_bytes(fd, hello, len)) goto fail;
    timeout.tv_sec = 0;
    if (setsockopt(fd, SOL_SOCKET, SO_SNDTIMEO, &timeout, sizeof timeout)) goto fail;
    if (role == 1) control = fd;
    else audio = fd;
    return true;
fail:
    close(fd);
    return false;
}
int32_t v3_read(uint8_t *data, size_t n) {
    ssize_t count;
    do { count = recv(control, data, n, MSG_DONTWAIT); } while (count < 0 && errno == EINTR);
    if (count < 0 && (errno == EWOULDBLOCK || errno == EAGAIN)) return 0;
    return count > 0 ? (int32_t)count : -1;
}
bool v3_write(const uint8_t *data, size_t n) { return send_bytes(control, data, n); }
bool v3_audio_write(const uint8_t *data, size_t n) { return send_bytes(audio, data, n); }
bool v3_audio_read(uint8_t *data, size_t n) {
    while (n) {
        ssize_t count = recv(audio, data, n, 0);
        if (count < 0 && errno == EINTR) continue;
        if (count <= 0) return false;
        data += count;
        n -= count;
    }
    return true;
}
void v3_stop(void) { if (audio >= 0) shutdown(audio, SHUT_RDWR); }
void v3_close(void) {
    @autoreleasepool {
        if (descriptor) { CFFileDescriptorInvalidate(descriptor); CFRelease(descriptor); }
        if (source) CFRelease(source);
        if (audio >= 0) close(audio);
        if (control >= 0) close(control);
        shutdown_plugin();
    }
    [turn drain];
}

static CFBundleRef bundle;
static bool (*leave)(void);
void *module_open(const uint8_t *data, size_t n) {
    char path[PATH_MAX], root[PATH_MAX], binary[PATH_MAX];
    struct stat st;
    if (!n || n >= sizeof path || memchr(data, 0, n)) {
        problem("invalid VST3 bundle path");
        return NULL;
    }
    memcpy(path, data, n);
    path[n] = 0;
    if (!realpath(path, root)) { problem("VST3 bundle %s: %s", path, strerror(errno)); return NULL; }
    const char *stem = strrchr(root, '/') + 1, *ext = strrchr(stem, '.');
    if (!ext || ext == stem || strcasecmp(ext, ".vst3")) { problem("expected a .vst3 bundle"); return NULL; }
    if (stat(root, &st) || !S_ISDIR(st.st_mode)) { problem("macOS VST3 bundles must be directories"); return NULL; }
    CFURLRef url = CFURLCreateFromFileSystemRepresentation(NULL, (const UInt8 *)root, strlen(root), true);
    if (url) { bundle = CFBundleCreate(NULL, url); CFRelease(url); }
    if (!bundle) { problem("cannot create VST3 CFBundle"); return NULL; }
    CFURLRef exe = CFBundleCopyExecutableURL(bundle);
    if (exe) {
        bool ok = CFURLGetFileSystemRepresentation(exe, true, (UInt8 *)path, sizeof path);
        CFRelease(exe);
        if (!ok) { problem("invalid VST3 executable URL"); return NULL; }
    } else if (snprintf(path, sizeof path, "%s/Contents/MacOS/%.*s", root, (int)(ext - stem), stem) >= (int)sizeof path) {
        problem("invalid VST3 executable path");
        return NULL;
    }
    if (!realpath(path, binary) || stat(binary, &st) || !S_ISREG(st.st_mode)) {
        problem("VST3 executable %s is not a file", path);
        return NULL;
    }
    size_t len = strlen(root);
    if (strncmp(binary, root, len) || binary[len] != '/') {
        problem("VST3 executable escapes its bundle: %s", binary);
        return NULL;
    }
    // Keep the image mapped through process exit: plugins can register
    // Objective-C classes and thread-local destructors.
    void *handle = dlopen(binary, RTLD_LAZY | RTLD_LOCAL);
    if (!handle) { problem("loading %s: %s", binary, dlerror()); return NULL; }
    void *(*factory)(void) = dlsym(handle, "GetPluginFactory");
    if (!factory) { problem("missing VST3 GetPluginFactory export"); return NULL; }
    bool (*enter)(CFBundleRef) = dlsym(handle, "bundleEntry");
    if (enter && !enter(bundle)) { problem("VST3 bundleEntry failed"); return NULL; }
    leave = dlsym(handle, "bundleExit");
    void *result = factory();
    if (!result) problem("GetPluginFactory returned null");
    return result;
}
void module_close(void) {
    if (leave) leave();
    if (bundle) CFRelease(bundle);
}

// Cocoa points and VST3 ViewRect coordinates agree, including on Retina.
// The frame may outlive its window if the plugin retains it.
typedef struct {
    Object object;
    void *view;
    int32_t width, height;
    bool attached, resizing, resizable, close;
} Frame;
static Frame *current;
static NSWindow *window;
static bool dimensions(ViewRect r, int32_t *w, int32_t *h) {
    int64_t width = (int64_t)r.right - r.left, height = (int64_t)r.bottom - r.top;
    if (width < 1 || width > 8192 || height < 1 || height > 8192) return false;
    *w = (int32_t)width;
    *h = (int32_t)height;
    return true;
}
static Result resize(void *p, void *view, ViewRect *r) {
    Frame *f = p;
    if (!main_thread() || !r) return INVALID;
    if (f != current || f->resizing) return REFUSED;
    if (view != f->view || !dimensions(*r, &f->width, &f->height)) return INVALID;
    f->resizing = true;
    [window setContentSize:NSMakeSize(f->width, f->height)];
    Result result = VT(PlugView,view)->on_size(view, r);
    f->resizing = false;
    return result;
}
@interface IsoVstDelegate : NSObject <NSWindowDelegate>
@end
@implementation IsoVstDelegate
- (BOOL)windowShouldClose:(NSWindow *)sender {
    if (current && sender == window) current->close = true;
    return NO;
}
- (NSSize)windowWillResize:(NSWindow *)sender toSize:(NSSize)size {
    Frame *f = current;
    if (!f || f->resizing || !f->resizable) return size;
    NSRect content = [sender contentRectForFrameRect:NSMakeRect(0, 0, size.width, size.height)];
    ViewRect r = {0, 0, (int32_t)round(content.size.width), (int32_t)round(content.size.height)};
    ViewRect proposed = r;
    int32_t w, h;
    if (VT(PlugView,f->view)->constrain(f->view, &r) || !dimensions(r, &w, &h)) {
        if (!dimensions(proposed, &w, &h)) { w = f->width; h = f->height; }
    }
    content.size = NSMakeSize(w, h);
    return [sender frameRectForContentRect:content].size;
}
- (void)windowDidResize:(NSNotification *)note {
    Frame *f = current;
    if (!f || f->resizing || note.object != window) return;
    NSSize size = window.contentView.bounds.size;
    ViewRect r = {0, 0, (int32_t)round(size.width), (int32_t)round(size.height)};
    if ((f->width == r.right && f->height == r.bottom) || !dimensions(r, &f->width, &f->height)) return;
    f->resizing = true;
    VT(PlugView,f->view)->on_size(f->view, &r);
    f->resizing = false;
}
@end
static IsoVstDelegate *delegate;

bool v3_close_requested(void) { return current && current->close; }
void v3_close_editor(void) {
    @autoreleasepool {
        Frame *f = current;
        if (!f) return;
        window.delegate = nil;
        if (f->attached) VT(PlugView,f->view)->remove(f->view);
        VT(PlugView,f->view)->frame(f->view, NULL);
        current = NULL;
        drop(f->view);
        drop(f);
        [window close];
        [window release];
        [delegate release];
        window = nil;
        delegate = nil;
    }
}
static bool attach(const uint8_t *title, size_t len) {
    static const PlugFrame vt = { UNKNOWN, resize };
    if (!has_controller()) return problem("this VST3 plugin does not provide a native editor window");
    if (!launched) {
        [NSApplication sharedApplication];
        [NSApp setActivationPolicy:NSApplicationActivationPolicyAccessory];
        [NSApp finishLaunching];
        launched = true;
    }
    void *view = editor_view();
    if (!view) return problem("this VST3 plugin does not provide a native editor window");
    if (VT(PlugView,view)->supported(view, "NSView")) {
        drop(view);
        return problem("the VST3 editor does not support this window system");
    }
    Frame *f = calloc(1, sizeof *f);
    if (!f) { drop(view); return problem("cannot allocate VST3 editor"); }
    current = f;
    f->object = (Object)OBJECT(vt, IPlugFrame);
    f->object.destroy = free;
    f->view = view;
    f->width = 640;
    f->height = 480;
    f->resizable = VT(PlugView,view)->resizable(view) == OK;
    Result code = VT(PlugView,view)->frame(view, f);
    if (code) return problem("VST3 editor.setFrame failed (%d)", code);
    ViewRect r = {0};
    if (!VT(PlugView,view)->size(view, &r)) dimensions(r, &f->width, &f->height);
    NSWindowStyleMask style = NSWindowStyleMaskTitled | NSWindowStyleMaskClosable | NSWindowStyleMaskMiniaturizable;
    if (f->resizable) style |= NSWindowStyleMaskResizable;
    window = [[NSWindow alloc] initWithContentRect:NSMakeRect(0, 0, f->width, f->height)
        styleMask:style backing:NSBackingStoreBuffered defer:NO];
    window.releasedWhenClosed = NO;
    window.title = [[[NSString alloc] initWithBytes:title length:len encoding:NSUTF8StringEncoding] autorelease] ?: @"";
    [window center];
    delegate = [IsoVstDelegate new];
    window.delegate = delegate;
    if (!window.contentView) return problem("missing NSWindow content view");
    code = VT(PlugView,view)->attach(view, (void *)window.contentView, "NSView");
    if (code) return problem("VST3 editor.attached failed (%d)", code);
    f->attached = true;
    return true;
}
bool v3_open_editor(const uint8_t *title, size_t len, int32_t *size, size_t n) {
    @autoreleasepool {
        if (n != 2) return false;
        if (!current && !attach(title, len)) { v3_close_editor(); return false; }
        [window makeKeyAndOrderFront:nil];
        // The foreground app does not yield activation to this helper.
#pragma clang diagnostic push
#pragma clang diagnostic ignored "-Wdeprecated-declarations"
        [NSApp activateIgnoringOtherApps:YES];
#pragma clang diagnostic pop
        size[0] = current->width;
        size[1] = current->height;
        return true;
    }
}
