#define _GNU_SOURCE
#define _DARWIN_C_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <stdatomic.h>
#include <stdint.h>
#include <stdlib.h>
#include <string.h>
#include <sys/file.h>
#include <sys/mman.h>
#include <sys/socket.h>
#include <sys/stat.h>
#include <sys/un.h>
#include <unistd.h>
#ifdef __APPLE__
#include <sys/ucred.h>
#endif

/* One writer, native endian. Atomic words (including the tail, padded to 8)
 * make a failed, overlapping copy data-race-free under the C11 memory model. */
typedef _Atomic uint64_t Word;
typedef struct {
    _Alignas(64) _Atomic uint32_t magic;
    uint16_t version, reserved;
    uint32_t cap;
    _Atomic uint32_t len;
    Word seq, epoch;
    uint64_t padding[4];
    Word data[];
} Header;
_Static_assert(sizeof(Header) == 64 && _Alignof(Header) == 64, "header ABI");
_Static_assert(ATOMIC_LLONG_LOCK_FREE == 2 && ATOMIC_LONG_LOCK_FREE == 2 &&
               ATOMIC_INT_LOCK_FREE == 2, "shared words must be lock-free");

enum { MAGIC = 0x314d4853, LIMIT = 67108864, VIEWS = 256 };
typedef struct { Word owner, seen; Header *h; size_t size; uint32_t cap; int writer; } View;
static View views[VIEWS];

static int failure(int e) {
    switch (e) {
    case ENOENT: return -1;
    case EEXIST: return -2;
    case EACCES: case EPERM: return -3;
    case EINVAL: return -4;
    default: return e;
    }
}

static int copy_name(char out[32], const char *s, size_t n) {
    if (n < 2 || n > 31 || s[0] != '/' || memchr(s, 0, n) || memchr(s+1, '/', n-1)) return -4;
    memcpy(out, s, n);
    out[n] = 0;
    return (!strcmp(out, "/.") || !strcmp(out, "/..")) ? -4 : 0;
}

static size_t extent(uint32_t cap) { return 64 + (((size_t)cap + 7) & ~(size_t)7); }

/* cap == 0 opens an independent read cursor. Only the exclusive creator sizes
 * the object. Cache the checked extent locally; never trust a later cap change. */
int blood_ipc_map(uint64_t owner, const char *s, size_t n, uint32_t cap, uint64_t *key) {
    char name[32];
    if (!owner || cap > LIMIT || copy_name(name, s, n)) return -4;
    int writer = cap != 0;
    int fd = shm_open(name, writer ? O_RDWR|O_CREAT|O_EXCL : O_RDONLY, 0600);
    if (fd < 0) return failure(errno);
    struct stat st;
    int rc = 0;
    if (writer && ftruncate(fd, (off_t)extent(cap))) rc = failure(errno);
    else if (fstat(fd, &st)) rc = failure(errno);
    else if (st.st_uid != geteuid() || (st.st_mode & 0777) != 0600) rc = -3;
    else if (st.st_size < 72 || (uint64_t)st.st_size > extent(LIMIT) + 65535) rc = -4;
    Header *h = MAP_FAILED;
    if (!rc) {
        h = mmap(NULL, (size_t)st.st_size, PROT_READ | (writer ? PROT_WRITE : 0), MAP_SHARED, fd, 0);
        if (h == MAP_FAILED) rc = failure(errno);
    }
    close(fd);
    if (!rc && writer) {
        h->version = 1;
        h->cap = cap;
        atomic_init(&h->len, 0);
        atomic_init(&h->seq, 0);
        atomic_init(&h->epoch, 0);
        atomic_store_explicit(&h->magic, MAGIC, memory_order_release);
    } else if (!rc) {
        if (atomic_load_explicit(&h->magic, memory_order_acquire) != MAGIC || h->version != 1) rc = -4;
        else cap = h->cap;
    }
    if (!rc && (!cap || cap > LIMIT || extent(cap) > (size_t)st.st_size)) rc = -4;
    if (!rc) {
        for (size_t i = 0; i < VIEWS; ++i) {
            uint64_t empty = 0;
            View *v = &views[i];
            if (!atomic_compare_exchange_strong(&v->owner, &empty, owner)) continue;
            v->size = (size_t)st.st_size;
            v->cap = cap;
            v->writer = writer;
            v->h = h;
            atomic_store(&v->seen, 0);
            *key = i;
            return 0;
        }
        rc = -5;
    }
    if (h != MAP_FAILED) munmap(h, (size_t)st.st_size);
    if (writer) shm_unlink(name);
    return rc;
}

void blood_ipc_unmap(uint64_t owner, uint64_t key) {
    if (key >= VIEWS || atomic_load(&views[key].owner) != owner) return;
    munmap(views[key].h, views[key].size);
    atomic_store(&views[key].owner, 0);
}

void blood_ipc_release(uint64_t owner) {
    for (size_t i = 0; i < VIEWS; ++i) blood_ipc_unmap(owner, i);
}

int blood_ipc_unlink(const char *s, size_t n) {
    char name[32];
    if (copy_name(name, s, n)) return -4;
    int fd = shm_open(name, O_RDONLY, 0);
    if (fd < 0) return failure(errno);
    struct stat st;
    int rc = fstat(fd, &st) ? failure(errno) : st.st_uid != geteuid() ? -3 : 0;
    close(fd);
    if (!rc && shm_unlink(name)) rc = failure(errno);
    return rc;
}

int blood_ipc_publish(uint64_t owner, uint64_t k, uint64_t epoch, const uint8_t *src, size_t n) {
    if (k >= VIEWS || atomic_load(&views[k].owner) != owner) return -6;
    View *v = &views[k];
    if (!v->writer) return -3;
    Header *h = v->h;
    uint64_t seq = atomic_load_explicit(&h->seq, memory_order_relaxed);
    if (n > v->cap || seq >= UINT64_MAX - 1) return -7;
    atomic_store_explicit(&h->seq, seq + 1, memory_order_relaxed);
    atomic_thread_fence(memory_order_release);
    atomic_store_explicit(&h->epoch, epoch, memory_order_relaxed);
    atomic_store_explicit(&h->len, (uint32_t)n, memory_order_relaxed);
    for (size_t i = 0; i < n; i += 8) {
        uint64_t word = 0;
        if (n - i >= 8) memcpy(&word, src + i, 8);
        else memcpy(&word, src + i, n - i);
        atomic_store_explicit(&h->data[i/8], word, memory_order_relaxed);
    }
    atomic_store_explicit(&h->seq, seq + 2, memory_order_release);
    return 0;
}

int blood_ipc_read(uint64_t owner, uint64_t k, uint8_t *dst, size_t cap,
                   uint64_t *seq, uint64_t *epoch, uint32_t *len) {
    if (k >= VIEWS || atomic_load(&views[k].owner) != owner) return -6;
    View *v = &views[k];
    Header *h = v->h;
    *seq = 0;
    for (int attempt = 0; attempt < 8; ++attempt) {
        uint64_t a = atomic_load_explicit(&h->seq, memory_order_acquire);
        uint64_t seen = atomic_load_explicit(&v->seen, memory_order_relaxed);
        if (a <= seen) return 0;
        if (a & 1) continue;
        uint32_t n = atomic_load_explicit(&h->len, memory_order_relaxed);
        uint64_t e = atomic_load_explicit(&h->epoch, memory_order_relaxed);
        if (n <= cap && n <= v->cap) {
            for (size_t i = 0; i < n; i += 8) {
                uint64_t word = atomic_load_explicit(&h->data[i/8], memory_order_relaxed);
                if (n - i >= 8) memcpy(dst + i, &word, 8);
                else memcpy(dst + i, &word, n - i);
            }
        }
        atomic_thread_fence(memory_order_acquire);
        if (a != atomic_load_explicit(&h->seq, memory_order_relaxed)) continue;
        if (n > v->cap || n > cap) return -7;
        if (!atomic_compare_exchange_strong(&v->seen, &seen, a)) continue;
        *seq = a; *epoch = e; *len = n;
        return 0;
    }
    return 0;
}

/* Called by the POSIX reactor. Do not mutate the process-wide umask. Bind in
 * a trusted or sticky directory, chmod before listen, and serialize stale probes
 * with a nonblocking directory lock. */
int blood_ipc_peer(int fd, uint32_t *uid, uint32_t *gid, uint32_t *pid) {
#ifdef __APPLE__
    struct xucred c = {0};
    socklen_t len = sizeof(c);
    if (getsockopt(fd, SOL_LOCAL, LOCAL_PEERCRED, &c, &len) || len != sizeof(c) ||
        c.cr_version != XUCRED_VERSION || c.cr_ngroups < 1) return EACCES;
    *uid = c.cr_uid;
    *gid = c.cr_groups[0];
    pid_t p = 0;
    len = sizeof(p);
    *pid = !getsockopt(fd, SOL_LOCAL, LOCAL_PEERPID, &p, &len) && len == sizeof(p) && p > 0 ? (uint32_t)p : 0;
#else
    struct ucred c;
    socklen_t len = sizeof(c);
    if (getsockopt(fd, SOL_SOCKET, SO_PEERCRED, &c, &len) || len != sizeof(c)) return EACCES;
    *uid = c.uid; *gid = c.gid; *pid = c.pid > 0 ? (uint32_t)c.pid : 0;
#endif
    return *uid == geteuid() ? 0 : EACCES;
}

static int same_node(const char *path, const struct stat *before) {
    struct stat st;
    return !lstat(path, &st) && S_ISSOCK(st.st_mode) && st.st_uid == geteuid() &&
           st.st_dev == before->st_dev && st.st_ino == before->st_ino;
}

void blood_ipc_cleanup(const char *path, const struct stat *node) {
    if (same_node(path, node)) unlink(path);
}

static int reclaim(const struct sockaddr_un *addr) {
    struct stat old;
    if (lstat(addr->sun_path, &old)) return errno == ENOENT ? 0 : errno;
    if (!S_ISSOCK(old.st_mode) || old.st_uid != geteuid()) return EADDRINUSE;
#ifdef __APPLE__
    int probe = socket(AF_UNIX, SOCK_STREAM, 0);
    if (probe < 0) return errno;
    if (fcntl(probe, F_SETFD, FD_CLOEXEC) || fcntl(probe, F_SETFL, O_NONBLOCK)) {
        int e = errno; close(probe); return e;
    }
#else
    int probe = socket(AF_UNIX, SOCK_STREAM | SOCK_NONBLOCK | SOCK_CLOEXEC, 0);
    if (probe < 0) return errno;
#endif
    int stale = connect(probe, (const struct sockaddr *)addr, sizeof(*addr)) < 0 && errno == ECONNREFUSED;
    close(probe);
    if (!stale || !same_node(addr->sun_path, &old)) return EADDRINUSE;
    return unlink(addr->sun_path) ? errno : 0;
}

int blood_ipc_listen(int fd, const struct sockaddr_un *addr, struct stat *node) {
    char parent[sizeof(addr->sun_path)];
    const char *path = addr->sun_path;
    memcpy(parent, path, sizeof(parent));
    char *slash = strrchr(parent, '/');
    if (!slash) strcpy(parent, ".");
    else if (slash == parent) parent[1] = 0;
    else *slash = 0;
    int dir = open(parent, O_RDONLY | O_CLOEXEC | O_DIRECTORY);
    if (dir < 0) return errno;
    struct stat st;
    int rc = 0;
    if (fstat(dir, &st)) rc = errno;
    else if ((st.st_uid != geteuid() && st.st_uid != 0) ||
             ((st.st_mode & 0022) && !(st.st_mode & S_ISVTX))) rc = EACCES;
    else if (!lstat(path, &st)) {
        if (!S_ISSOCK(st.st_mode) || st.st_uid != geteuid()) rc = EADDRINUSE;
        else if (flock(dir, LOCK_EX | LOCK_NB)) rc = EADDRINUSE;
        else rc = reclaim(addr);
    } else if (errno != ENOENT) rc = errno;
    /* Publish an already listening socket without replacing a concurrent
     * binder. Fresh names do not contend for the stale-recovery lock. */
    if (!rc) {
        struct sockaddr_un stage = {.sun_family = AF_UNIX};
        size_t n = strlen(parent);
        if (n + sizeof("/.sXXXXXX/s") > sizeof(stage.sun_path)) rc = ENAMETOOLONG;
        else {
            memcpy(parent + n, "/.sXXXXXX", sizeof("/.sXXXXXX"));
            if (!mkdtemp(parent)) rc = errno;
            else {
                memcpy(stage.sun_path, parent, n + 9);
                memcpy(stage.sun_path + n + 9, "/s", 3);
                if (chmod(parent, 0700) || bind(fd, (struct sockaddr *)&stage, sizeof(stage)) ||
                    chmod(stage.sun_path, 0600) || listen(fd, SOMAXCONN) || lstat(stage.sun_path, node) ||
                    link(stage.sun_path, path)) rc = errno == EEXIST ? EADDRINUSE : errno;
                unlink(stage.sun_path);
                rmdir(parent);
            }
        }
    }
    close(dir);
    return rc;
}
