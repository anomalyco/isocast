#ifdef __APPLE__
#define _DARWIN_C_SOURCE
#endif
#ifdef __linux__
#define _GNU_SOURCE
#else
#define _DEFAULT_SOURCE
#define _POSIX_C_SOURCE 200809L
#endif
#include <arpa/inet.h>
#include <errno.h>
#include <fcntl.h>
#include <ifaddrs.h>
#include <limits.h>
#include <net/if.h>
#include <netinet/in.h>
#include <signal.h>
#include <stdbool.h>
#include <stddef.h>
#include <stdint.h>
#include <stdio.h>
#include <string.h>
#include <sys/socket.h>
#include <sys/stat.h>
#include <unistd.h>

static volatile sig_atomic_t interrupted;

static void request_stop(int sig) {
    (void)sig;
    interrupted = 1;
}

/* The foreground command owns the remainder of this process's lifetime. */
int32_t ctl_record_signals(void) {
    struct sigaction action = {0};
    action.sa_handler = request_stop;
    action.sa_flags = SA_RESTART;
    sigemptyset(&action.sa_mask);
    return sigaction(SIGINT, &action, NULL) || sigaction(SIGTERM, &action, NULL);
}

int32_t ctl_record_interrupted(void) {
    return interrupted != 0;
}

static int copy_path(char *path, const char *src, size_t n) {
    if (!n || n >= PATH_MAX || memchr(src, 0, n)) return -1;
    memcpy(path, src, n);
    path[n] = 0;
    return 0;
}

/* Only ENOENT means "no identity". Check the opened inode, including when
 * the caller selected a custom path in a shared directory. */
static int private_key_fd(int fd) {
    struct stat st;
    return !fstat(fd, &st) && S_ISREG(st.st_mode) && st.st_uid == geteuid() &&
           st.st_nlink == 1 && (st.st_mode & 07777) == 0600;
}

int32_t ctl_key_read(const char *src, size_t n, uint8_t *out, size_t cap) {
    char path[PATH_MAX];
    if (copy_path(path, src, n)) return -1;
    int fd = open(path, O_RDONLY | O_CLOEXEC | O_NOFOLLOW | O_NONBLOCK);
    if (fd < 0) return errno == ENOENT ? 0 : -1;
    int32_t result = -1;
    if (private_key_fd(fd)) {
        size_t used = 0;
        while (used < cap) {
            ssize_t got = read(fd, out + used, cap - used);
            if (got < 0 && errno == EINTR) continue;
            if (got <= 0) {
                if (!got && used && used <= INT32_MAX) result = (int32_t)used;
                break;
            }
            used += (size_t)got;
        }
    }
    close(fd);
    return result;
}

/* Never replace an old key, even after an interrupted first write. */
int32_t ctl_key_create(const char *src, size_t n, const uint8_t *data, size_t len) {
    char path[PATH_MAX];
    if (copy_path(path, src, n)) return -1;
    int fd = open(path, O_WRONLY | O_CREAT | O_EXCL | O_NOFOLLOW | O_CLOEXEC, 0600);
    if (fd < 0) return -1;
    int ok = private_key_fd(fd);
    while (ok && len) {
        ssize_t written = write(fd, data, len);
        if (written < 0 && errno == EINTR) continue;
        if (written <= 0) { ok = 0; break; }
        data += written;
        len -= (size_t)written;
    }
    if (ok) ok = !fsync(fd);
    return close(fd) == 0 && ok ? 0 : -1;
}

static int write_fd_bytes(int fd, const uint8_t *data, size_t len) {
    while (len) {
        ssize_t written = write(fd, data, len);
        if (written < 0 && errno == EINTR) continue;
        if (written <= 0) return -1;
        data += written;
        len -= (size_t)written;
    }
    return 0;
}

static size_t fmt_u64_hex(uint64_t v, char *out) {
    static const char hex[] = "0123456789abcdef";
    for (int i = 15; i >= 0; --i) { out[i] = hex[v & 15u]; v >>= 4; }
    return 16u;
}

/* Write a regular output file without following symlinks. Explicit replacement
 * writes to a sibling temporary file and renames atomically so a failed write
 * preserves the previous file. Returns 0 on success, -2 when create_new is set
 * and the entry exists, -3 for symlinks/non-regular files, or -1 on I/O error. */
int32_t ctl_file_write(const char *src, size_t n, const uint8_t *data, size_t len, int32_t create_new) {
    char path[PATH_MAX];
    if (copy_path(path, src, n)) return -1;
    if (create_new) {
        int fd = open(path, O_WRONLY | O_CREAT | O_EXCL | O_NOFOLLOW | O_CLOEXEC, 0666);
        if (fd < 0) {
            if (errno == EEXIST || errno == ELOOP) return -2;
            if (errno == EISDIR) return -3;
            return -1;
        }
        struct stat st;
        if (fstat(fd, &st) != 0 || !S_ISREG(st.st_mode)) {
            close(fd);
            unlink(path);
            return -3;
        }
        int ok = write_fd_bytes(fd, data, len) == 0;
        if (close(fd) != 0) ok = 0;
        if (!ok) { unlink(path); return -1; }
        return 0;
    }
    struct stat st;
    int has_mode = 0;
    mode_t old_mode = 0;
    if (lstat(path, &st) == 0) {
        if (S_ISLNK(st.st_mode) || !S_ISREG(st.st_mode)) return -3;
        has_mode = 1;
        old_mode = st.st_mode & 0777;
    } else if (errno != ENOENT) {
        return -1;
    }
    const char *slash = strrchr(path, '/');
    size_t dir_len = slash ? (size_t)(slash - path + 1) : 0u;
    static uint64_t seq = 0;
    char tmp[PATH_MAX];
    int fd = -1;
    mode_t open_mode = has_mode ? 0600 : 0666;
    for (uint64_t attempt = 0; attempt < 32 && dir_len + 36u < sizeof(tmp); ++attempt) {
        uint64_t tag = ((uint64_t)(uint32_t)getpid() << 32) ^ (++seq) ^ (attempt << 16);
        memcpy(tmp, path, dir_len);
        memcpy(tmp + dir_len, ".iso-", 5u);
        size_t pos = dir_len + 5u + fmt_u64_hex(tag, tmp + dir_len + 5u);
        memcpy(tmp + pos, ".tmp", 5u);
        fd = open(tmp, O_WRONLY | O_CREAT | O_EXCL | O_NOFOLLOW | O_CLOEXEC, open_mode);
        if (fd >= 0) break;
        if (errno != EEXIST) break;
    }
    if (fd < 0) return -1;
    int ok = (!has_mode || fchmod(fd, old_mode) == 0) && write_fd_bytes(fd, data, len) == 0;
    if (close(fd) != 0) ok = 0;
    if (!ok) { unlink(tmp); return -1; }
    if (lstat(path, &st) == 0 && (S_ISLNK(st.st_mode) || !S_ISREG(st.st_mode))) {
        unlink(tmp);
        return -3;
    }
    if (rename(tmp, path) != 0) {
        unlink(tmp);
        return -1;
    }
    return 0;
}

static uint8_t ipv4_prefix_bits(const uint8_t *mask, size_t len) {
    uint8_t bits = 0;
    for (size_t i = 0; i < len * 8u; ++i) {
        if (!(mask[i / 8u] & (0x80u >> (i % 8u)))) continue;
        if (i != bits) return 0;
        ++bits;
    }
    return bits;
}

/* Return active IPv4 interface prefixes as 5-byte records: [ip0..3, prefix_bits]. */
int32_t ctl_local_v4_nets(uint8_t *out, size_t cap) {
    if (!out || cap < 5) return 0;
    struct ifaddrs *head = NULL;
    if (getifaddrs(&head) != 0) return 0;
    size_t max_rows = cap / 5u;
    size_t count = 0;
    for (const struct ifaddrs *p = head; p && count < max_rows; p = p->ifa_next) {
        const struct sockaddr *a = p->ifa_addr;
        const struct sockaddr *m = p->ifa_netmask;
        if (!(p->ifa_flags & IFF_UP) || !a || !m) continue;
#ifdef __APPLE__
        if (a->sa_len < 2 || m->sa_len < 2) continue;
#endif
        if (a->sa_family != AF_INET) continue;
        if (m->sa_family && m->sa_family != AF_INET) continue;
        size_t off = offsetof(struct sockaddr_in, sin_addr);
        size_t mask_len = 4u;
#ifdef __APPLE__
        if (a->sa_len < off + 4u || m->sa_len <= off) continue;
        if (m->sa_len < off + 4u) mask_len = (size_t)m->sa_len - off;
#endif
        uint8_t bits = ipv4_prefix_bits((const uint8_t *)m + off, mask_len);
        if (!bits) continue;
        memcpy(out + count * 5u, (const uint8_t *)a + off, 4u);
        out[count * 5u + 4u] = bits;
        ++count;
    }
    freeifaddrs(head);
    return (int32_t)count;
}

int32_t ctl_mdns_enable_ttl(int32_t fd) {
    int one = 1;
    return setsockopt(fd, IPPROTO_IP, IP_RECVTTL, &one, sizeof(one)) == 0 ? 0 : -1;
}

/* Receive one IPv4 mDNS datagram along with source IP, port and IP TTL in meta[8]. */
int64_t ctl_mdns_recv(int32_t fd, uint8_t *buf, size_t cap, uint8_t *meta, size_t meta_cap) {
    if (!buf || !cap || !meta || meta_cap < 8u) return -2;
    struct sockaddr_in src;
    memset(&src, 0, sizeof(src));
    struct iovec iov;
    iov.iov_base = buf;
    iov.iov_len = cap;
    union {
        struct cmsghdr align;
        uint8_t bytes[128];
    } ctrl;
    memset(&ctrl, 0, sizeof(ctrl));
    struct msghdr msg;
    memset(&msg, 0, sizeof(msg));
    msg.msg_name = &src;
    msg.msg_namelen = sizeof(src);
    msg.msg_iov = &iov;
    msg.msg_iovlen = 1;
    msg.msg_control = ctrl.bytes;
    msg.msg_controllen = sizeof(ctrl.bytes);
    ssize_t got = recvmsg(fd, &msg, 0);
    if (got < 0) {
        if (errno == EINTR || errno == EAGAIN || errno == EWOULDBLOCK) return -1;
        return -2;
    }
    if (msg.msg_flags & MSG_TRUNC) return -1;
    memset(meta, 0, 8u);
    if ((size_t)msg.msg_namelen >= sizeof(struct sockaddr_in) && src.sin_family == AF_INET) {
        memcpy(meta, &src.sin_addr, 4u);
        uint16_t port = ntohs(src.sin_port);
        meta[4] = (uint8_t)(port >> 8);
        meta[5] = (uint8_t)(port & 0xffu);
    }
    for (struct cmsghdr *c = CMSG_FIRSTHDR(&msg); c != NULL; c = CMSG_NXTHDR(&msg, c)) {
        if (c->cmsg_level != IPPROTO_IP) continue;
#ifdef __APPLE__
        if (c->cmsg_type != IP_RECVTTL && c->cmsg_type != IP_TTL) continue;
#else
        if (c->cmsg_type != IP_TTL) continue;
#endif
        if ((size_t)c->cmsg_len >= (size_t)CMSG_LEN(sizeof(int))) {
            int v = 0;
            memcpy(&v, CMSG_DATA(c), sizeof(v));
            if (v >= 0 && v <= 255) { meta[6] = 1; meta[7] = (uint8_t)v; }
        } else if ((size_t)c->cmsg_len >= (size_t)CMSG_LEN(1)) {
            uint8_t v = 0;
            memcpy(&v, CMSG_DATA(c), 1u);
            meta[6] = 1;
            meta[7] = v;
        }
    }
    return (int64_t)got;
}

#ifdef __APPLE__
/* Blood 0.0.28's directory iterator imports a private Darwin symbol.
 * Use public libSystem directory APIs on macOS, including tree cleanup. */
#include <arpa/inet.h>
#include <dirent.h>
#include <dlfcn.h>
#include <dns_sd.h>
#include <mach/mach.h>
#include <removefile.h>
#include <servers/bootstrap.h>

int64_t ctl_log_names(const char *src, size_t n, uint8_t *out, size_t cap) {
    char path[PATH_MAX];
    if (copy_path(path, src, n)) return -1;
    DIR *dir = opendir(path);
    if (!dir) return errno == ENOENT ? 0 : -1;
    size_t used = 0;
    int64_t result;
    for (;;) {
        errno = 0;
        struct dirent *e = readdir(dir);
        if (!e) { result = errno ? -1 : (int64_t)used; break; }
        const char *ext = strrchr(e->d_name, '.');
        if (!ext || (strcmp(ext, ".run") && strcmp(ext, ".jsonl"))) continue;
        size_t bytes = strlen(e->d_name) + 1;
        if (bytes > cap - used) { result = -2; break; }
        memcpy(out + used, e->d_name, bytes);
        used += bytes;
    }
    closedir(dir);
    return result;
}

int32_t ctl_remove_workspace(const char *src, size_t n) {
    char path[PATH_MAX];
    if (copy_path(path, src, n)) return -1;
    return removefile(path, NULL, REMOVEFILE_RECURSIVE);
}

static DNSServiceRef g_mdns_ref;

void ctl_mdns_unregister(void) {
    if (g_mdns_ref) {
        DNSServiceRefDeallocate(g_mdns_ref);
        g_mdns_ref = NULL;
    }
}

int32_t ctl_mdns_register(const char *name, size_t name_len, uint16_t port,
                          const char *id, size_t id_len) {
    if (!name || !name_len || name_len > 63 || memchr(name, 0, name_len)) return -1;
    if (!id || id_len > 200 || memchr(id, 0, id_len)) return -1;
    ctl_mdns_unregister();
    char cname[64];
    memcpy(cname, name, name_len);
    cname[name_len] = '\0';
    TXTRecordRef txt;
    TXTRecordCreate(&txt, 0, NULL);
    DNSServiceErrorType err = TXTRecordSetValue(&txt, "id", (uint8_t)id_len, id);
    if (err == kDNSServiceErr_NoError) err = TXTRecordSetValue(&txt, "proto", 1, "2");
    if (err == kDNSServiceErr_NoError) err = TXTRecordSetValue(&txt, "name", (uint8_t)name_len, name);
    if (err == kDNSServiceErr_NoError) {
        err = DNSServiceRegister(&g_mdns_ref, 0, 0, cname, "_isocast._tcp", NULL, NULL,
                                 htons(port), TXTRecordGetLength(&txt), TXTRecordGetBytesPtr(&txt),
                                 NULL, NULL);
    }
    TXTRecordDeallocate(&txt);
    if (err != kDNSServiceErr_NoError) {
        ctl_mdns_unregister();
        return -1;
    }
    return 0;
}

/* Native shared_frames ring reader on macOS. IOSurface is loaded lazily via
 * dlopen so isocast-ctl keeps its minimal link-time framework set. */
enum {
    CTL_RING_SLOTS = 8,
    CTL_RING_MAX_SIDE = 8192,
    CTL_MSG_REQUEST = 0x1500ca51,
    CTL_MSG_REPLY = 0x1500ca52,
    CTL_MSG_REFUSED = 0x1500ca53,
    CTL_FMT_RGBA = 0x52474241u,
    CTL_FMT_BGRA = 0x42475241u,
    CTL_IOSURF_LOCK_RO = 0x00000001u,
};

typedef struct {
    mach_msg_header_t header;
    uint8_t token[16];
} CtlRingReq;

typedef struct {
    mach_msg_header_t header;
    mach_msg_body_t body;
    mach_msg_port_descriptor_t ports[CTL_RING_SLOTS];
} CtlRingRep;

typedef struct {
    CtlRingRep reply;
    mach_msg_trailer_t trailer;
    uint8_t spare[64];
} CtlRingRepBuf;

_Static_assert(sizeof(CtlRingReq) == sizeof(mach_msg_header_t) + 16, "CtlRingReq layout");
_Static_assert(offsetof(CtlRingRep, ports) == sizeof(mach_msg_header_t) + sizeof(mach_msg_body_t), "CtlRingRep layout");

typedef void *(*fn_iosurf_lookup)(mach_port_t);
typedef size_t (*fn_iosurf_dim)(void *);
typedef uint32_t (*fn_iosurf_fmt)(void *);
typedef int32_t (*fn_iosurf_lock)(void *, uint32_t, uint32_t *);
typedef void *(*fn_iosurf_base)(void *);
typedef void (*fn_cf_release)(void *);

static struct {
    bool loaded;
    fn_iosurf_lookup lookup;
    fn_iosurf_dim width;
    fn_iosurf_dim height;
    fn_iosurf_dim bpr;
    fn_iosurf_dim planes;
    fn_iosurf_fmt format;
    fn_iosurf_lock lock;
    fn_iosurf_lock unlock;
    fn_iosurf_base base;
    fn_cf_release release;
} g_iosurf;

static void *g_ring_surf[CTL_RING_SLOTS];
static uint32_t g_ring_count;
static uint32_t g_ring_w;
static uint32_t g_ring_h;
static uint32_t g_ring_bgra;

static bool load_sym(void *lib, const char *name, void *dst) {
    void *sym = dlsym(lib, name);
    if (!sym) return false;
    memcpy(dst, &sym, sizeof sym);
    return true;
}

static bool load_iosurf(void) {
    if (g_iosurf.loaded) return true;
    void *io = dlopen("/System/Library/Frameworks/IOSurface.framework/IOSurface", RTLD_LAZY | RTLD_LOCAL);
    void *cf = dlopen("/System/Library/Frameworks/CoreFoundation.framework/CoreFoundation", RTLD_LAZY | RTLD_LOCAL);
    if (!io || !cf) return false;
    bool ok =
        load_sym(io, "IOSurfaceLookupFromMachPort", &g_iosurf.lookup) &&
        load_sym(io, "IOSurfaceGetWidth", &g_iosurf.width) &&
        load_sym(io, "IOSurfaceGetHeight", &g_iosurf.height) &&
        load_sym(io, "IOSurfaceGetBytesPerRow", &g_iosurf.bpr) &&
        load_sym(io, "IOSurfaceGetPlaneCount", &g_iosurf.planes) &&
        load_sym(io, "IOSurfaceGetPixelFormat", &g_iosurf.format) &&
        load_sym(io, "IOSurfaceLock", &g_iosurf.lock) &&
        load_sym(io, "IOSurfaceUnlock", &g_iosurf.unlock) &&
        load_sym(io, "IOSurfaceGetBaseAddress", &g_iosurf.base) &&
        load_sym(cf, "CFRelease", &g_iosurf.release);
    g_iosurf.loaded = ok;
    return ok;
}

void ctl_shared_close(void) {
    if (g_iosurf.loaded) {
        for (uint32_t i = 0; i < g_ring_count && i < CTL_RING_SLOTS; ++i) {
            if (g_ring_surf[i]) {
                g_iosurf.release(g_ring_surf[i]);
                g_ring_surf[i] = NULL;
            }
        }
    }
    g_ring_count = 0;
    g_ring_w = 0;
    g_ring_h = 0;
    g_ring_bgra = 0;
}

int32_t ctl_shared_open(const char *service, size_t service_len,
                        const uint8_t *token, size_t token_len,
                        uint32_t slots, uint32_t is_bgra,
                        uint32_t *out_meta, size_t out_meta_len) {
    (void)is_bgra;
    if (!service || !service_len || service_len >= 256 || memchr(service, 0, service_len)) return -1;
    if (!token || token_len != 16 || !slots || slots > CTL_RING_SLOTS) return -1;
    if (!out_meta || out_meta_len < 3) return -1;
    if (!load_iosurf()) return -1;

    char svc[256];
    memcpy(svc, service, service_len);
    svc[service_len] = '\0';

    mach_port_t server = MACH_PORT_NULL;
    kern_return_t kr = bootstrap_look_up(bootstrap_port, svc, &server);
    if (kr != KERN_SUCCESS || !MACH_PORT_VALID(server)) {
        if (server != MACH_PORT_NULL) mach_port_deallocate(mach_task_self(), server);
        return -1;
    }

    mach_port_t reply_port = MACH_PORT_NULL;
    if (mach_port_allocate(mach_task_self(), MACH_PORT_RIGHT_RECEIVE, &reply_port) != KERN_SUCCESS) {
        mach_port_deallocate(mach_task_self(), server);
        return -1;
    }

    int32_t rc = 0;
    CtlRingReq req;
    memset(&req, 0, sizeof req);
    req.header.msgh_bits = MACH_MSGH_BITS(MACH_MSG_TYPE_COPY_SEND, MACH_MSG_TYPE_MAKE_SEND_ONCE);
    req.header.msgh_size = (mach_msg_size_t)sizeof req;
    req.header.msgh_remote_port = server;
    req.header.msgh_local_port = reply_port;
    req.header.msgh_id = CTL_MSG_REQUEST;
    memcpy(req.token, token, 16);

    mach_msg_return_t mr = mach_msg(&req.header, MACH_SEND_MSG | MACH_SEND_TIMEOUT,
                                    (mach_msg_size_t)sizeof req, 0, MACH_PORT_NULL,
                                    5000, MACH_PORT_NULL);
    if (mr == MACH_SEND_TIMED_OUT) { rc = -2; goto done; }
    if (mr != MACH_MSG_SUCCESS) { rc = -1; goto done; }

    CtlRingRepBuf buf;
    memset(&buf, 0, sizeof buf);
    mr = mach_msg(&buf.reply.header, MACH_RCV_MSG | MACH_RCV_TIMEOUT,
                  0, (mach_msg_size_t)sizeof buf, reply_port,
                  5000, MACH_PORT_NULL);
    if (mr == MACH_RCV_TIMED_OUT) { rc = -2; goto done; }
    if (mr != MACH_MSG_SUCCESS) { rc = -1; goto done; }

    mach_msg_header_t hdr = buf.reply.header;
    bool complex = (hdr.msgh_bits & MACH_MSGH_BITS_COMPLEX) != 0;
    if (hdr.msgh_id == CTL_MSG_REFUSED) {
        if (complex || hdr.msgh_remote_port != MACH_PORT_NULL) mach_msg_destroy(&buf.reply.header);
        rc = -3;
        goto done;
    }

    const size_t min_size = sizeof(mach_msg_header_t) + sizeof(mach_msg_body_t);
    if (hdr.msgh_id != CTL_MSG_REPLY || !complex || (size_t)hdr.msgh_size < min_size ||
        buf.reply.body.msgh_descriptor_count != slots) {
        mach_msg_destroy(&buf.reply.header);
        rc = -4;
        goto done;
    }
    if ((size_t)hdr.msgh_size != min_size + (size_t)slots * sizeof(mach_msg_port_descriptor_t)) {
        mach_msg_destroy(&buf.reply.header);
        rc = -4;
        goto done;
    }
    for (uint32_t i = 0; i < slots; ++i) {
        mach_msg_port_descriptor_t d = buf.reply.ports[i];
        if (d.type != MACH_MSG_PORT_DESCRIPTOR ||
            d.disposition != MACH_MSG_TYPE_PORT_SEND ||
            !MACH_PORT_VALID(d.name)) {
            mach_msg_destroy(&buf.reply.header);
            rc = -4;
            goto done;
        }
    }

    void *refs[CTL_RING_SLOTS] = {NULL};
    uint32_t w0 = 0, h0 = 0, fmt0 = 0;
    for (uint32_t i = 0; i < slots; ++i) {
        void *s = g_iosurf.lookup(buf.reply.ports[i].name);
        if (!s) { rc = -4; break; }
        refs[i] = s;
        size_t w = g_iosurf.width(s);
        size_t h = g_iosurf.height(s);
        size_t planes = g_iosurf.planes(s);
        uint32_t fmt = g_iosurf.format(s);
        if (!w || !h || w > CTL_RING_MAX_SIDE || h > CTL_RING_MAX_SIDE || planes > 1 ||
            (fmt != CTL_FMT_BGRA && fmt != CTL_FMT_RGBA)) {
            rc = -4;
            break;
        }
        if (i == 0) { w0 = (uint32_t)w; h0 = (uint32_t)h; fmt0 = fmt; }
        else if ((uint32_t)w != w0 || (uint32_t)h != h0 || fmt != fmt0) { rc = -4; break; }
    }
    mach_msg_destroy(&buf.reply.header);

    if (rc != 0) {
        for (uint32_t i = 0; i < slots; ++i) {
            if (refs[i]) g_iosurf.release(refs[i]);
        }
        goto done;
    }

    ctl_shared_close();
    for (uint32_t i = 0; i < slots; ++i) g_ring_surf[i] = refs[i];
    g_ring_count = slots;
    g_ring_w = w0;
    g_ring_h = h0;
    g_ring_bgra = (fmt0 == CTL_FMT_BGRA) ? 1u : 0u;
    out_meta[0] = w0;
    out_meta[1] = h0;
    out_meta[2] = g_ring_bgra;

done:
    mach_port_mod_refs(mach_task_self(), reply_port, MACH_PORT_RIGHT_RECEIVE, -1);
    mach_port_deallocate(mach_task_self(), server);
    return rc;
}

int32_t ctl_shared_sample(uint32_t slot, const uint32_t *coords, size_t coords_len,
                          uint8_t *out_rgba, size_t out_rgba_len) {
    if (!g_iosurf.loaded || slot >= g_ring_count || !g_ring_surf[slot]) return -1;
    if ((coords_len & 1u) != 0) return -1;
    size_t count = coords_len / 2u;
    if (count == 0) return 0;
    if (!coords || !out_rgba || out_rgba_len < count * 4u) return -1;

    void *s = g_ring_surf[slot];
    if (g_iosurf.lock(s, CTL_IOSURF_LOCK_RO, NULL) != 0) return -1;
    const uint8_t *base = (const uint8_t *)g_iosurf.base(s);
    size_t bpr = g_iosurf.bpr(s);
    int32_t rc = 0;
    if (!base || bpr < (size_t)g_ring_w * 4u) {
        rc = -1;
    } else {
        for (size_t i = 0; i < count; ++i) {
            uint32_t x = coords[i * 2u];
            uint32_t y = coords[i * 2u + 1u];
            if (x >= g_ring_w || y >= g_ring_h) { rc = -1; break; }
            const uint8_t *p = base + (size_t)y * bpr + (size_t)x * 4u;
            if (g_ring_bgra) {
                out_rgba[i * 4u + 0u] = p[2];
                out_rgba[i * 4u + 1u] = p[1];
                out_rgba[i * 4u + 2u] = p[0];
                out_rgba[i * 4u + 3u] = p[3];
            } else {
                out_rgba[i * 4u + 0u] = p[0];
                out_rgba[i * 4u + 1u] = p[1];
                out_rgba[i * 4u + 2u] = p[2];
                out_rgba[i * 4u + 3u] = p[3];
            }
        }
    }
    (void)g_iosurf.unlock(s, CTL_IOSURF_LOCK_RO, NULL);
    return rc;
}

#elif defined(__linux__)
#include <sys/mman.h>
#include <sys/socket.h>
#include <sys/time.h>
#include <sys/un.h>

enum {
    CTL_RING_SLOTS = 8,
    CTL_RING_MAX_SIDE = 8192,
};

typedef struct {
    int fd;
    uint32_t w;
    uint32_t h;
    uint8_t *map;
    size_t len;
} CtlMemSlot;

static CtlMemSlot g_ring_slots[CTL_RING_SLOTS];
static uint32_t g_ring_count;
static uint32_t g_ring_w;
static uint32_t g_ring_h;
static uint32_t g_ring_bgra;

static void drop_mem_slots(CtlMemSlot *ring) {
    for (unsigned i = 0; i < CTL_RING_SLOTS; ++i) {
        if (ring[i].map) munmap(ring[i].map, ring[i].len);
        if (ring[i].fd >= 0) close(ring[i].fd);
        ring[i].fd = -1;
        ring[i].w = 0;
        ring[i].h = 0;
        ring[i].map = NULL;
        ring[i].len = 0;
    }
}

void ctl_shared_close(void) {
    if (g_ring_count > 0) drop_mem_slots(g_ring_slots);
    g_ring_count = 0;
    g_ring_w = 0;
    g_ring_h = 0;
    g_ring_bgra = 0;
}

static uint32_t rd_u32_le(const uint8_t *p) {
    return (uint32_t)p[0] | ((uint32_t)p[1] << 8) | ((uint32_t)p[2] << 16) | ((uint32_t)p[3] << 24);
}

int32_t ctl_shared_open(const char *service, size_t service_len,
                        const uint8_t *token, size_t token_len,
                        uint32_t slots, uint32_t is_bgra,
                        uint32_t *out_meta, size_t out_meta_len) {
    if (!service || service_len < 2 || service[0] != '@' || memchr(service, 0, service_len)) return -1;
    if (!token || token_len != 16 || !slots || slots > CTL_RING_SLOTS) return -1;
    if (!out_meta || out_meta_len < 3) return -1;

    struct sockaddr_un addr;
    memset(&addr, 0, sizeof addr);
    if (service_len >= sizeof addr.sun_path) return -1;
    addr.sun_family = AF_UNIX;
    addr.sun_path[0] = '\0';
    memcpy(addr.sun_path + 1, service + 1, service_len - 1);
    socklen_t alen = (socklen_t)(offsetof(struct sockaddr_un, sun_path) + service_len);

    int fd = socket(AF_UNIX, SOCK_STREAM | SOCK_CLOEXEC, 0);
    if (fd < 0) return -1;
    struct timeval tv = { .tv_sec = 5, .tv_usec = 0 };
    struct ucred cred;
    socklen_t clen = sizeof cred;
    if (setsockopt(fd, SOL_SOCKET, SO_RCVTIMEO, &tv, sizeof tv) != 0 ||
        setsockopt(fd, SOL_SOCKET, SO_SNDTIMEO, &tv, sizeof tv) != 0 ||
        connect(fd, (const struct sockaddr *)&addr, alen) != 0 ||
        getsockopt(fd, SOL_SOCKET, SO_PEERCRED, &cred, &clen) != 0 ||
        clen != sizeof cred || cred.uid != geteuid()) {
        close(fd);
        return -1;
    }

    size_t sent = 0;
    while (sent < 16) {
        ssize_t w = send(fd, token + sent, 16u - sent, MSG_NOSIGNAL);
        if (w < 0 && errno == EINTR) continue;
        if (w <= 0) {
            int err = (w < 0) ? errno : 0;
            close(fd);
            return (err == EAGAIN || err == EWOULDBLOCK) ? -2 : -1;
        }
        sent += (size_t)w;
    }

    uint8_t hdr[4 + CTL_RING_SLOTS * 8];
    struct iovec iov = { .iov_base = hdr, .iov_len = sizeof hdr };
    union {
        struct cmsghdr align;
        uint8_t buf[CMSG_SPACE(sizeof(int) * CTL_RING_SLOTS)];
    } ctrl;
    memset(&ctrl, 0, sizeof ctrl);
    struct msghdr msg;
    memset(&msg, 0, sizeof msg);
    msg.msg_iov = &iov;
    msg.msg_iovlen = 1;
    msg.msg_control = ctrl.buf;
    msg.msg_controllen = sizeof ctrl.buf;

    ssize_t got;
    do { got = recvmsg(fd, &msg, MSG_CMSG_CLOEXEC); } while (got < 0 && errno == EINTR);
    int recv_err = (got < 0) ? errno : 0;
    close(fd);
    if (got < 0) return (recv_err == EAGAIN || recv_err == EWOULDBLOCK) ? -2 : -1;

    CtlMemSlot next[CTL_RING_SLOTS];
    for (unsigned i = 0; i < CTL_RING_SLOTS; ++i) {
        next[i].fd = -1;
        next[i].w = 0;
        next[i].h = 0;
        next[i].map = NULL;
        next[i].len = 0;
    }

    size_t received = 0;
    bool malformed = false;
    for (struct cmsghdr *cm = CMSG_FIRSTHDR(&msg); cm; cm = CMSG_NXTHDR(&msg, cm)) {
        if (cm->cmsg_level != SOL_SOCKET || cm->cmsg_type != SCM_RIGHTS) continue;
        if (cm->cmsg_len < CMSG_LEN(0)) { malformed = true; continue; }
        size_t bytes = cm->cmsg_len - CMSG_LEN(0);
        if (bytes % sizeof(int)) malformed = true;
        for (size_t i = 0; i < bytes / sizeof(int); ++i) {
            int right;
            memcpy(&right, CMSG_DATA(cm) + i * sizeof(int), sizeof right);
            if (received < CTL_RING_SLOTS) next[received].fd = right;
            else close(right);
            ++received;
        }
    }
    if (got == 4 && rd_u32_le(hdr) == 0 && received == 0) {
        drop_mem_slots(next);
        return -3;
    }
    if (malformed || (msg.msg_flags & (MSG_CTRUNC | MSG_TRUNC)) ||
        received != slots || (size_t)got != 4u + (size_t)slots * 8u || rd_u32_le(hdr) != slots) {
        drop_mem_slots(next);
        return -4;
    }

    uint32_t w0 = 0, h0 = 0;
    for (uint32_t i = 0; i < slots; ++i) {
        CtlMemSlot *r = &next[i];
        r->w = rd_u32_le(hdr + 4u + i * 8u);
        r->h = rd_u32_le(hdr + 8u + i * 8u);
        if (!r->w || !r->h || r->w > CTL_RING_MAX_SIDE || r->h > CTL_RING_MAX_SIDE) {
            drop_mem_slots(next);
            return -4;
        }
        if (i == 0) { w0 = r->w; h0 = r->h; }
        else if (r->w != w0 || r->h != h0) { drop_mem_slots(next); return -4; }
        r->len = (size_t)r->w * (size_t)r->h * 4u;
        int seals = fcntl(r->fd, F_GET_SEALS);
        struct stat st;
        if (seals < 0 || !(seals & F_SEAL_SHRINK) || fstat(r->fd, &st) != 0 ||
            st.st_size < (off_t)r->len) {
            drop_mem_slots(next);
            return -4;
        }
        void *map = mmap(NULL, r->len, PROT_READ, MAP_SHARED, r->fd, 0);
        if (map == MAP_FAILED) {
            drop_mem_slots(next);
            return -4;
        }
        r->map = (uint8_t *)map;
    }

    ctl_shared_close();
    memcpy(g_ring_slots, next, sizeof next);
    g_ring_count = slots;
    g_ring_w = w0;
    g_ring_h = h0;
    g_ring_bgra = is_bgra ? 1u : 0u;
    out_meta[0] = w0;
    out_meta[1] = h0;
    out_meta[2] = g_ring_bgra;
    return 0;
}

int32_t ctl_shared_sample(uint32_t slot, const uint32_t *coords, size_t coords_len,
                          uint8_t *out_rgba, size_t out_rgba_len) {
    if (slot >= g_ring_count || !g_ring_slots[slot].map) return -1;
    if ((coords_len & 1u) != 0) return -1;
    size_t count = coords_len / 2u;
    if (count == 0) return 0;
    if (!coords || !out_rgba || out_rgba_len < count * 4u) return -1;

    const uint8_t *base = g_ring_slots[slot].map;
    size_t stride = (size_t)g_ring_w * 4u;
    for (size_t i = 0; i < count; ++i) {
        uint32_t x = coords[i * 2u];
        uint32_t y = coords[i * 2u + 1u];
        if (x >= g_ring_w || y >= g_ring_h) return -1;
        const uint8_t *p = base + (size_t)y * stride + (size_t)x * 4u;
        if (g_ring_bgra) {
            out_rgba[i * 4u + 0u] = p[2];
            out_rgba[i * 4u + 1u] = p[1];
            out_rgba[i * 4u + 2u] = p[0];
            out_rgba[i * 4u + 3u] = p[3];
        } else {
            out_rgba[i * 4u + 0u] = p[0];
            out_rgba[i * 4u + 1u] = p[1];
            out_rgba[i * 4u + 2u] = p[2];
            out_rgba[i * 4u + 3u] = p[3];
        }
    }
    return 0;
}
#else
void ctl_shared_close(void) {}
int32_t ctl_shared_open(const char *service, size_t service_len,
                        const uint8_t *token, size_t token_len,
                        uint32_t slots, uint32_t is_bgra,
                        uint32_t *out_meta, size_t out_meta_len) {
    (void)service; (void)service_len; (void)token; (void)token_len;
    (void)slots; (void)is_bgra; (void)out_meta; (void)out_meta_len;
    return -1;
}
int32_t ctl_shared_sample(uint32_t slot, const uint32_t *coords, size_t coords_len,
                          uint8_t *out_rgba, size_t out_rgba_len) {
    (void)slot; (void)coords; (void)coords_len; (void)out_rgba; (void)out_rgba_len;
    return -1;
}
#endif
