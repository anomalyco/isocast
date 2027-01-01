// Use the same private origin as WebKitGTK. A file:// read grant alone
// cannot confine sibling assets reliably on an unsandboxed host.
#import "browser.h"
#include <fcntl.h>
#include <pwd.h>
#include <sys/stat.h>
#include <unistd.h>

static int regular(int root, NSString *path, off_t *size) {
    if (!path.length || path.isAbsolutePath || [path containsString:@"\0"] ||
        [path containsString:@"\\"]) return -1;
    for (NSString *part in [path componentsSeparatedByString:@"/"]) {
        if (!part.length || [part isEqual:@"."] || [part isEqual:@".."]) return -1;
    }
    const char *name = path.fileSystemRepresentation;
    if (!name) return -1;
    // Pin the root, refuse symlinks at *every* component, and check the
    // opened object. A rename between validation and open cannot escape.
    int fd = openat(root, name, O_RDONLY | O_CLOEXEC | O_NOFOLLOW_ANY | O_NOCTTY | O_NONBLOCK);
    if (fd < 0) return -1;
    struct stat st;
    if (fstat(fd, &st) || !S_ISREG(st.st_mode) || st.st_size > (64 << 20)) {
        close(fd);
        return -1;
    }
    *size = st.st_size;
    return fd;
}

static BOOL sameDirectory(int fd, const char *path) {
    struct stat a, b;
    return path && !fstat(fd, &a) && !stat(path, &b) &&
        a.st_dev == b.st_dev && a.st_ino == b.st_ino;
}

@implementation LocalFiles {
    int _root;
    NSString *_only;
    NSMutableSet *_active;
    dispatch_queue_t _io;
    NSDictionary *_types;
}

- (instancetype)initWithPath:(NSString *)path suffix:(NSURLComponents *)url own:(BOOL)own {
    if (!(self = [super init])) return nil;
    _root = -1;
    if (!path.length || !path.isAbsolutePath || [path containsString:@"\0"]) return nil;
    const char *raw = path.fileSystemRepresentation;
    if (!raw || raw[0] != '/') return nil;
    size_t rawLen = strlen(raw);
    if (rawLen <= 1 || rawLen >= PATH_MAX || raw[rawLen - 1] == '/') return nil;
    // Open the supplied canonical directory and entry without following symlinks.
    const char *cursor = raw + 1;
    while (*cursor) {
        const char *slash = strchr(cursor, '/');
        size_t seg = slash ? (size_t)(slash - cursor) : strlen(cursor);
        if (seg == 0 || (seg == 1 && cursor[0] == '.') || (seg == 2 && cursor[0] == '.' && cursor[1] == '.')) return nil;
        if (!slash) break;
        cursor = slash + 1;
    }
    const char *last = strrchr(raw, '/');
    size_t dirLen = (last == raw) ? 1 : (size_t)(last - raw);
    char dirPath[PATH_MAX];
    memcpy(dirPath, raw, dirLen);
    dirPath[dirLen] = '\0';
    NSString *base = [NSFileManager.defaultManager stringWithFileSystemRepresentation:last + 1 length:strlen(last + 1)];
    if (!base.length) return nil;
    _root = open(dirPath, O_RDONLY | O_DIRECTORY | O_CLOEXEC | O_NOFOLLOW_ANY);
    if (_root < 0) return nil;
    if (own) {
        _only = base;
    } else {
        struct passwd *pw = getpwuid(getuid());
        if (!pw || sameDirectory(_root, "/") || sameDirectory(_root, pw->pw_dir) ||
            sameDirectory(_root, NSHomeDirectory().fileSystemRepresentation)) return nil;
        for (NSString *folder in @[@"Downloads", @"Desktop", @"Documents"]) {
            if (sameDirectory(_root, [NSHomeDirectory() stringByAppendingPathComponent:folder].fileSystemRepresentation))
                fprintf(stderr, "warning: local page can read sibling files; use a dedicated folder\n");
        }
    }
    off_t size;
    int fd = regular(_root, base, &size);
    if (fd < 0) return nil;
    close(fd);
    NSURLComponents *entry = [NSURLComponents componentsWithString:@"isocast-file://localhost/"];
    entry.path = [@"/" stringByAppendingString:base];
    entry.percentEncodedQuery = url.percentEncodedQuery;
    entry.percentEncodedFragment = url.percentEncodedFragment;
    _entry = entry.URL;
    _active = [NSMutableSet set];
    _io = dispatch_queue_create("isocast.browser.files", DISPATCH_QUEUE_SERIAL);
    _types = @{@"html":@"text/html", @"htm":@"text/html", @"css":@"text/css",
               @"js":@"text/javascript", @"mjs":@"text/javascript", @"json":@"application/json",
               @"png":@"image/png", @"gif":@"image/gif", @"jpeg":@"image/jpeg", @"jpg":@"image/jpeg",
               @"webp":@"image/webp", @"svg":@"image/svg+xml", @"avif":@"image/avif",
               @"woff":@"font/woff", @"woff2":@"font/woff2", @"ttf":@"font/ttf", @"otf":@"font/otf",
               @"mp3":@"audio/mpeg", @"m4a":@"audio/mp4", @"wav":@"audio/wav",
               @"mp4":@"video/mp4", @"mov":@"video/quicktime", @"webm":@"video/webm", @"wasm":@"application/wasm"};
    return self;
}

- (void)dealloc {
    if (_root >= 0) close(_root);
}

- (void)webView:(WKWebView *)view startURLSchemeTask:(id<WKURLSchemeTask>)task {
    (void)view;
    NSURL *url = task.request.URL;
    NSURLComponents *parts = [NSURLComponents componentsWithURL:url resolvingAgainstBaseURL:NO];
    NSString *path = parts.path;
    NSString *relative = [path hasPrefix:@"/"] ? [path substringFromIndex:1] : nil;
    NSError *denied = [NSError errorWithDomain:NSURLErrorDomain code:NSURLErrorNoPermissionsToReadFile userInfo:nil];
    if (_active.count >= 64 || ![parts.host isEqual:@"localhost"] || parts.user || parts.password ||
        parts.port || !relative || (_only && ![relative isEqual:_only]) ||
        ![task.request.HTTPMethod isEqual:@"GET"]) {
        [task didFailWithError:denied];
        return;
    }
    [_active addObject:task];
    NSString *rangeHeader = [task.request valueForHTTPHeaderField:@"Range"];
    dispatch_async(_io, ^{
        off_t total = 0;
        int fd = regular(self->_root, relative, &total);
        NSFileHandle *file = fd < 0 ? nil : [[NSFileHandle alloc] initWithFileDescriptor:fd closeOnDealloc:YES];
        NSString *mime = self->_types[relative.pathExtension.lowercaseString] ?: @"application/octet-stream";
        off_t start = 0, end = total > 0 ? total - 1 : 0;
        NSInteger status = 200;
        if (file && total > 0 && [rangeHeader hasPrefix:@"bytes="]) {
            NSString *spec = [[rangeHeader substringFromIndex:6] componentsSeparatedByString:@","].firstObject;
            NSArray<NSString *> *bounds = [spec componentsSeparatedByString:@"-"];
            if (bounds.count == 2) {
                long long s = bounds[0].length ? bounds[0].longLongValue : -1;
                long long e = bounds[1].length ? bounds[1].longLongValue : total - 1;
                if (s < 0 && bounds[1].length && e > 0) { s = MAX(0LL, (long long)total - e); e = total - 1; }
                if (s >= 0 && s < total) {
                    start = (off_t)s;
                    end = (off_t)MIN((long long)total - 1, e < s ? total - 1 : e);
                    status = 206;
                }
            }
        }
        off_t remaining = (file && total > 0 && end >= start) ? (end - start + 1) : 0;
        if (file && start > 0) [file seekToFileOffset:(unsigned long long)start];
        NSMutableDictionary<NSString *, NSString *> *headers = [@{
            @"Content-Type": mime,
            @"Accept-Ranges": @"bytes",
            @"Content-Length": [NSString stringWithFormat:@"%lld", (long long)remaining],
        } mutableCopy];
        if (status == 206) {
            headers[@"Content-Range"] = [NSString stringWithFormat:@"bytes %lld-%lld/%lld",
                (long long)start, (long long)end, (long long)total];
        }
        NSURLResponse *reply = [[NSHTTPURLResponse alloc] initWithURL:url statusCode:status HTTPVersion:@"HTTP/1.1" headerFields:headers];
        __block BOOL active = NO;
        dispatch_sync(dispatch_get_main_queue(), ^{
            active = [self->_active containsObject:task];
            if (active && file) [task didReceiveResponse:reply];
        });
        while (active && file && remaining > 0) @autoreleasepool {
            NSData *data = [file readDataUpToLength:MIN(remaining, 256 * 1024) error:nil];
            if (!data.length) break;
            remaining -= data.length;
            dispatch_sync(dispatch_get_main_queue(), ^{
                active = [self->_active containsObject:task];
                if (active) [task didReceiveData:data];
            });
        }
        dispatch_sync(dispatch_get_main_queue(), ^{
            if (![self->_active containsObject:task]) return;
            [self->_active removeObject:task];
            if (!file || remaining) [task didFailWithError:denied];
            else [task didFinish];
        });
    });
}

- (void)webView:(WKWebView *)view stopURLSchemeTask:(id<WKURLSchemeTask>)task {
    (void)view;
    [_active removeObject:task];
}
@end
