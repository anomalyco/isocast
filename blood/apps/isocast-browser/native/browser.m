#import "browser.h"
#import <Network/Network.h>
#include <errno.h>
#include <stdlib.h>
#include <signal.h>
#include <unistd.h>

// Embed the page tap in the executable, never resolve scripts relative to cwd.
// Apple Clang supports #embed in C11 mode as a C23 extension.
#pragma clang diagnostic push
#pragma clang diagnostic ignored "-Wc23-extensions"
static const unsigned char audioJS[] = {
#embed "audio.js"
};
#pragma clang diagnostic pop

// A virtual viewport is visible to its page even when it is outside every
// physical display. WebKit otherwise parks requestAnimationFrame indefinitely.
@interface CaptureWindow : NSWindow
@end
@implementation CaptureWindow
- (NSWindowOcclusionState)occlusionState { return NSWindowOcclusionStateVisible; }
- (BOOL)canBecomeKeyWindow { return NO; }
- (BOOL)canBecomeMainWindow { return NO; }
@end

static BOOL networkURL(NSURL *url) {
    NSString *scheme = url.scheme.lowercaseString;
    return url.host.length && ([scheme isEqual:@"http"] || [scheme isEqual:@"https"]);
}

static BOOL sameOrigin(NSURL *a, NSURL *b) {
    return [a.scheme.lowercaseString isEqual:b.scheme.lowercaseString] &&
           [a.host.lowercaseString isEqual:b.host.lowercaseString] &&
           (a.port == b.port || [a.port isEqual:b.port]);
}

static BOOL entryURL(NSURL *url, NSURL *entry) {
    if (!sameOrigin(url, entry)) return NO;
    NSURLComponents *a = [NSURLComponents componentsWithURL:url resolvingAgainstBaseURL:NO];
    NSURLComponents *b = [NSURLComponents componentsWithURL:entry resolvingAgainstBaseURL:NO];
    return [a.percentEncodedPath isEqual:b.percentEncodedPath] &&
           (a.percentEncodedQuery == b.percentEncodedQuery || [a.percentEncodedQuery isEqual:b.percentEncodedQuery]);
}

static NSString *script(BOOL audio) {
    NSBundle *bundle = [NSBundle bundleForClass:WKWebView.class];
    NSInteger version = [[bundle objectForInfoDictionaryKey:@"CFBundleShortVersionString"] integerValue];
    NSString *tap = [[NSString alloc] initWithBytes:audioJS length:sizeof(audioJS) encoding:NSUTF8StringEncoding];
    return [NSString stringWithFormat:
        @"window.__isocastAppleWebKit=true;window.__isocastAppleWebKitVersion=%ld;\n%@\n%@",
        (long)version, audio ? @"if(window===top)window.webkit.messageHandlers.isocastAudio.postMessage('48000:');" : @"", tap];
}

@interface Browser : NSObject <WKNavigationDelegate, WKUIDelegate, WKScriptMessageHandler>
- (BOOL)configure:(NSString *)location root:(NSString *)root file:(BOOL)file css:(NSString *)css audio:(BOOL)audio own:(BOOL)own plugin:(BOOL)plugin noNetwork:(BOOL)noNetwork;
- (void)startWidth:(uint32_t)w height:(uint32_t)h fps:(uint32_t)fps;
- (void)control:(uint32_t)op width:(uint32_t)w height:(uint32_t)h;
- (void)stop;
@end

static Records *out;
static Browser *browser;
static dispatch_source_t input, term;
static BOOL readable, ended;

void endInput(void) {
    ended = YES;
    CFRunLoopStop(CFRunLoopGetMain());
}

@implementation Browser {
    LocalFiles *_files;
    NSURL *_entry;
    WKWebViewConfiguration *_config;
    WKWebView *_web;
    CaptureWindow *_window;
    dispatch_source_t _clock;
    id _activity;
    NSString *_ruleDir;
    BOOL _audio, _own, _plugin, _noNetwork, _paused, _loaded, _busy, _dirty;
    uint32_t _w, _h, _fps, _rate;
    uint64_t _generation, _lastBeat, _started, _paintUntil, _loadingSince;
    uint64_t _epoch, _messages, _bytes;
}

static WKContentRuleList *compileOfflineRules(NSString **dirOut) {
    NSString *tmpl = [NSTemporaryDirectory() stringByAppendingPathComponent:@"isocast-br-rules-XXXXXX"];
    const char *raw = tmpl.fileSystemRepresentation;
    if (!raw || strlen(raw) >= PATH_MAX) return nil;
    char buf[PATH_MAX];
    memcpy(buf, raw, strlen(raw) + 1);
    if (!mkdtemp(buf)) return nil;
    NSString *dir = [NSFileManager.defaultManager stringWithFileSystemRepresentation:buf length:strlen(buf)];
    if (!dir) return nil;
    WKContentRuleListStore *store = [WKContentRuleListStore storeWithURL:[NSURL fileURLWithPath:dir isDirectory:YES]];
    if (!store) { [NSFileManager.defaultManager removeItemAtPath:dir error:nil]; return nil; }
    NSString *rules = @"["
        "{\"trigger\":{\"url-filter\":\".*\"},\"action\":{\"type\":\"block\"}},"
        "{\"trigger\":{\"url-filter\":\"^isocast-file://localhost/\"},\"action\":{\"type\":\"ignore-previous-rules\"}},"
        "{\"trigger\":{\"url-filter\":\"^about:blank$\"},\"action\":{\"type\":\"ignore-previous-rules\"}},"
        "{\"trigger\":{\"url-filter\":\"^about:srcdoc$\"},\"action\":{\"type\":\"ignore-previous-rules\"}},"
        "{\"trigger\":{\"url-filter\":\"^data:\"},\"action\":{\"type\":\"ignore-previous-rules\"}},"
        "{\"trigger\":{\"url-filter\":\"^blob:\"},\"action\":{\"type\":\"ignore-previous-rules\"}}"
        "]";
    __block BOOL done = NO;
    __block WKContentRuleList *compiled = nil;
    [store compileContentRuleListForIdentifier:@"offline" encodedContentRuleList:rules
        completionHandler:^(WKContentRuleList *list, NSError *err) {
            if (!err && list) compiled = list;
            done = YES;
            CFRunLoopStop(CFRunLoopGetMain());
        }];
    uint64_t deadline = nowUS() + 5000000;
    while (!done && nowUS() < deadline) {
        CFRunLoopRunInMode(kCFRunLoopDefaultMode, 0.05, true);
    }
    if (!compiled) {
        [NSFileManager.defaultManager removeItemAtPath:dir error:nil];
        return nil;
    }
    *dirOut = dir;
    return compiled;
}

- (BOOL)configure:(NSString *)location root:(NSString *)root file:(BOOL)file css:(NSString *)css audio:(BOOL)audio own:(BOOL)own plugin:(BOOL)plugin noNetwork:(BOOL)noNetwork {
    if (own && (plugin || noNetwork)) return NO;
    if (plugin && (!file || !root.length)) return NO;
    if (noNetwork && !file) return NO;
    _audio = audio;
    _own = own;
    _plugin = plugin;
    _noNetwork = noNetwork;
    NSURLComponents *parts = nil;
    if (!file) {
        parts = [[NSURLComponents alloc] initWithString:location encodingInvalidCharacters:NO];
        if (!parts.URL) return NO;
        if (networkURL(parts.URL) && !own && !noNetwork) {
            // WebKit canonicalizes an empty HTTP path to "/" and drops default ports.
            if (!parts.percentEncodedPath.length) parts.percentEncodedPath = @"/";
            if (([parts.scheme.lowercaseString isEqual:@"http"] && parts.port.integerValue == 80) ||
                ([parts.scheme.lowercaseString isEqual:@"https"] && parts.port.integerValue == 443)) parts.port = nil;
            _entry = parts.URL.standardizedURL;
        } else if ([location.lowercaseString hasPrefix:@"file://"] &&
                   (!parts.host.length || [parts.host.lowercaseString isEqual:@"localhost"]) &&
                   !parts.user && !parts.password && !parts.port && parts.path.isAbsolutePath) {
            location = parts.path;
        } else return NO;
    }
    if (!_entry) {
        _files = [[LocalFiles alloc] initWithPath:location root:(plugin ? root : nil) suffix:parts own:own noNetwork:noNetwork];
        _entry = _files.entry;
        if (!_entry) return NO;
    }
    _config = [WKWebViewConfiguration new];
    WKWebsiteDataStore *store = WKWebsiteDataStore.nonPersistentDataStore;
    if (noNetwork) {
        // Defense in depth inside WebKit.Networking alongside WKContentRuleList,
        // CSP and navigation-delegate checks: route any outbound socket to a
        // closed loopback proxy with failover disabled.
        nw_endpoint_t sink = nw_endpoint_create_host("127.0.0.1", "1");
        nw_proxy_config_t proxy = sink ? nw_proxy_config_create_socksv5(sink) : nil;
        if (!proxy) return NO;
        nw_proxy_config_set_failover_allowed(proxy, false);
        store.proxyConfigurations = @[proxy];
    }
    _config.websiteDataStore = store;
    _config.preferences.javaScriptCanOpenWindowsAutomatically = NO;
    _config.preferences.inactiveSchedulingPolicy = WKInactiveSchedulingPolicyNone;
    _config.allowsAirPlayForMediaPlayback = NO;
    _config.mediaTypesRequiringUserActionForPlayback = audio ? WKAudiovisualMediaTypeNone : WKAudiovisualMediaTypeAudio;
    if (_files) [_config setURLSchemeHandler:_files forURLScheme:@"isocast-file"];
    WKUserContentController *controller = _config.userContentController;
    if (noNetwork) {
        NSString *rdir = nil;
        WKContentRuleList *rules = compileOfflineRules(&rdir);
        if (!rules) return NO;
        _ruleDir = rdir;
        [controller addContentRuleList:rules];
        // Block WebRTC STUN/TURN UDP which bypasses HTTP/WS content rules.
        NSString *noRtc = @"for(const k of ['RTCPeerConnection','webkitRTCPeerConnection','RTCDataChannel']){"
            "try{Object.defineProperty(window,k,{value:undefined,writable:false,configurable:false});}catch(_){}}";
        [controller addUserScript:[[WKUserScript alloc] initWithSource:noRtc
            injectionTime:WKUserScriptInjectionTimeAtDocumentStart forMainFrameOnly:NO]];
    }
    if (audio) [controller addScriptMessageHandler:self name:@"isocastAudio"];
    if (own && !plugin) [controller addScriptMessageHandler:self name:@"isocastPage"];
    [controller addUserScript:[[WKUserScript alloc] initWithSource:script(audio)
        injectionTime:WKUserScriptInjectionTimeAtDocumentStart forMainFrameOnly:NO]];
    if (css.length) {
        NSData *json = [NSJSONSerialization dataWithJSONObject:@[css] options:0 error:nil];
        NSString *array = [[NSString alloc] initWithData:json encoding:NSUTF8StringEncoding];
        NSString *source = [NSString stringWithFormat:
            @"(()=>{const s=document.createElement('style');s.textContent=%@[0];"
             "(document.head||document.documentElement).appendChild(s)})()", array];
        [controller addUserScript:[[WKUserScript alloc] initWithSource:source
            injectionTime:WKUserScriptInjectionTimeAtDocumentEnd forMainFrameOnly:YES
            inContentWorld:WKContentWorld.defaultClientWorld]];
    }
    return YES;
}

// A parked page needs at most a heartbeat. Preserve the current grid when
// an animated own page sends another paint hint on each animation frame.
- (void)pace {
    BOOL idle = _paused || !_loaded || (_own && !_dirty && nowUS() > _paintUntil);
    uint32_t rate = !_web ? 0 : (idle ? 1 : _fps);
    if (rate == _rate) return;
    _rate = rate;
    uint64_t interval = rate ? NSEC_PER_SEC / rate : DISPATCH_TIME_FOREVER;
    dispatch_source_set_timer(_clock, rate ? DISPATCH_TIME_NOW : DISPATCH_TIME_FOREVER, interval, 0);
}

- (void)paint:(uint64_t)duration {
    _dirty = YES;
    _paintUntil = MAX(_paintUntil, nowUS() + duration);
    [self pace];
}

- (void)load {
    if (_web) return;
    _activity = [NSProcessInfo.processInfo beginActivityWithOptions:NSActivityUserInitiatedAllowingIdleSystemSleep | NSActivityLatencyCritical
        reason:@"Capture browser source"];
    _web = [[WKWebView alloc] initWithFrame:NSMakeRect(0, 0, _w, _h) configuration:_config];
    _web.navigationDelegate = self;
    _web.UIDelegate = self;
    _web.underPageBackgroundColor = NSColor.clearColor;
    _window.contentView = _web;
    [_window orderFrontRegardless];
    _loadingSince = nowUS();
    [_web loadRequest:[NSURLRequest requestWithURL:_entry]];
}

- (void)unload {
    _generation++;
    _loaded = _paused = _dirty = NO;
    _paintUntil = 0;
    _web.navigationDelegate = nil;
    _web.UIDelegate = nil;
    [_web stopLoading];
    [_web pauseAllMediaPlaybackWithCompletionHandler:nil];
    _window.contentView = nil;
    _web = nil;
    if (_activity) [NSProcessInfo.processInfo endActivity:_activity];
    _activity = nil;
}

- (void)startWidth:(uint32_t)w height:(uint32_t)h fps:(uint32_t)fps {
    _w = w;
    _h = h;
    _fps = fps;
    _window = [[CaptureWindow alloc] initWithContentRect:NSMakeRect(-20000, -20000, w, h)
        styleMask:NSWindowStyleMaskBorderless backing:NSBackingStoreBuffered defer:NO];
    _window.releasedWhenClosed = NO;
    _window.opaque = NO;
    _window.backgroundColor = NSColor.clearColor;
    _window.sharingType = NSWindowSharingNone;
    _window.ignoresMouseEvents = YES;
    _window.excludedFromWindowsMenu = YES;
    _window.collectionBehavior = NSWindowCollectionBehaviorStationary | NSWindowCollectionBehaviorIgnoresCycle;
    _window.appearance = [NSAppearance appearanceNamed:NSAppearanceNameAqua];
    _lastBeat = nowUS();
    [out send:record("REDY", 0)];
    [self load];
    // A background NSWindow at low process priority can coalesce a 30 Hz
    // NSTimer down to 6 Hz. Keep the recording clock on a fixed dispatch grid.
    _clock = dispatch_source_create(DISPATCH_SOURCE_TYPE_TIMER, 0, DISPATCH_TIMER_STRICT, dispatch_get_main_queue());
    dispatch_source_set_event_handler(_clock, ^{ [self tick]; });
    [self pace];
    dispatch_resume(_clock);
}

- (void)stop {
    if (_clock) dispatch_source_cancel(_clock);
    [self unload];
    [_config.userContentController removeAllScriptMessageHandlers];
    [_window orderOut:nil];
    [_window close];
    if (_ruleDir) {
        [NSFileManager.defaultManager removeItemAtPath:_ruleDir error:nil];
        _ruleDir = nil;
    }
}

- (void)control:(uint32_t)op width:(uint32_t)w height:(uint32_t)h {
    switch (op) {
        case 1:
            if (!_web) return;
            _generation++;
            _loaded = NO;
            _loadingSince = nowUS();
            [out clearFrame];
            [out send:record("REDY", 0)];
            if (entryURL(_web.URL, _entry)) [_web reloadFromOrigin];
            else [_web loadRequest:[NSURLRequest requestWithURL:_entry cachePolicy:NSURLRequestReloadIgnoringLocalCacheData timeoutInterval:60]];
            break;
        case 2:
            if (!_web) return;
            [self unload];
            [out frame:picture(_w, _h, NULL, nil) captured:nowUS()];
            break;
        case 3: [self load]; break;
        case 4:
        case 5:
            if (!_web || _paused == (op == 4)) return;
            _generation++;
            _paused = op == 4;
            [_web setAllMediaPlaybackSuspended:_paused completionHandler:nil];
            if (!_paused) [self paint:100000];
            break;
        case 6:
            if (_w == w && _h == h) return;
            _generation++;
            _w = w;
            _h = h;
            [_window setContentSize:NSMakeSize(w, h)];
            [_web setFrameSize:NSMakeSize(w, h)];
            [self paint:100000];
            if (!_web) [out frame:picture(w, h, NULL, nil) captured:nowUS()];
            break;
    }
    [self pace];
}

- (void)webView:(WKWebView *)web decidePolicyForNavigationAction:(WKNavigationAction *)action
        decisionHandler:(void (^)(WKNavigationActionPolicy))reply {
    NSURL *url = action.request.URL;
    BOOL allow = web == _web && action.targetFrame && !action.shouldPerformDownload;
    if (action.targetFrame.mainFrame) {
        // The parent owns navigation. Only the configured page may reload.
        allow &= entryURL(url, _entry);
    } else if (_noNetwork) {
        allow &= !_own && ([url.absoluteString isEqual:@"about:blank"] ||
                           [url.absoluteString isEqual:@"about:srcdoc"] ||
                           (_files && sameOrigin(url, _entry)));
    } else {
        allow &= !_own && (networkURL(url) || [url.absoluteString isEqual:@"about:blank"] ||
                           [url.absoluteString isEqual:@"about:srcdoc"] ||
                           (_files && [url.scheme isEqual:@"isocast-file"]));
    }
    reply(allow ? WKNavigationActionPolicyAllow : WKNavigationActionPolicyCancel);
}

- (void)webView:(WKWebView *)web decidePolicyForNavigationResponse:(WKNavigationResponse *)response
        decisionHandler:(void (^)(WKNavigationResponsePolicy))reply {
    NSURL *url = response.response.URL;
    BOOL allowed = web == _web && response.canShowMIMEType;
    if (response.forMainFrame) allowed &= entryURL(url, _entry);
    else if (_noNetwork) allowed &= sameOrigin(url, _entry) || [url.absoluteString isEqual:@"about:blank"] || [url.absoluteString isEqual:@"about:srcdoc"];
    reply(allowed ? WKNavigationResponsePolicyAllow : WKNavigationResponsePolicyCancel);
}

- (void)webView:(WKWebView *)web runOpenPanelWithParameters:(WKOpenPanelParameters *)params
        initiatedByFrame:(WKFrameInfo *)frame completionHandler:(void (^)(NSArray<NSURL *> *))reply {
    (void)web; (void)params; (void)frame;
    reply(nil);
}

- (void)webView:(WKWebView *)web requestMediaCapturePermissionForOrigin:(WKSecurityOrigin *)origin
        initiatedByFrame:(WKFrameInfo *)frame type:(WKMediaCaptureType)type
        decisionHandler:(void (^)(WKPermissionDecision))reply {
    (void)web; (void)origin; (void)frame; (void)type;
    reply(WKPermissionDecisionDeny);
}

- (void)webView:(WKWebView *)web didFinishNavigation:(WKNavigation *)navigation {
    (void)navigation;
    if (web != _web) return;
    _loaded = YES;
    [self paint:100000];
}

- (void)webView:(WKWebView *)web didFailNavigation:(WKNavigation *)nav withError:(NSError *)err {
    (void)nav;
    if (web == _web && err.code != NSURLErrorCancelled)
        [out fail:[NSString stringWithFormat:@"WebKit navigation failed (%ld)", (long)err.code]];
}

- (void)webView:(WKWebView *)web didFailProvisionalNavigation:(WKNavigation *)nav withError:(NSError *)err {
    [self webView:web didFailNavigation:nav withError:err];
}

- (void)webViewWebContentProcessDidTerminate:(WKWebView *)web {
    if (web == _web) [out fail:@"WebKit content process terminated"];
}

- (void)userContentController:(WKUserContentController *)controller didReceiveScriptMessage:(WKScriptMessage *)msg {
    (void)controller;
    if (!_web || msg.webView != _web || !msg.frameInfo.mainFrame || ![msg.body isKindOfClass:NSString.class]) return;
    NSString *text = msg.body;
    uint64_t now = nowUS();
    if (now - _epoch >= 1000000) { _epoch = now; _messages = _bytes = 0; }
    if (_messages >= 500 || text.length > (8 << 20) - _bytes) return;
    _messages++;
    _bytes += text.length;
    if (_audio && [msg.name isEqual:@"isocastAudio"]) {
        if (!_paused || [text isEqual:@"48000:"]) [out send:audioRecord(text)];
    } else if (_own && [msg.name isEqual:@"isocastPage"] && text.length <= 4096) {
        if ([text hasPrefix:@"paint "]) {
            NSScanner *scanner = [NSScanner scannerWithString:[text substringFromIndex:6]];
            unsigned long long ms;
            if ([scanner scanUnsignedLongLong:&ms] && scanner.isAtEnd && ms <= UINT32_MAX) {
                [self paint:MIN(ms, 10000ull) * 1000];
                return;
            }
        }
        NSData *utf8 = [text dataUsingEncoding:NSUTF8StringEncoding];
        if (!utf8 || utf8.length > 4096) return;
        NSMutableData *data = record("PAGE", utf8.length);
        if (utf8.length) memcpy((uint8_t *)data.mutableBytes + 8, utf8.bytes, utf8.length);
        [out send:data];
    }
}

- (void)raster:(CGImageRef)image pdf:(NSData *)pdf error:(NSError *)err generation:(uint64_t)generation {
    if (_generation != generation) { _busy = NO; return; }
    if (!image && !pdf) {
        [out fail:[NSString stringWithFormat:@"WebKit snapshot failed (%ld)", (long)err.code]];
        return;
    }
    uint32_t w = _w, h = _h;
    uint64_t captured = _started - 500000 / _fps;
    if (image) CGImageRetain(image);
    dispatch_async(dispatch_get_global_queue(QOS_CLASS_USER_INITIATED, 0), ^{
        NSMutableData *data = picture(w, h, image, pdf);
        if (image) CGImageRelease(image);
        dispatch_async(dispatch_get_main_queue(), ^{
            self->_busy = NO;
            if (generation != self->_generation) return;
            if (!data) { [out fail:@"could not rasterize browser snapshot"]; return; }
            self->_lastBeat = nowUS();
            [out frame:data captured:captured];
        });
    });
}

- (void)tick {
    uint64_t now = nowUS();
    if (_web && !_loaded && now - _loadingSince > 60000000) { [out fail:@"WebKit page load timed out"]; return; }
    if (_busy && now - _started > 5000000) { [out fail:@"WebKit snapshot timed out"]; return; }
    if (now - _lastBeat >= 1000000) {
        _lastBeat = now;
        [out send:record("REDY", 0)];
    }
    if (!_loaded || _paused || _busy || out.pendingFrame) return;
    if (_own && !_dirty && now > _paintUntil) { [self pace]; return; }
    _dirty = NO;
    _busy = YES;
    _started = now;
    uint64_t generation = _generation;
    // Inspect the current canvas in an isolated world. A body background can
    // propagate to a transparent root. Re-check for changes after CSS/resize.
    NSString *opaque = @"(()=>{const r=getComputedStyle(document.documentElement);"
        "const c=r.backgroundColor;return c.startsWith('rgb(')||"
        "(c==='rgba(0, 0, 0, 0)'&&r.backgroundImage==='none'&&!!document.body&&"
        "getComputedStyle(document.body).backgroundColor.startsWith('rgb('))})()";
    [_web evaluateJavaScript:opaque inFrame:nil inContentWorld:WKContentWorld.defaultClientWorld
        completionHandler:^(id value, NSError *error) {
        if (generation != self->_generation) { self->_busy = NO; return; }
        WKWebView *web = self->_web;
        if (!error && [value boolValue]) {
            WKSnapshotConfiguration *config = [WKSnapshotConfiguration new];
            config.snapshotWidth = @(self->_w / MAX(1.0, self->_window.backingScaleFactor));
            [web takeSnapshotWithConfiguration:config completionHandler:^(NSImage *image, NSError *err) {
                [self raster:[image CGImageForProposedRect:NULL context:nil hints:nil] pdf:nil error:err generation:generation];
            }];
        } else {
            WKPDFConfiguration *config = [WKPDFConfiguration new];
            config.allowTransparentBackground = YES;
            config.rect = web.bounds;
            [web createPDFWithConfiguration:config completionHandler:^(NSData *pdf, NSError *err) {
                [self raster:NULL pdf:pdf error:err generation:generation];
            }];
        }
    }];
}
@end

// Dispatch watches the pipes and SIGTERM on the same thread as WebKit.
// The Blood caller retains ownership of input bytes and command framing.
int32_t isobr_read(uint8_t *chunk, size_t capacity) {
    if (!input) {
        signal(SIGPIPE, SIG_IGN);
        signal(SIGTERM, SIG_IGN);
        term = dispatch_source_create(DISPATCH_SOURCE_TYPE_SIGNAL, SIGTERM, 0, dispatch_get_main_queue());
        dispatch_source_set_event_handler(term, ^{ endInput(); });
        dispatch_resume(term);
        input = dispatch_source_create(DISPATCH_SOURCE_TYPE_READ, STDIN_FILENO, 0, dispatch_get_main_queue());
        dispatch_source_set_event_handler(input, ^{
            readable = YES;
            dispatch_suspend(input);
            CFRunLoopStop(CFRunLoopGetMain());
        });
        dispatch_resume(input);
    }
    while (!ended && !readable) @autoreleasepool {
        CFRunLoopRunInMode(kCFRunLoopDefaultMode, 86400, true);
    }
    if (ended) return 0;
    ssize_t n;
    do n = read(STDIN_FILENO, chunk, capacity); while (n < 0 && errno == EINTR);
    readable = NO;
    dispatch_resume(input);
    return (int32_t)n;
}

static void finishFailure(void) {
    uint64_t deadline = nowUS() + 500000;
    while (!out.finished && nowUS() < deadline)
        CFRunLoopRunInMode(kCFRunLoopDefaultMode, 0.05, true);
}

void isobr_fail(const uint8_t *reason, size_t length) {
    @autoreleasepool {
        if (!out) {
            signal(SIGPIPE, SIG_IGN);
            out = [Records new];
        }
        [out fail:[[NSString alloc] initWithBytes:reason length:length encoding:NSUTF8StringEncoding]];
        if (!browser) finishFailure();
    }
}

bool isobr_open(uint32_t w, uint32_t h, uint32_t fps, bool audio, bool own, bool plugin, bool noNetwork, bool file,
                const uint8_t *rootBytes, size_t rootLen, const uint8_t *bytes, size_t length, const uint8_t *css, size_t cssLen) {
    @autoreleasepool {
        out = [Records new];
        if (!out) return false;
        NSString *root = rootLen
            ? [NSFileManager.defaultManager stringWithFileSystemRepresentation:(const char *)rootBytes length:rootLen]
            : nil;
        NSString *location = file
            ? [NSFileManager.defaultManager stringWithFileSystemRepresentation:(const char *)bytes length:length]
            : [[NSString alloc] initWithBytes:bytes length:length encoding:NSUTF8StringEncoding];
        NSString *style = [[NSString alloc] initWithBytes:css length:cssLen encoding:NSUTF8StringEncoding];
        [NSApplication sharedApplication];
        [NSApp setActivationPolicy:NSApplicationActivationPolicyProhibited];
        if (NSApp.activationPolicy != NSApplicationActivationPolicyProhibited) {
            [out fail:@"cannot create a background-only application"];
            return false;
        }
        [NSApp finishLaunching];
        browser = [Browser new];
        if (![browser configure:location root:root file:file css:style audio:audio own:own plugin:plugin noNetwork:noNetwork]) {
            [out fail:@"expected HTTP(S) or a regular local file in an allowed folder"];
            return false;
        }
        [browser startWidth:w height:h fps:fps];
        return true;
    }
}

void isobr_control(uint32_t op, uint32_t w, uint32_t h) {
    @autoreleasepool { [browser control:op width:w height:h]; }
}

uint8_t isobr_close(void) {
    @autoreleasepool {
        [browser stop];
        browser = nil;
        dispatch_source_cancel(input);
        if (readable) dispatch_resume(input);
        dispatch_source_cancel(term);
        if (out.failed) {
            finishFailure();
            return 3;
        }
        return 0;
    }
}
