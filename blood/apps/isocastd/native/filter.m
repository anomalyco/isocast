// A filter guest runs in another instance of this binary. One private
// socket carries only the module, parameters and mono PCM. A stalled guest
// loses its socket and is reaped; it can't wedge the recording thread.
#import <Foundation/Foundation.h>
#import <JavaScriptCore/JavaScriptCore.h>
#include <mach-o/dyld.h>
#include <spawn.h>
#include <math.h>
#include <pthread/qos.h>
#include <sys/socket.h>
#include <sys/wait.h>
#include <unistd.h>

static bool transfer(int fd, void *buf, size_t n, bool send) {
    uint8_t *cursor = buf;
    while (n) {
        ssize_t k = send ? write(fd, cursor, n) : read(fd, cursor, n);
        if (k < 0 && errno == EINTR) continue;
        if (k <= 0) return false;
        cursor += k;
        n -= k;
    }
    return true;
}

static NSData *receive(size_t limit) {
    uint32_t n = 0;
    if (!transfer(0, &n, 4, false) || !n || n > limit) return nil;
    NSMutableData *bytes = [NSMutableData dataWithLength:n];
    return transfer(0, bytes.mutableBytes, n, false) ? bytes : nil;
}

// Canonical ABI for the first core module of a self-contained audio-filter
// component. The sole supported import is the untrusted guest log sink.
static NSData *core(NSData *component) {
    const uint8_t *p = component.bytes;
    size_t size = component.length;
    if (size < 8 || memcmp(p, "\0asm", 4)) return nil;
    if (p[4] == 1) return component;
    if (p[4] != 13) return nil;
    size_t i = 8;
    while (i < size) {
        uint8_t section = p[i++];
        uint64_t n = 0;
        for (int shift = 0;; shift += 7) {
            if (i == size || shift > 28) return nil;
            uint8_t b = p[i++];
            n |= (uint64_t)(b & 127) << shift;
            if (!(b & 128)) break;
        }
        if (n > size-i) return nil;
        if (section == 1) return [component subdataWithRange:NSMakeRange(i, n)];
        i += n;
    }
    return nil;
}

static bool bounded_wasm_memory(NSData *mod) {
    const uint8_t *p = mod.bytes;
    size_t size = mod.length, i = 8;
    if (size < 8 || memcmp(p, "\0asm", 4) || p[4] != 1) return false;
    while (i < size) {
        uint8_t sec = p[i++];
        uint64_t n = 0;
        for (int shift = 0;; shift += 7) {
            if (i == size || shift > 28) return false;
            uint8_t b = p[i++];
            n |= (uint64_t)(b & 127) << shift;
            if (!(b & 128)) break;
        }
        if (n > size - i) return false;
        if (sec == 5) {
            size_t j = i, end = i + n;
            uint64_t count = 0;
            for (int shift = 0;; shift += 7) {
                if (j >= end || shift > 28) return false;
                uint8_t b = p[j++];
                count |= (uint64_t)(b & 127) << shift;
                if (!(b & 128)) break;
            }
            for (uint64_t m = 0; m < count; m++) {
                if (j >= end) return false;
                uint8_t flags = p[j++];
                uint64_t initial = 0;
                for (int shift = 0;; shift += 7) {
                    if (j >= end || shift > 28) return false;
                    uint8_t b = p[j++];
                    initial |= (uint64_t)(b & 127) << shift;
                    if (!(b & 128)) break;
                }
                if (initial > 1024) return false; // Cap initial Wasm memory at 64 MiB.
                if (flags & 1) {
                    for (int shift = 0;; shift += 7) {
                        if (j >= end || shift > 28) return false;
                        if (!(p[j++] & 128)) break;
                    }
                }
            }
        }
        i += n;
    }
    return true;
}

uint8_t iso_filter_guest(void) {
    pthread_set_qos_class_self_np(QOS_CLASS_USER_INTERACTIVE, 0);
    @autoreleasepool {
        __attribute__((objc_precise_lifetime)) NSData *module = core(receive(16u << 20));
        NSData *config = receive(65536);
        if (!module || !config || !bounded_wasm_memory(module)) return 1;
        JSContext *ctx = [JSContext new];
        JSGlobalContextRef ref = ctx.JSGlobalContextRef;
        JSObjectRef bytes = JSObjectMakeTypedArrayWithBytesNoCopy(ref, kJSTypedArrayTypeUint8Array,
            (void *)module.bytes, module.length, NULL, NULL, NULL);
        if (!bytes) return 1;
        ctx[@"bytes"] = [JSValue valueWithJSValueRef:bytes inContext:ctx];
        ctx[@"params"] = [NSJSONSerialization JSONObjectWithData:config options:0 error:nil];
        JSValue *ready = [ctx evaluateScript:
            @"const MAX_MEM=64*1024*1024;"
             "const guest=new WebAssembly.Instance(new WebAssembly.Module(bytes),"
             "{'isocast:plugin/host@1.0.0':{log(){}}}).exports;"
             "const alloc=(n,a)=>guest.cabi_realloc(0,0,a,n), mem=()=>guest.memory.buffer;"
             "if(mem().byteLength>MAX_MEM)throw new Error('memory limit');"
             "function string(s,at){const t=unescape(encodeURIComponent(s)),p=alloc(t.length,1);"
             " const b=new Uint8Array(mem(),p,t.length);for(let j=0;j<t.length;++j)b[j]=t.charCodeAt(j);"
             " new Uint32Array(mem(),at,2).set([p,t.length]);}"
             "const keys=Object.keys(params),base=alloc(keys.length*32,8);"
             "for(let i=0;i<keys.length;i++){const k=keys[i],v=params[k],p=base+i*32;"
             " string(k,p);const d=new DataView(mem());"
             " if(typeof v==='number'){d.setUint8(p+8,0);d.setFloat64(p+16,v,true)}"
             " else if(typeof v==='boolean'){d.setUint8(p+8,2);d.setUint8(p+16,+v)}"
             " else {d.setUint8(p+8,3);string(String(v),p+16)}}"
             "const r=guest.configure(48000,1,base,keys.length);"
             "if(mem().byteLength>MAX_MEM)throw new Error('memory limit');"
             "const good=new Uint8Array(mem())[r]===0;guest.cabi_post_configure(r);"
             "function filter(){const ptr=alloc(512,4);if(mem().byteLength>MAX_MEM)return false;"
             " new Float32Array(mem(),ptr,128).set(pcm);"
             " const ret=guest.process(ptr,128,0,0,0);if(mem().byteLength>MAX_MEM)return false;"
             " const a=new Uint32Array(mem(),ret,2);"
             " if(a[1]!==128)return false;pcm.set(new Float32Array(mem(),a[0],128));"
             " guest.cabi_post_process(ret);return true;}good && guest.latency()===0;"];
        if (!ready.toBool || ctx.exception) return 1;
        float pcm[128];
        JSObjectRef buffer = JSObjectMakeTypedArrayWithBytesNoCopy(ref, kJSTypedArrayTypeFloat32Array,
            pcm, sizeof pcm, NULL, NULL, NULL);
        if (!buffer) return 1;
        ctx[@"pcm"] = [JSValue valueWithJSValueRef:buffer inContext:ctx];
        JSValue *fn = ctx[@"filter"];
        uint8_t ok = 1;
        if (!transfer(1, &ok, 1, true)) return 1;
        while (transfer(0, pcm, sizeof pcm, false)) {
            @autoreleasepool {
                if (![fn callWithArguments:@[]].toBool || ctx.exception || !transfer(1, pcm, sizeof pcm, true)) return 1;
            }
        }
        return 0;
    }
}

typedef struct { int fd; pid_t pid; } Filter;
// Separate guests for public and filtered private taps, 32 strips each.
enum { filterCount = 64 };
static _Thread_local Filter filters[filterCount];
static void stop(Filter *f) {
    if (!f->pid) return;
    close(f->fd);
    kill(f->pid, SIGKILL);
    while (waitpid(f->pid, NULL, 0) < 0 && errno == EINTR) {}
    f->pid = 0;
}
void iso_filters_close(void) {
    for (int i = 0; i < filterCount; ++i) stop(&filters[i]);
}

static void deadline(int fd, int ms) {
    struct timeval tv = { ms/1000, (ms%1000)*1000 };
    setsockopt(fd, SOL_SOCKET, SO_RCVTIMEO, &tv, sizeof tv);
    setsockopt(fd, SOL_SOCKET, SO_SNDTIMEO, &tv, sizeof tv);
}
bool iso_filter_open(uint32_t index, const uint8_t *data, size_t n, const uint8_t *params, size_t m) {
    if (index >= filterCount || !n || n > (16u<<20) || !m || m > 65536) return false;
    Filter *f = &filters[index];
    stop(f);
    char path[4096];
    uint32_t cap = sizeof path;
    int pair[2];
    if (_NSGetExecutablePath(path, &cap) || socketpair(AF_UNIX, SOCK_STREAM, 0, pair)) return false;
    @autoreleasepool {
        char resolved[PATH_MAX];
        NSString *exe = realpath(path, resolved) ? [NSString stringWithUTF8String:resolved]
            : [[NSString stringWithUTF8String:path] stringByResolvingSymlinksInPath];
        NSString *escaped = [[exe stringByReplacingOccurrencesOfString:@"\\" withString:@"\\\\"]
            stringByReplacingOccurrencesOfString:@"\"" withString:@"\\\""];
        NSString *policy = [NSString stringWithFormat:
            @"(version 1)\n(allow default)\n(deny network*)\n"
             "(deny file-write* file-link)\n(allow file-write* (literal \"/dev/null\"))\n"
             "(deny file-read* (subpath \"/Users\") (subpath \"/Volumes\") (subpath \"/private/tmp\")"
             " (subpath \"/private/var\") (subpath \"/private/etc\"))\n"
             "(allow file-read-metadata)\n"
             "(allow file-read* (literal \"%@\") (subpath \"/System\") (subpath \"/usr\")"
             " (subpath \"/dev\") (literal \"/private/etc/localtime\")"
             " (subpath \"/private/var/db/timezone\") (subpath \"/private/var/db/dyld\"))\n"
             "(deny process-exec*)\n(allow process-exec* (literal \"%@\"))\n"
             "(deny signal process-info* (target others))\n", escaped, escaped];
        char *args[] = {"/usr/bin/sandbox-exec", "-p", (char *)policy.UTF8String, (char *)exe.fileSystemRepresentation, "--audio-component", NULL};
        char *env[] = {"ISOCAST_SECRET_STORE=file", NULL};
        pid_t pid = 0;
        posix_spawnattr_t attr;
        posix_spawn_file_actions_t fa;
        posix_spawnattr_init(&attr);
        posix_spawn_file_actions_init(&fa);
        int rc = posix_spawnattr_setflags(&attr, POSIX_SPAWN_CLOEXEC_DEFAULT) ||
            posix_spawn_file_actions_adddup2(&fa, pair[1], 0) ||
            posix_spawn_file_actions_adddup2(&fa, pair[1], 1) ||
            posix_spawn(&pid, args[0], &fa, &attr, args, env);
        posix_spawnattr_destroy(&attr);
        posix_spawn_file_actions_destroy(&fa);
        close(pair[1]);
        if (rc) { close(pair[0]); return false; }
        *f = (Filter){pair[0],pid};
    }
    deadline(f->fd, 1500);
    uint32_t size = (uint32_t)n, len = (uint32_t)m;
    uint8_t ok = 0;
    if (!transfer(f->fd, &size, 4, true) || !transfer(f->fd, (void *)data, n, true) ||
        !transfer(f->fd, &len, 4, true) || !transfer(f->fd, (void *)params, m, true) ||
        !transfer(f->fd, &ok, 1, false) || !ok) { stop(f); return false; }
    deadline(f->fd, 200);
    return true;
}

void iso_filter_pcm(uint32_t index, float *block, size_t n) {
    if (index >= filterCount || n != 128) return;
    Filter *f = &filters[index];
    if (!f->pid) return;
    float out[128];
    if (!transfer(f->fd, block, sizeof out, true) || !transfer(f->fd, out, sizeof out, false)) { stop(f); return; }
    for (size_t i = 0; i < n; ++i) {
        float v = out[i];
        if (!isfinite(v) || fabsf(v) > 64.0f) { stop(f); return; }
        if (fabsf(v) < 1e-30f) out[i] = 0.0f;
    }
    memcpy(block, out, sizeof out);
}
