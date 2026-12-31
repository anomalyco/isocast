// A filter guest runs in another instance of this binary. One private
// socket carries only the module, parameters and mono PCM. A stalled guest
// loses its socket and is reaped; it can't wedge the recording thread.
#import <Foundation/Foundation.h>
#import <JavaScriptCore/JavaScriptCore.h>
#include <mach/mach.h>
#include <mach-o/dyld.h>
#include <math.h>
#include <pthread.h>
#include <pthread/qos.h>
#include <spawn.h>
#include <stdatomic.h>
#include <sys/resource.h>
#include <sys/socket.h>
#include "../../../pkg/reactor/posix/recv_bytes.h"
#include <sys/wait.h>
#include <time.h>
#include <unistd.h>

enum {
    WASM_MAX_PAGES = 1024u,              // 64 MiB (1024 * 64 KiB)
    WASM_MAX_TABLES = 64u,
    WASM_MAX_TABLE_ENTRIES = 65536u,
    GUEST_FOOTPRINT_LIMIT = 200u << 20   // Hard physical footprint ceiling (keeps burst peak near 256 MiB)
};

static bool transfer(int fd, void *buf, size_t n, bool send) {
    uint8_t *cursor = buf;
    while (n) {
        ssize_t k = send ? write(fd, cursor, n) : blood_recv_bytes(fd, cursor, n, 0);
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

static bool read_leb_u32(const uint8_t *p, size_t *pos, size_t end, uint32_t *out) {
    uint32_t value = 0;
    for (int shift = 0; shift <= 28; shift += 7) {
        if (*pos >= end) return false;
        uint8_t b = p[(*pos)++];
        if (shift == 28 && (b & 0xf0)) return false;
        value |= (uint32_t)(b & 0x7f) << shift;
        if (!(b & 0x80)) { *out = value; return true; }
    }
    return false;
}

static size_t write_leb_u32(uint8_t *out, uint32_t v) {
    size_t n = 0;
    do {
        uint8_t b = (uint8_t)(v & 0x7f);
        v >>= 7;
        if (v) b |= 0x80;
        out[n++] = b;
    } while (v);
    return n;
}

// Canonical ABI for the first core module of a self-contained audio-filter
// component. The sole supported import is the untrusted guest log sink.
static NSData *core(NSData *component) {
    const uint8_t *p = component.bytes;
    size_t size = component.length;
    if (size < 8 || memcmp(p, "\0asm", 4)) return nil;
    if (p[4] == 1 && p[5] == 0 && p[6] == 0 && p[7] == 0) return component;
    if (p[4] != 13) return nil;
    size_t i = 8;
    while (i < size) {
        uint8_t section = p[i++];
        uint32_t n = 0;
        if (!read_leb_u32(p, &i, size, &n) || n > size - i) return nil;
        if (section == 1) return [component subdataWithRange:NSMakeRange(i, n)];
        i += n;
    }
    return nil;
}

// Enforce a single bounded 32-bit Wasm memory (initial <= 1024, max <= 1024
// pages) and bounded 32-bit tables (total initial/max entries <= 65536) BEFORE
// instantiation. Rejects imported memories/tables/globals/tags, multi-memory,
// memory64, table64, shared memories, unbounded tables and excessive bounds.
// For a compliant module with absent memory max (flags == 0, initial <= 1024),
// patches section 5 to enforce max = 1024 pages in the Wasm engine itself.
static NSData *prepare_bounded_wasm_module(NSData *mod) {
    const uint8_t *p = mod.bytes;
    size_t size = mod.length, i = 8;
    if (size < 8 || memcmp(p, "\0asm", 4) ||
        p[4] != 1 || p[5] != 0 || p[6] != 0 || p[7] != 0) return nil;

    bool seen_mem = false;
    bool seen_table = false;
    bool needs_patch = false;
    size_t mem_sec_start = 0, mem_sec_end = 0;
    uint32_t mem_initial = 0;

    while (i < size) {
        size_t sec_start = i;
        uint8_t sec = p[i++];
        uint32_t n = 0;
        if (!read_leb_u32(p, &i, size, &n) || n > size - i) return nil;
        size_t end = i + n;

        if (sec == 2) {
            // Import section: reject imported memories, tables, globals, tags.
            size_t j = i;
            uint32_t count = 0;
            if (!read_leb_u32(p, &j, end, &count)) return nil;
            for (uint32_t k = 0; k < count; ++k) {
                uint32_t mlen = 0, flen = 0;
                if (!read_leb_u32(p, &j, end, &mlen) || mlen > end - j) return nil;
                j += mlen;
                if (!read_leb_u32(p, &j, end, &flen) || flen > end - j) return nil;
                j += flen;
                if (j >= end) return nil;
                uint8_t kind = p[j++];
                if (kind != 0x00) return nil; // Reject imported table (0x01), memory (0x02), etc.
                uint32_t typeidx = 0;
                if (!read_leb_u32(p, &j, end, &typeidx)) return nil;
            }
            if (j != end) return nil;
        } else if (sec == 4) {
            // Table section: reject table64, unbounded tables, GC init-expr tables,
            // and excessive cumulative table entries (> 65536).
            if (seen_table) return nil;
            seen_table = true;
            size_t j = i;
            uint32_t count = 0;
            if (!read_leb_u32(p, &j, end, &count) || count > WASM_MAX_TABLES) return nil;
            uint64_t total_initial = 0;
            uint64_t total_max = 0;
            for (uint32_t k = 0; k < count; ++k) {
                if (j >= end) return nil;
                uint8_t reftype = p[j++];
                if (reftype != 0x70 && reftype != 0x6f) return nil; // Only funcref/externref.
                if (j >= end) return nil;
                uint8_t flags = p[j++];
                if (flags != 0x01) return nil; // Require 32-bit table with explicit bounded max (rejects table64 & unbounded).
                uint32_t initial = 0, maximum = 0;
                if (!read_leb_u32(p, &j, end, &initial)) return nil;
                if (!read_leb_u32(p, &j, end, &maximum)) return nil;
                if (maximum < initial || maximum > WASM_MAX_TABLE_ENTRIES) return nil;
                total_initial += initial;
                total_max += maximum;
                if (total_initial > WASM_MAX_TABLE_ENTRIES || total_max > WASM_MAX_TABLE_ENTRIES) return nil;
            }
            if (j != end) return nil;
        } else if (sec == 5) {
            // Memory section: require exactly one 32-bit non-shared memory <= 1024 pages.
            if (seen_mem) return nil;
            seen_mem = true;
            size_t j = i;
            uint32_t count = 0;
            if (!read_leb_u32(p, &j, end, &count) || count != 1) return nil;
            if (j >= end) return nil;
            uint8_t flags = p[j++];
            if (flags != 0x00 && flags != 0x01) return nil; // Reject memory64, shared, custom page size.
            uint32_t initial = 0;
            if (!read_leb_u32(p, &j, end, &initial) || initial > WASM_MAX_PAGES) return nil;
            if (flags == 0x01) {
                uint32_t maximum = 0;
                if (!read_leb_u32(p, &j, end, &maximum)) return nil;
                if (maximum > WASM_MAX_PAGES || maximum < initial) return nil;
            } else {
                needs_patch = true;
                mem_sec_start = sec_start;
                mem_sec_end = end;
                mem_initial = initial;
            }
            if (j != end) return nil;
        }
        i = end;
    }

    if (i != size || !seen_mem) return nil;
    if (!needs_patch) return mod;

    uint8_t payload[16];
    size_t plen = 0;
    payload[plen++] = 0x01; // 1 memory
    payload[plen++] = 0x01; // 32-bit memory with explicit maximum
    plen += write_leb_u32(payload + plen, mem_initial);
    plen += write_leb_u32(payload + plen, WASM_MAX_PAGES);

    uint8_t header[8];
    size_t hlen = 0;
    header[hlen++] = 0x05; // Memory section id
    hlen += write_leb_u32(header + hlen, (uint32_t)plen);

    NSMutableData *patched = [NSMutableData dataWithCapacity:mem_sec_start + hlen + plen + (size - mem_sec_end)];
    [patched appendBytes:p length:mem_sec_start];
    [patched appendBytes:header length:hlen];
    [patched appendBytes:payload length:plen];
    [patched appendBytes:p + mem_sec_end length:size - mem_sec_end];
    return patched;
}

static void cap_rlimit(int resource, rlim_t limit) {
    struct rlimit rl;
    if (getrlimit(resource, &rl) != 0) return;
    if (rl.rlim_max != RLIM_INFINITY && limit > rl.rlim_max) limit = rl.rlim_max;
    rl.rlim_cur = limit;
    rl.rlim_max = limit;
    (void)setrlimit(resource, &rl);
}

static void apply_guest_rlimits(void) {
    cap_rlimit(RLIMIT_CORE, 0);
    cap_rlimit(RLIMIT_FSIZE, 0);
    cap_rlimit(RLIMIT_NOFILE, 64);
}

static bool guest_footprint_ok(void) {
    task_vm_info_data_t info;
    mach_msg_type_number_t count = TASK_VM_INFO_COUNT;
    if (task_info(mach_task_self(), TASK_VM_INFO, (task_info_t)&info, &count) != KERN_SUCCESS)
        return true;
    return info.phys_footprint <= (mach_vm_size_t)GUEST_FOOTPRINT_LIMIT;
}

static _Atomic bool g_watchdog_stop = false;

static void *guest_memory_watchdog(void *arg) {
    (void)arg;
    struct timespec ts = { .tv_sec = 0, .tv_nsec = 500000 }; // 0.5 ms
    while (!atomic_load_explicit(&g_watchdog_stop, memory_order_acquire)) {
        if (!guest_footprint_ok()) _exit(2);
        nanosleep(&ts, NULL);
    }
    return NULL;
}

static uint8_t run_guest_session(NSData *module, NSData *config) {
    @autoreleasepool {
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
        if (!ready.toBool || ctx.exception || !guest_footprint_ok()) return 1;
        float pcm[128];
        JSObjectRef buffer = JSObjectMakeTypedArrayWithBytesNoCopy(ref, kJSTypedArrayTypeFloat32Array,
            pcm, sizeof pcm, NULL, NULL, NULL);
        if (!buffer) return 1;
        ctx[@"pcm"] = [JSValue valueWithJSValueRef:buffer inContext:ctx];
        JSValue *fn = ctx[@"filter"];
        uint8_t ok = 1;
        if (!transfer(1, &ok, 1, true)) return 1;
        uint32_t blocks = 0;
        while (transfer(0, pcm, sizeof pcm, false)) {
            @autoreleasepool {
                if (![fn callWithArguments:@[]].toBool || ctx.exception) return 1;
                if ((++blocks & 63u) == 0 && !guest_footprint_ok()) return 1;
                if (!transfer(1, pcm, sizeof pcm, true)) return 1;
            }
        }
        return 0;
    }
}

uint8_t iso_filter_guest(void) {
    pthread_set_qos_class_self_np(QOS_CLASS_USER_INTERACTIVE, 0);
    apply_guest_rlimits();
    @autoreleasepool {
        NSData *raw = core(receive(16u << 20));
        NSData *config = receive(65536);
        __attribute__((objc_precise_lifetime)) NSData *module = raw ? prepare_bounded_wasm_module(raw) : nil;
        if (!module || !config) return 1;

        atomic_store_explicit(&g_watchdog_stop, false, memory_order_release);
        pthread_t watchdog = 0;
        if (pthread_create(&watchdog, NULL, guest_memory_watchdog, NULL) != 0) return 1;
        uint8_t status = run_guest_session(module, config);
        atomic_store_explicit(&g_watchdog_stop, true, memory_order_release);
        pthread_join(watchdog, NULL);
        return status;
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
    if (access("/usr/bin/sandbox-exec", X_OK) != 0) return false;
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
            @"(version 1)\n(allow default)\n(deny process-fork)\n(deny network*)\n"
             "(deny file-write* file-link)\n(allow file-write* (literal \"/dev/null\"))\n"
             "(deny file-read*)\n(allow file-read-metadata)\n"
             "(allow file-read* (literal \"/\") (literal \"%@\") (subpath \"/System\")"
             " (subpath \"/usr/lib\") (subpath \"/usr/share\") (subpath \"/dev\")"
             " (subpath \"/Library/Apple\") (literal \"/private/etc/localtime\")"
             " (subpath \"/private/var/db/timezone\") (subpath \"/private/var/db/dyld\"))\n"
             "(deny process-exec*)\n(allow process-exec* (literal \"%@\"))\n"
             "(deny signal process-info* (target others))\n", escaped, escaped];
        char *args[] = {"/usr/bin/sandbox-exec", "-p", (char *)policy.UTF8String, "--", (char *)exe.fileSystemRepresentation, "--audio-component", NULL};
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