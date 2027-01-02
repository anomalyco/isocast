// Trust boundary: borrowed spans live for one call only. Never retain a Blood
// address or return a native pointer. A busy slot owns its fd until unpinned;
// independent volumes never wait on one another's disk I/O under the table lock.
#ifdef __APPLE__
#define _DARWIN_C_SOURCE
#else
#define _GNU_SOURCE
#define _FILE_OFFSET_BITS 64
#endif
#include <dirent.h>
#include <errno.h>
#include <fcntl.h>
#include <limits.h>
#include <sys/file.h>
#include <pthread.h>
#include <stdatomic.h>
#include <stdint.h>
#include <stdio.h>
#include <string.h>
#include <sys/stat.h>
#include <sys/uio.h>
#include <unistd.h>
#ifdef __APPLE__
#include <sys/mount.h>
#include <sys/param.h>
#else
#include <sys/statfs.h>
#include <sys/statvfs.h>
#include <sys/syscall.h>
#ifndef RENAME_NOREPLACE
#define RENAME_NOREPLACE (1U << 0)
#endif
#endif

// Negative statuses are portable; positive ones preserve the original errno.
enum { MISSING = -1, EXISTS = -2, DENIED = -3, FORBIDDEN = -4, FULL = -5,
       TOO_BIG = -6, READ_ONLY = -7, LINK = -8, SPECIAL = -9, OFFLINE = -10,
       BAD_HANDLE = -11, INVALID = -12, UNSUPPORTED = -13 };

static int error(int e) {
    switch (e) {
    case ENOENT: return MISSING;
    case EEXIST: return EXISTS;
    case EACCES: return DENIED;
    case EPERM: return FORBIDDEN;
    case ENOSPC: case EDQUOT: return FULL;
    case EFBIG: case EOVERFLOW: return TOO_BIG;
    case EROFS: return READ_ONLY;
    case ELOOP: return LINK;
    case EISDIR: return SPECIAL;
    case EIO: case ENXIO: case ESTALE: case ENODEV: return OFFLINE;
    case EBADF: return BAD_HANDLE;
    case EINVAL: case ENAMETOOLONG: case ENOTDIR: return INVALID;
    default: return e;
    }
}

static int path_copy(char *out, const uint8_t *p, size_t n) {
    if (!n || n >= PATH_MAX || memchr(p, 0, n)) return INVALID;
    memcpy(out, p, n);
    out[n] = 0;
    return 0;
}

static int open_dir_strict(const char *path) {
#ifdef __APPLE__
    int fd;
    do fd = open(path, O_RDONLY | O_DIRECTORY | O_NOFOLLOW_ANY | O_CLOEXEC);
    while (fd < 0 && errno == EINTR);
    return fd;
#else
    if (path[0] != '/') { errno = EINVAL; return -1; }
    int cur;
    do cur = open("/", O_RDONLY | O_DIRECTORY | O_CLOEXEC);
    while (cur < 0 && errno == EINTR);
    if (cur < 0) return -1;
    const char *p = path;
    while (*p) {
        while (*p == '/') p++;
        if (!*p) break;
        const char *slash = strchr(p, '/');
        size_t clen = slash ? (size_t)(slash - p) : strlen(p);
        if (clen >= NAME_MAX + 1 || (clen == 2 && p[0] == '.' && p[1] == '.')) {
            close(cur);
            errno = EINVAL;
            return -1;
        }
        char comp[NAME_MAX + 1];
        memcpy(comp, p, clen);
        comp[clen] = 0;
        int access = O_RDONLY;
#ifdef O_PATH
        // Parents need only search permission; the final fd must support fsync.
        const char *rest = p + clen;
        while (*rest == '/') rest++;
        if (*rest) access = O_PATH;
#endif
        int next;
        do next = openat(cur, comp, access | O_DIRECTORY | O_NOFOLLOW | O_CLOEXEC);
        while (next < 0 && errno == EINTR);
        int e = errno;
        if (next < 0) {
            // Linux returns ENOTDIR (not ELOOP) for O_DIRECTORY | O_NOFOLLOW on a symlink.
            if (e == ENOTDIR) {
                struct stat st;
                if (fstatat(cur, comp, &st, AT_SYMLINK_NOFOLLOW) == 0 && S_ISLNK(st.st_mode)) e = ELOOP;
            }
            close(cur);
            errno = e;
            return -1;
        }
        close(cur);
        cur = next;
        p += clen;
    }
    return cur;
#endif
}

static int open_file_strict(const char *path, int flags, mode_t perm) {
#ifdef __APPLE__
    int fd;
    do fd = open(path, flags | O_NOFOLLOW_ANY, perm);
    while (fd < 0 && errno == EINTR);
    return fd;
#else
    if (path[0] != '/') { errno = EINVAL; return -1; }
    char copy[PATH_MAX];
    size_t len = strlen(path);
    if (!len || len >= sizeof(copy)) { errno = ENAMETOOLONG; return -1; }
    memcpy(copy, path, len + 1);
    char *slash = strrchr(copy, '/');
    const char *name = slash ? slash + 1 : copy;
    if (!*name || !strcmp(name, ".") || !strcmp(name, "..")) { errno = EINVAL; return -1; }
    *slash = 0;
    int dir = open_dir_strict(*copy ? copy : "/");
    if (dir < 0) return -1;
    int fd;
    do fd = openat(dir, name, flags | O_NOFOLLOW, perm);
    while (fd < 0 && errno == EINTR);
    int e = errno;
    close(dir);
    errno = e;
    return fd;
#endif
}

enum { SLOTS = 512 };
typedef struct {
    uint64_t owner;
    uint32_t gen;
    int fd, aux_fd, busy, direct, writable, is_dir;
    DIR *dir;
} Slot;

static Slot slots[SLOTS];
static pthread_mutex_t lock = PTHREAD_MUTEX_INITIALIZER;
static pthread_cond_t ready = PTHREAD_COND_INITIALIZER;

static Slot *reserve(uint64_t owner, uint64_t *key) {
    pthread_mutex_lock(&lock);
    for (unsigned i = 0; i < SLOTS; i++) {
        Slot *s = &slots[i];
        if (s->owner || s->gen == UINT32_MAX) continue;
        *s = (Slot){ .owner = owner, .gen = s->gen + 1, .busy = 1, .fd = -1, .aux_fd = -1 };
        *key = ((uint64_t)s->gen << 32) | i;
        pthread_mutex_unlock(&lock);
        return s;
    }
    pthread_mutex_unlock(&lock);
    return NULL;
}

static Slot *pin(uint64_t key) {
    uint32_t i = (uint32_t)key;
    if (i >= SLOTS) return NULL;
    Slot *s = &slots[i];
    pthread_mutex_lock(&lock);
    while (s->owner && s->gen == key >> 32 && s->busy) pthread_cond_wait(&ready, &lock);
    if (s->owner && s->gen == key >> 32) s->busy = 1;
    else s = NULL;
    pthread_mutex_unlock(&lock);
    return s;
}

static int finish(Slot *s, int rc, int retire) {
    if (retire) {
        // close may already have released the fd on EINTR. Never retry it.
        if (s->dir || s->fd >= 0) {
            int r = s->dir ? closedir(s->dir) : close(s->fd);
            if (r < 0 && !rc) rc = error(errno);
        }
        if (s->aux_fd >= 0) {
            int r = close(s->aux_fd);
            if (r < 0 && !rc) rc = error(errno);
        }
    }
    pthread_mutex_lock(&lock);
    if (retire) s->owner = 0;
    s->busy = 0;
    pthread_cond_broadcast(&ready);
    pthread_mutex_unlock(&lock);
    return rc;
}

int blood_mediaio_close(uint64_t key) {
    Slot *s = pin(key);
    return s ? finish(s, 0, 1) : BAD_HANDLE;
}

void blood_mediaio_release(uint64_t owner) {
    pthread_mutex_lock(&lock);
    for (unsigned i = 0; i < SLOTS; i++) {
        if (!owner || slots[i].owner != owner) continue;
        uint64_t key = ((uint64_t)slots[i].gen << 32) | i;
        pthread_mutex_unlock(&lock);
        (void)blood_mediaio_close(key);
        pthread_mutex_lock(&lock);
    }
    pthread_mutex_unlock(&lock);
}

static int cache(Slot *s, int direct) {
#ifdef __APPLE__
    if (fcntl(s->fd, F_NOCACHE, direct) < 0) return error(errno);
#endif
    s->direct = direct;
    return 0;
}

static int preallocate(int fd, uint64_t n, int exclusive) {
    if (!n || n > INT64_MAX) return 0;
#ifdef __APPLE__
    (void)exclusive;
    fstore_t req = { .fst_flags = F_ALLOCATEALL, .fst_posmode = F_PEOFPOSMODE, .fst_length = (off_t)n };
    (void)fcntl(fd, F_PREALLOCATE, &req);
#else
    // KEEP_SIZE preserves EOF even across a crash. Only try POSIX's extending
    // alternative on a newly created, exclusively owned file; undo its length.
    if (fallocate(fd, FALLOC_FL_KEEP_SIZE, 0, (off_t)n) < 0 && exclusive &&
        (errno == ENOSYS || errno == EOPNOTSUPP) && !posix_fallocate(fd, 0, (off_t)n)) {
        if (ftruncate(fd, 0) < 0) return error(errno);
    }
#endif
    return 0;
}

static int can_hard_link(int fd) {
#ifdef __APPLE__
    long n = fpathconf(fd, _PC_LINK_MAX);
    return n != 0 && n != 1;
#else
    (void)fd;
    return 1;
#endif
}

int blood_mediaio_open(uint64_t owner, const uint8_t *p, size_t n, int mode, int nofollow,
                       int direct, uint32_t perm, uint64_t reserve_bytes, uint64_t *key) {
    char path[PATH_MAX];
    if (!owner || perm > 0777 || mode < 0 || mode > 4 || path_copy(path, p, n)) return INVALID;
    Slot *s = reserve(owner, key);
    if (!s) return EMFILE;
    if (mode == 4) {
        s->dir = opendir(path);
        if (!s->dir) return finish(s, error(errno), 1);
        s->fd = dirfd(s->dir);
        if (s->fd < 0) return finish(s, error(errno), 1);
        return finish(s, 0, 0);
    }
    s->writable = mode != 3;
    int flags = (s->writable ? O_RDWR : O_RDONLY) | O_NONBLOCK | O_CLOEXEC | O_NOCTTY;
    if (mode <= 1) flags |= O_CREAT;
    if (mode == 0) flags |= O_EXCL;
    if (nofollow & 2) {
        s->fd = open_file_strict(path, flags, (mode_t)perm);
    } else {
        if (nofollow & 1) flags |= O_NOFOLLOW;
        do s->fd = open(path, flags, (mode_t)perm); while (s->fd < 0 && errno == EINTR);
    }
    if (s->fd < 0) return finish(s, error(errno), 1);
    struct stat st;
    if (fstat(s->fd, &st) < 0) return finish(s, error(errno), 1);
    if (!S_ISREG(st.st_mode)) return finish(s, SPECIAL, 1);
    if (s->writable) {
        int fl;
        do fl = flock(s->fd, LOCK_EX | LOCK_NB); while (fl < 0 && errno == EINTR);
        if (fl < 0) {
            int e = errno;
            if (!(mode <= 1 && (e == ENOLCK || e == ENOTSUP || e == EOPNOTSUPP))) {
                return finish(s, error(e), 1);
            }
        }
        if (mode == 2) {
            if (fstat(s->fd, &st) < 0) return finish(s, error(errno), 1);
            if (!S_ISREG(st.st_mode)) return finish(s, SPECIAL, 1);
            if (st.st_nlink == 0 || (st.st_nlink > 1 && can_hard_link(s->fd))) {
                return finish(s, FORBIDDEN, 1);
            }
        }
    }
    int rc = direct ? cache(s, 1) : 0;
    if (!rc && mode == 1 && ftruncate(s->fd, 0) < 0) rc = error(errno);
    if (!rc && s->writable) rc = preallocate(s->fd, reserve_bytes, mode == 0);
    return finish(s, rc, rc != 0);
}

int blood_mediaio_cache(uint64_t key, int direct) {
    Slot *s = pin(key);
    if (!s) return BAD_HANDLE;
    return finish(s, cache(s, direct), 0);
}

int blood_mediaio_size(uint64_t key, uint64_t *out) {
    Slot *s = pin(key);
    if (!s) return BAD_HANDLE;
    struct stat st;
    int rc = fstat(s->fd, &st) < 0 ? error(errno) : 0;
    if (!rc) *out = (uint64_t)st.st_size;
    return finish(s, rc, 0);
}

int blood_mediaio_read(uint64_t key, uint64_t at, uint8_t *dst, size_t n, uint64_t *out) {
    if (at > INT64_MAX || n > INT64_MAX - at) return TOO_BIG;
    Slot *s = pin(key);
    if (!s) return BAD_HANDLE;
    size_t done = 0;
    while (done < n) {
        size_t left = n - done;
        ssize_t r = pread(s->fd, dst + done, left > INT_MAX ? INT_MAX : left, (off_t)(at + done));
        if (r < 0) {
            int e = errno;
            if (e == EINTR) continue;
            return finish(s, error(e), 0);
        }
        if (!r) break;
        done += (size_t)r;
    }
    *out = done;
    return finish(s, 0, 0);
}

// Each syscall borrows the input bytes directly. Rebuild the small vector after
// a short completion, including when it ends in the middle of a payload.
static int write_all(int fd, uint64_t at, struct iovec *v, int count) {
    if (count < 1 || count > 4) return INVALID;
    if (at > INT64_MAX) return TOO_BIG;
    uint64_t room = INT64_MAX - at;
    for (int i = 0; i < count; i++) {
        if (v[i].iov_len > room) return TOO_BIG;
        room -= v[i].iov_len;
    }
    while (count) {
        struct iovec batch[4];
        int used = 0;
        size_t left = INT_MAX;
        for (int i = 0; i < count && used < IOV_MAX && left; i++) {
            if (!v[i].iov_len) continue;
            batch[used] = v[i];
            if (batch[used].iov_len > left) batch[used].iov_len = left;
            left -= batch[used++].iov_len;
        }
        if (!used) break;
        ssize_t r = pwritev(fd, batch, used, (off_t)at);
        if (r < 0) {
            int e = errno;
            if (e == EINTR) continue;
            return error(e);
        }
        if (!r) return OFFLINE;
        at += (uint64_t)r;
        size_t done = (size_t)r;
        while (count && done >= v->iov_len) { done -= v->iov_len; v++; count--; }
        if (done) {
            v->iov_base = (uint8_t *)v->iov_base + done;
            v->iov_len -= done;
        }
    }
    return 0;
}

int blood_mediaio_writev(uint64_t key, uint64_t at, const uint8_t *a, size_t na,
                         const uint8_t *b, size_t nb, const uint8_t *c, size_t nc,
                         const uint8_t *d, size_t nd) {
    Slot *s = pin(key);
    if (!s) return BAD_HANDLE;
    struct iovec v[] = { {(void *)a, na}, {(void *)b, nb}, {(void *)c, nc}, {(void *)d, nd} };
    int rc = s->writable ? write_all(s->fd, at, v, 4) : DENIED;
#ifndef __APPLE__
    // O_DIRECT would reject unaligned positional metadata patches.
    if (!rc && s->direct && (na || nb || nc || nd))
        (void)posix_fadvise(s->fd, (off_t)at, (off_t)(na + nb + nc + nd), POSIX_FADV_DONTNEED);
#endif
    return finish(s, rc, 0);
}

static int flush(int fd, int full) {
    int r;
#ifdef __APPLE__
    do r = fcntl(fd, full ? F_FULLFSYNC : F_BARRIERFSYNC); while (r < 0 && errno == EINTR);
    if (r >= 0) return 0;
    int e = errno;
    // Some filesystems cannot request a hardware cache flush. Use the strongest
    // supported fallback, fsync; never mask media failures as unsupported.
    if (e != ENOTSUP && e != EOPNOTSUPP && e != EINVAL && e != ENOTTY) return error(e);
    do r = fsync(fd); while (r < 0 && errno == EINTR);
#else
    do r = full ? fsync(fd) : fdatasync(fd); while (r < 0 && errno == EINTR);
#endif
    return r < 0 ? error(errno) : 0;
}

int blood_mediaio_sync(uint64_t key, int full) {
    Slot *s = pin(key);
    if (!s) return BAD_HANDLE;
    return finish(s, flush(s->fd, full), 0);
}

static int sync_parent(int dir, int rc) {
    if (!rc) {
        int r;
        do r = fsync(dir); while (r < 0 && errno == EINTR);
        if (r < 0) rc = error(errno);
    }
    if (close(dir) < 0 && !rc) rc = error(errno);
    return rc;
}

int blood_mediaio_sync_dir(const uint8_t *p, size_t n) {
    char path[PATH_MAX];
    if (path_copy(path, p, n)) return INVALID;
    int fd = open(path, O_RDONLY | O_DIRECTORY | O_CLOEXEC);
    return fd < 0 ? error(errno) : sync_parent(fd, 0);
}

static void hex(char *dst, uint64_t v) {
    for (int i = 15; i >= 0; i--, v >>= 4) dst[i] = "0123456789abcdef"[v & 15];
    dst[16] = 0;
}

static int publish_noreplace(int dir, const char *temp, const char *name,
                             const uint8_t *data, size_t size, uint32_t perm) {
#ifdef __APPLE__
    if (renameatx_np(dir, temp, dir, name, RENAME_EXCL) == 0) return 0;
    int e = errno;
    if (e != ENOTSUP) return error(e);
#elif defined(SYS_renameat2)
    if (syscall(SYS_renameat2, dir, temp, dir, name, RENAME_NOREPLACE) == 0) return 0;
    int e = errno;
    if (e != ENOSYS && e != EINVAL && e != EOPNOTSUPP && e != ENOTSUP) return error(e);
#endif
    if (linkat(dir, temp, dir, name, 0) == 0) {
        (void)unlinkat(dir, temp, 0);
        return 0;
    }
    int le = errno;
    if (le != ENOTSUP && le != EOPNOTSUPP && le != EPERM && le != EXDEV) return error(le);
    // Filesystems without exclusive rename or hard links (e.g. exFAT): create
    // destination exclusively with O_CREAT|O_EXCL|O_NOFOLLOW, flush, then remove temp.
    int dst;
    do dst = openat(dir, name, O_WRONLY | O_CREAT | O_EXCL | O_NOFOLLOW | O_CLOEXEC, (mode_t)perm);
    while (dst < 0 && errno == EINTR);
    if (dst < 0) return error(errno);
    struct iovec v = {(void *)data, size};
    int rc = write_all(dst, 0, &v, 1);
    if (!rc) rc = flush(dst, 1);
    if (close(dst) < 0 && !rc) rc = error(errno);
    if (rc) (void)unlinkat(dir, name, 0);
    (void)unlinkat(dir, temp, 0);
    return rc;
}

static int atomic_write(const uint8_t *p, size_t n, const uint8_t *data, size_t size, uint32_t perm, int allow_replace) {
    char path[PATH_MAX];
    if (perm > 0777 || path_copy(path, p, n)) return INVALID;
    char *slash = strrchr(path, '/');
    const char *name = slash ? slash + 1 : path;
    if (!*name || !strcmp(name, ".") || !strcmp(name, "..")) return INVALID;
    if (slash) *slash = 0;
    const char *parent = slash ? (*path ? path : "/") : ".";
    int dir = allow_replace
        ? open(parent, O_RDONLY | O_DIRECTORY | O_CLOEXEC)
        : open_dir_strict(parent);
    if (dir < 0) return error(errno);
    struct stat st;
    if (!fstatat(dir, name, &st, AT_SYMLINK_NOFOLLOW)) {
        if (S_ISLNK(st.st_mode)) return sync_parent(dir, LINK);
        if (!allow_replace) return sync_parent(dir, EXISTS);
        if (!S_ISREG(st.st_mode)) return sync_parent(dir, SPECIAL);
    } else if (errno != ENOENT) return sync_parent(dir, error(errno));

    static _Atomic uint64_t sequence;
    char temp[27] = ".mediaio-";
    int fd = -1;
    for (int i = 0; i < 64; i++) {
        hex(temp + 9, ((uint64_t)getpid() << 32) ^ atomic_fetch_add(&sequence, 1));
        if (!strcmp(temp, name)) continue;
        fd = openat(dir, temp, O_CREAT | O_EXCL | O_CLOEXEC | O_NOFOLLOW | O_WRONLY, (mode_t)perm);
        if (fd >= 0) break;
        int e = errno;
        if (e != EEXIST) return sync_parent(dir, error(e));
    }
    if (fd < 0) return sync_parent(dir, EXISTS);
    struct iovec v = {(void *)data, size};
    int rc = write_all(fd, 0, &v, 1);
    if (!rc) rc = flush(fd, 1);
    if (close(fd) < 0 && !rc) rc = error(errno);
    if (!rc) {
        if (allow_replace) {
            if (renameat(dir, temp, dir, name) < 0) rc = error(errno);
        } else {
            rc = publish_noreplace(dir, temp, name, data, size, perm);
        }
    }
    if (rc) (void)unlinkat(dir, temp, 0);
    return sync_parent(dir, rc);
}

int blood_mediaio_atomic(const uint8_t *p, size_t n, const uint8_t *data, size_t size, uint32_t perm) {
    return atomic_write(p, n, data, size, perm, 1);
}

int blood_mediaio_atomic_new(const uint8_t *p, size_t n, const uint8_t *data, size_t size, uint32_t perm) {
    return atomic_write(p, n, data, size, perm, 0);
}

int blood_mediaio_next(uint64_t key, uint8_t *dst, size_t cap, uint64_t *len, int *kind) {
    Slot *s = pin(key);
    if (!s) return BAD_HANDLE;
    if (!s->dir) return finish(s, BAD_HANDLE, 0);
    *len = 0;
    for (;;) {
        errno = 0;
        struct dirent *de = readdir(s->dir);
        if (!de) return finish(s, error(errno), 0);
        if (!strcmp(de->d_name, ".") || !strcmp(de->d_name, "..")) continue;
        size_t n = strlen(de->d_name);
        if (n > cap) return finish(s, INVALID, 0);
        int type = de->d_type;
        if (type == DT_UNKNOWN) {
            struct stat st;
            // lstat relative to this pinned directory, never follow a child symlink.
            if (fstatat(s->fd, de->d_name, &st, AT_SYMLINK_NOFOLLOW) < 0) {
                int e = errno;
                if (e == ENOENT) continue;
                return finish(s, error(e), 0);
            }
            type = IFTODT(st.st_mode);
        }
        *kind = type == DT_REG ? 1 : type == DT_DIR ? 2 : type == DT_LNK ? 3 : 4;
        memcpy(dst, de->d_name, n);
        *len = n;
        return finish(s, 0, 0);
    }
}

#ifndef __APPLE__
static const char *linux_fs(uint32_t type, char *other) {
    switch (type) {
    case 0xef53: return "ext4";
    case 0x9123683e: return "btrfs";
    case 0x58465342: return "xfs";
    case 0x2fc12fc1: return "zfs";
    case 0x01021994: return "tmpfs";
    case 0x5346544e: return "ntfs";
    case 0x4d44: return "vfat";
    case 0x2011bab0: return "exfat";
    case 0x517b: case 0xff534d42: case 0xfe534d42: return "smb";
    case 0x6969: return "nfs";
    case 0x65735546: return "fuse";
    default: hex(other, type); return other;
    }
}
#endif

typedef struct {
    uint64_t device, block, total, avail, readonly, remote, length;
    uint8_t name[32];
} Volume;

static uint64_t product(uint64_t a, uint64_t b) {
    return b && a > UINT64_MAX / b ? UINT64_MAX : a * b;
}

int blood_mediaio_probe(const uint8_t *p, size_t n, Volume *out) {
    char path[PATH_MAX];
    if (path_copy(path, p, n)) return INVALID;
    struct stat st;
    while (stat(path, &st) < 0) {
        int e = errno;
        if (e != ENOENT || !strcmp(path, ".") || !strcmp(path, "/")) return error(e);
        char *slash = strrchr(path, '/');
        if (!slash) strcpy(path, ".");
        else slash[slash == path] = 0;
    }
    struct statfs fs;
    if (statfs(path, &fs) < 0) return error(errno);
    out->device = (uint64_t)st.st_dev;
    out->block = (uint64_t)fs.f_bsize;
    out->total = product(out->block, fs.f_blocks);
    out->avail = product(out->block, fs.f_bavail);
#ifdef __APPLE__
    const char *name = fs.f_fstypename;
    out->length = strnlen(name, sizeof(fs.f_fstypename));
    out->readonly = !!(fs.f_flags & MNT_RDONLY);
    out->remote = !(fs.f_flags & MNT_LOCAL);
#else
    char other[17];
    const char *name = linux_fs((uint32_t)fs.f_type, other);
    out->readonly = !!(fs.f_flags & ST_RDONLY);
    out->remote = !strcmp(name, "smb") || !strcmp(name, "nfs");
    out->length = strlen(name);
#endif
    if (out->length > sizeof(out->name)) return INVALID;
    memcpy(out->name, name, out->length);
    return 0;
}

static int leaf_copy(char *out, const uint8_t *p, size_t n) {
    if (!n || n >= NAME_MAX + 1 || memchr(p, 0, n) || memchr(p, '/', n)) return INVALID;
    memcpy(out, p, n);
    out[n] = 0;
    if (!strcmp(out, ".") || !strcmp(out, "..")) return INVALID;
    return 0;
}

static int validate_opened_file(Slot *s, int mode, int direct, uint64_t reserve_bytes) {
    struct stat st;
    if (fstat(s->fd, &st) < 0) return error(errno);
    if (!S_ISREG(st.st_mode)) return SPECIAL;
    if (s->writable) {
        int fl;
        do fl = flock(s->fd, LOCK_EX | LOCK_NB); while (fl < 0 && errno == EINTR);
        if (fl < 0) {
            int e = errno;
            if (!(mode <= 1 && (e == ENOLCK || e == ENOTSUP || e == EOPNOTSUPP))) {
                return error(e);
            }
        }
        if (mode == 2) {
            if (fstat(s->fd, &st) < 0) return error(errno);
            if (!S_ISREG(st.st_mode)) return SPECIAL;
            if (st.st_nlink == 0 || (st.st_nlink > 1 && can_hard_link(s->fd))) {
                return FORBIDDEN;
            }
        }
    }
    int rc = direct ? cache(s, 1) : 0;
    if (!rc && mode == 1 && ftruncate(s->fd, 0) < 0) rc = error(errno);
    if (!rc && s->writable) rc = preallocate(s->fd, reserve_bytes, mode == 0);
    return rc;
}

int blood_mediaio_open_dir(uint64_t owner, const uint8_t *p, size_t n, int nofollow, uint64_t *key) {
    char path[PATH_MAX];
    if (!owner || path_copy(path, p, n)) return INVALID;
    Slot *s = reserve(owner, key);
    if (!s) return EMFILE;
    int flags = O_RDONLY | O_DIRECTORY | O_CLOEXEC | (nofollow ? O_NOFOLLOW : 0);
    int fd;
    do fd = open(path, flags); while (fd < 0 && errno == EINTR);
    if (fd < 0) {
        int e = errno;
        if (nofollow && e == ENOTDIR) {
            struct stat st;
            if (lstat(path, &st) == 0 && S_ISLNK(st.st_mode)) e = ELOOP;
        }
        return finish(s, error(e), 1);
    }
    s->fd = fd;
    s->is_dir = 1;
    return finish(s, 0, 0);
}

int blood_mediaio_open_sub_dir(uint64_t owner, uint64_t dir_key, const uint8_t *p, size_t n, uint64_t *key) {
    char leaf[NAME_MAX + 1];
    if (!owner || leaf_copy(leaf, p, n)) return INVALID;
    Slot *child = reserve(owner, key);
    if (!child) return EMFILE;
    Slot *ds = pin(dir_key);
    if (!ds || !ds->is_dir || ds->fd < 0) {
        if (ds) (void)finish(ds, 0, 0);
        return finish(child, BAD_HANDLE, 1);
    }
    int fd;
    do fd = openat(ds->fd, leaf, O_RDONLY | O_DIRECTORY | O_NOFOLLOW | O_CLOEXEC);
    while (fd < 0 && errno == EINTR);
    int e = errno;
    if (fd < 0 && e == ENOTDIR) {
        struct stat st;
        if (fstatat(ds->fd, leaf, &st, AT_SYMLINK_NOFOLLOW) == 0 && S_ISLNK(st.st_mode)) e = ELOOP;
    }
    (void)finish(ds, 0, 0);
    if (fd < 0) return finish(child, error(e), 1);
    child->fd = fd;
    child->is_dir = 1;
    return finish(child, 0, 0);
}

int blood_mediaio_list_open(uint64_t owner, uint64_t dir_key, uint64_t *key) {
    if (!owner) return INVALID;
    Slot *iter = reserve(owner, key);
    if (!iter) return EMFILE;
    Slot *ds = pin(dir_key);
    if (!ds || !ds->is_dir || ds->fd < 0) {
        if (ds) (void)finish(ds, 0, 0);
        return finish(iter, BAD_HANDLE, 1);
    }
    int dup_fd = fcntl(ds->fd, F_DUPFD_CLOEXEC, 0);
    int e = errno;
    (void)finish(ds, 0, 0);
    if (dup_fd < 0) return finish(iter, error(e), 1);
    (void)lseek(dup_fd, 0, SEEK_SET);
    DIR *d = fdopendir(dup_fd);
    if (!d) {
        e = errno;
        (void)close(dup_fd);
        return finish(iter, error(e), 1);
    }
    iter->dir = d;
    iter->fd = dirfd(d);
    return finish(iter, 0, 0);
}

int blood_mediaio_open_at(uint64_t owner, uint64_t dir_key, const uint8_t *p, size_t n, int mode,
                          int nofollow, int direct, uint32_t perm, uint64_t reserve_bytes, uint64_t *key) {
    char leaf[NAME_MAX + 1];
    if (!owner || perm > 0777 || mode < 0 || mode > 3 || leaf_copy(leaf, p, n)) return INVALID;
    Slot *child = reserve(owner, key);
    if (!child) return EMFILE;
    Slot *ds = pin(dir_key);
    if (!ds || !ds->is_dir || ds->fd < 0) {
        if (ds) (void)finish(ds, 0, 0);
        return finish(child, BAD_HANDLE, 1);
    }
    child->writable = mode != 3;
    int flags = (child->writable ? O_RDWR : O_RDONLY) | O_NONBLOCK | O_CLOEXEC | O_NOCTTY;
    if (mode <= 1) flags |= O_CREAT;
    if (mode == 0) flags |= O_EXCL;
    if (nofollow) flags |= O_NOFOLLOW;
    int fd;
    do fd = openat(ds->fd, leaf, flags, (mode_t)perm);
    while (fd < 0 && errno == EINTR);
    int e = errno;
    (void)finish(ds, 0, 0);
    if (fd < 0) return finish(child, error(e), 1);
    child->fd = fd;
    int rc = validate_opened_file(child, mode, direct, reserve_bytes);
    return finish(child, rc, rc != 0);
}

static int atomic_write_in(int dir, const char *name, const uint8_t *data, size_t size, uint32_t perm, int allow_replace) {
    struct stat st;
    if (!fstatat(dir, name, &st, AT_SYMLINK_NOFOLLOW)) {
        if (S_ISLNK(st.st_mode)) return LINK;
        if (!allow_replace) return EXISTS;
        if (!S_ISREG(st.st_mode)) return SPECIAL;
    } else if (errno != ENOENT) return error(errno);

    static _Atomic uint64_t sequence;
    char temp[27] = ".mediaio-";
    int fd = -1;
    for (int i = 0; i < 64; i++) {
        hex(temp + 9, ((uint64_t)getpid() << 32) ^ atomic_fetch_add(&sequence, 1));
        if (!strcmp(temp, name)) continue;
        fd = openat(dir, temp, O_CREAT | O_EXCL | O_CLOEXEC | O_NOFOLLOW | O_WRONLY, (mode_t)perm);
        if (fd >= 0) break;
        int e = errno;
        if (e != EEXIST) return error(e);
    }
    if (fd < 0) return EXISTS;
    struct iovec v = {(void *)data, size};
    int rc = write_all(fd, 0, &v, 1);
    if (!rc) rc = flush(fd, 1);
    if (close(fd) < 0 && !rc) rc = error(errno);
    if (!rc) {
        if (allow_replace) {
            if (renameat(dir, temp, dir, name) < 0) rc = error(errno);
        } else {
            rc = publish_noreplace(dir, temp, name, data, size, perm);
        }
    }
    if (rc) (void)unlinkat(dir, temp, 0);
    if (!rc) {
        int r;
        do r = fsync(dir); while (r < 0 && errno == EINTR);
        if (r < 0) rc = error(errno);
    }
    return rc;
}

int blood_mediaio_atomic_at(uint64_t dir_key, const uint8_t *p, size_t n,
                            const uint8_t *data, size_t size, uint32_t perm) {
    char leaf[NAME_MAX + 1];
    if (perm > 0777 || leaf_copy(leaf, p, n)) return INVALID;
    Slot *ds = pin(dir_key);
    if (!ds || !ds->is_dir || ds->fd < 0) {
        if (ds) (void)finish(ds, 0, 0);
        return BAD_HANDLE;
    }
    int rc = atomic_write_in(ds->fd, leaf, data, size, perm, 1);
    return finish(ds, rc, 0);
}

int blood_mediaio_sync_dir_fd(uint64_t dir_key) {
    Slot *ds = pin(dir_key);
    if (!ds || !ds->is_dir || ds->fd < 0) {
        if (ds) (void)finish(ds, 0, 0);
        return BAD_HANDLE;
    }
    int r;
    do r = fsync(ds->fd); while (r < 0 && errno == EINTR);
    return finish(ds, r < 0 ? error(errno) : 0, 0);
}
static int pin_two(uint64_t k1, uint64_t k2, Slot **out1, Slot **out2) {
    uint32_t i1 = (uint32_t)k1;
    uint32_t i2 = (uint32_t)k2;
    if (i1 >= SLOTS || i2 >= SLOTS || i1 == i2) return BAD_HANDLE;
    Slot *first = pin(i1 < i2 ? k1 : k2);
    if (!first) return BAD_HANDLE;
    Slot *second = pin(i1 < i2 ? k2 : k1);
    if (!second) {
        (void)finish(first, 0, 0);
        return BAD_HANDLE;
    }
    *out1 = i1 < i2 ? first : second;
    *out2 = i1 < i2 ? second : first;
    return 0;
}

static int lock_unsupported_errno(int e) {
    return e == ENOLCK || e == ENOTSUP || e == EOPNOTSUPP;
}

int blood_mediaio_atomic_new_at(uint64_t dir_key, const uint8_t *p, size_t n,
                                const uint8_t *data, size_t size, uint32_t perm) {
    char leaf[NAME_MAX + 1];
    if (perm > 0777 || leaf_copy(leaf, p, n)) return INVALID;
    Slot *ds = pin(dir_key);
    if (!ds || !ds->is_dir || ds->fd < 0) {
        if (ds) (void)finish(ds, 0, 0);
        return BAD_HANDLE;
    }
    int rc = atomic_write_in(ds->fd, leaf, data, size, perm, 0);
    return finish(ds, rc, 0);
}

int blood_mediaio_open_dir_strict(uint64_t owner, const uint8_t *p, size_t n, uint64_t *key) {
    char path[PATH_MAX];
    if (!owner || path_copy(path, p, n)) return INVALID;
    Slot *s = reserve(owner, key);
    if (!s) return EMFILE;
    int fd = open_dir_strict(path);
    if (fd < 0) {
        int e = errno;
        if (e == ENOTDIR) {
            struct stat st;
            if (lstat(path, &st) == 0 && S_ISLNK(st.st_mode)) e = ELOOP;
        }
        return finish(s, error(e), 1);
    }
    s->fd = fd;
    s->is_dir = 1;
    return finish(s, 0, 0);
}

int blood_mediaio_dup_dir(uint64_t owner, uint64_t dir_key, uint64_t *key) {
    if (!owner) return INVALID;
    Slot *child = reserve(owner, key);
    if (!child) return EMFILE;
    Slot *ds = pin(dir_key);
    if (!ds || !ds->is_dir || ds->fd < 0) {
        if (ds) (void)finish(ds, 0, 0);
        return finish(child, BAD_HANDLE, 1);
    }
    // Prefer a fresh open file description so directory offsets stay independent;
    // fall back to F_DUPFD_CLOEXEC when the directory has been unlinked.
    int fd;
    do fd = openat(ds->fd, ".", O_RDONLY | O_DIRECTORY | O_CLOEXEC);
    while (fd < 0 && errno == EINTR);
    int e = errno;
    if (fd < 0 && (e == ENOENT || e == EACCES || e == ENOTDIR)) {
        fd = fcntl(ds->fd, F_DUPFD_CLOEXEC, 0);
        e = errno;
    }
    (void)finish(ds, 0, 0);
    if (fd < 0) return finish(child, error(e), 1);
    child->fd = fd;
    child->is_dir = 1;
    return finish(child, 0, 0);
}

int blood_mediaio_dir_is_linked(uint64_t dir_key, int *linked) {
    *linked = 0;
    Slot *ds = pin(dir_key);
    if (!ds || !ds->is_dir || ds->fd < 0) {
        if (ds) (void)finish(ds, 0, 0);
        return BAD_HANDLE;
    }
    struct stat st;
    int rc = 0;
    if (fstat(ds->fd, &st) < 0) rc = error(errno);
    else *linked = (S_ISDIR(st.st_mode) && st.st_nlink > 0) ? 1 : 0;
#ifdef __APPLE__
    if (rc == 0 && *linked) {
        // APFS keeps st_nlink >= 2 after rmdir on an open directory descriptor;
        // confirm the kernel path still names this exact directory inode.
        char cur[MAXPATHLEN];
        memset(cur, 0, sizeof(cur));
        if (fcntl(ds->fd, F_GETPATH, cur) < 0) {
            if (errno == ENOENT || errno == ENOTDIR) *linked = 0;
            else rc = error(errno);
        } else {
            struct stat pst;
            if (lstat(cur, &pst) == 0) {
                *linked = (S_ISDIR(pst.st_mode) && pst.st_dev == st.st_dev && pst.st_ino == st.st_ino) ? 1 : 0;
            } else if (errno == ENOENT || errno == ENOTDIR) {
                *linked = 0;
            } else {
                rc = error(errno);
            }
        }
    }
#endif
    return finish(ds, rc, 0);
}

int blood_mediaio_file_matches_at(uint64_t dir_key, const uint8_t *p, size_t n, uint64_t file_key, int *same) {
    char leaf[NAME_MAX + 1];
    *same = 0;
    if (leaf_copy(leaf, p, n)) return INVALID;
    Slot *ds = NULL;
    Slot *fs = NULL;
    int prc = pin_two(dir_key, file_key, &ds, &fs);
    if (prc) return prc;
    int rc = 0;
    if (!ds->is_dir || ds->fd < 0 || fs->is_dir || fs->dir || fs->fd < 0) {
        rc = BAD_HANDLE;
    } else {
        struct stat fst, nst;
        if (fstat(fs->fd, &fst) < 0) {
            rc = error(errno);
        } else if (!S_ISREG(fst.st_mode) || fst.st_nlink == 0) {
            *same = 0;
        } else if (fstatat(ds->fd, leaf, &nst, AT_SYMLINK_NOFOLLOW) == 0) {
            if (S_ISREG(nst.st_mode) && nst.st_dev == fst.st_dev && nst.st_ino == fst.st_ino) {
                *same = 1;
            }
        } else if (errno != ENOENT && errno != ENOTDIR) {
            rc = error(errno);
        }
    }
    (void)finish(fs, 0, 0);
    return finish(ds, rc, 0);
}

int blood_mediaio_create_sub_dir_at(uint64_t owner, uint64_t dir_key, const uint8_t *p, size_t n,
                                    uint32_t perm, uint64_t *key) {
    char leaf[NAME_MAX + 1];
    if (!owner || perm > 0777 || leaf_copy(leaf, p, n)) return INVALID;
    Slot *child = reserve(owner, key);
    if (!child) return EMFILE;
    Slot *ds = pin(dir_key);
    if (!ds || !ds->is_dir || ds->fd < 0) {
        if (ds) (void)finish(ds, 0, 0);
        return finish(child, BAD_HANDLE, 1);
    }
    int rc = 0;
    if (mkdirat(ds->fd, leaf, (mode_t)perm) < 0) {
        rc = error(errno);
    } else {
        int fd;
        do fd = openat(ds->fd, leaf, O_RDONLY | O_DIRECTORY | O_NOFOLLOW | O_CLOEXEC);
        while (fd < 0 && errno == EINTR);
        if (fd < 0) {
            int e = errno;
            if (e == ENOTDIR) {
                struct stat st;
                if (fstatat(ds->fd, leaf, &st, AT_SYMLINK_NOFOLLOW) == 0 && S_ISLNK(st.st_mode)) e = ELOOP;
            }
            rc = error(e);
        } else {
            int r;
            do r = fsync(ds->fd); while (r < 0 && errno == EINTR);
            if (r < 0 && errno != EINVAL && errno != ENOTSUP && errno != EOPNOTSUPP) {
                rc = error(errno);
                (void)close(fd);
            } else {
                child->fd = fd;
                child->is_dir = 1;
            }
        }
    }
    (void)finish(ds, 0, 0);
    return finish(child, rc, rc != 0);
}

static int rename_noreplace_in(int dir_fd, const char *from, const char *to) {
#ifdef __APPLE__
    if (renameatx_np(dir_fd, from, dir_fd, to, RENAME_EXCL) == 0) return 0;
    int e = errno;
    if (e == ENOTSUP || e == EOPNOTSUPP) return UNSUPPORTED;
    return error(e);
#elif defined(SYS_renameat2)
    if (syscall(SYS_renameat2, dir_fd, from, dir_fd, to, RENAME_NOREPLACE) == 0) return 0;
    int e = errno;
    if (e == ENOSYS || e == EINVAL || e == EOPNOTSUPP || e == ENOTSUP) return UNSUPPORTED;
    return error(e);
#else
    (void)dir_fd; (void)from; (void)to;
    return UNSUPPORTED;
#endif
}

static int rename_fallback_in(int dir_fd, const char *from, const char *to) {
    struct stat dst;
    if (fstatat(dir_fd, to, &dst, AT_SYMLINK_NOFOLLOW) == 0) return EXISTS;
    if (errno != ENOENT) return error(errno);
    if (renameat(dir_fd, from, dir_fd, to) < 0) return error(errno);
    return 0;
}

int blood_mediaio_rename_dir_at(uint64_t dir_key, uint64_t child_key,
                                const uint8_t *fp, size_t fn, const uint8_t *tp, size_t tn,
                                int allow_fallback) {
    char from[NAME_MAX + 1];
    char to[NAME_MAX + 1];
    if (leaf_copy(from, fp, fn) || leaf_copy(to, tp, tn)) return INVALID;
    Slot *ds = NULL;
    Slot *cs = NULL;
    int prc = pin_two(dir_key, child_key, &ds, &cs);
    if (prc) return prc;
    int rc = 0;
    if (!ds->is_dir || ds->fd < 0 || !cs->is_dir || cs->fd < 0) {
        rc = BAD_HANDLE;
    } else {
        struct stat cst, ost;
        if (fstat(cs->fd, &cst) < 0) {
            rc = error(errno);
        } else if (!S_ISDIR(cst.st_mode)) {
            rc = SPECIAL;
        } else if (fstatat(ds->fd, from, &ost, AT_SYMLINK_NOFOLLOW) < 0) {
            rc = error(errno);
        } else if (!S_ISDIR(ost.st_mode) || ost.st_dev != cst.st_dev || ost.st_ino != cst.st_ino) {
            rc = FORBIDDEN;
        } else if (strcmp(from, to) != 0) {
            rc = rename_noreplace_in(ds->fd, from, to);
            if (rc == UNSUPPORTED) {
                rc = allow_fallback ? rename_fallback_in(ds->fd, from, to) : FORBIDDEN;
            }
            if (!rc) {
                struct stat nst;
                if (fstatat(ds->fd, to, &nst, AT_SYMLINK_NOFOLLOW) < 0 ||
                    !S_ISDIR(nst.st_mode) || nst.st_dev != cst.st_dev || nst.st_ino != cst.st_ino) {
                    (void)rename_noreplace_in(ds->fd, to, from);
                    rc = FORBIDDEN;
                } else {
                    int r;
                    do r = fsync(ds->fd); while (r < 0 && errno == EINTR);
                    if (r < 0 && errno != EINVAL && errno != ENOTSUP && errno != EOPNOTSUPP) rc = error(errno);
                }
            }
        }
    }
    (void)finish(cs, 0, 0);
    return finish(ds, rc, 0);
}

int blood_mediaio_publish_file_at(uint64_t dir_key, uint64_t file_key,
                                  const uint8_t *fp, size_t fn, const uint8_t *tp, size_t tn,
                                  int allow_fallback) {
    char from[NAME_MAX + 1];
    char to[NAME_MAX + 1];
    if (leaf_copy(from, fp, fn) || leaf_copy(to, tp, tn)) {
        (void)blood_mediaio_close(file_key);
        return INVALID;
    }
    Slot *ds = NULL;
    Slot *fs = NULL;
    int prc = pin_two(dir_key, file_key, &ds, &fs);
    if (prc) {
        (void)blood_mediaio_close(file_key);
        return prc;
    }
    int rc = 0;
    if (!ds->is_dir || ds->fd < 0 || fs->is_dir || fs->dir || fs->fd < 0) {
        rc = BAD_HANDLE;
    } else {
        struct stat fst, ost;
        if (fstat(fs->fd, &fst) < 0) {
            rc = error(errno);
        } else if (!S_ISREG(fst.st_mode)) {
            rc = SPECIAL;
        } else if (fstatat(ds->fd, from, &ost, AT_SYMLINK_NOFOLLOW) < 0) {
            rc = error(errno);
        } else if (!S_ISREG(ost.st_mode) || ost.st_dev != fst.st_dev || ost.st_ino != fst.st_ino) {
            rc = FORBIDDEN;
        } else if (strcmp(from, to) != 0) {
            rc = rename_noreplace_in(ds->fd, from, to);
            if (rc == UNSUPPORTED) {
                if (linkat(ds->fd, from, ds->fd, to, 0) == 0) {
                    (void)unlinkat(ds->fd, from, 0);
                    rc = 0;
                } else {
                    int le = errno;
                    if (le == ENOTSUP || le == EOPNOTSUPP || le == EPERM || le == EXDEV) {
                        rc = allow_fallback ? rename_fallback_in(ds->fd, from, to) : FORBIDDEN;
                    } else {
                        rc = error(le);
                    }
                }
            }
            if (!rc) {
                struct stat nst;
                if (fstatat(ds->fd, to, &nst, AT_SYMLINK_NOFOLLOW) < 0 ||
                    !S_ISREG(nst.st_mode) || nst.st_dev != fst.st_dev || nst.st_ino != fst.st_ino) {
                    (void)rename_noreplace_in(ds->fd, to, from);
                    rc = FORBIDDEN;
                } else {
                    int r;
                    do r = fsync(ds->fd); while (r < 0 && errno == EINTR);
                    if (r < 0 && errno != EINVAL && errno != ENOTSUP && errno != EOPNOTSUPP) rc = error(errno);
                }
            }
        }
    }
    int crc = finish(fs, 0, 1);
    if (!rc && crc) rc = crc;
    return finish(ds, rc, 0);
}

int blood_mediaio_discard_file_at(uint64_t dir_key, uint64_t file_key, const uint8_t *p, size_t n) {
    char leaf[NAME_MAX + 1];
    if (leaf_copy(leaf, p, n)) {
        (void)blood_mediaio_close(file_key);
        return INVALID;
    }
    Slot *ds = NULL;
    Slot *fs = NULL;
    int prc = pin_two(dir_key, file_key, &ds, &fs);
    if (prc) {
        (void)blood_mediaio_close(file_key);
        return prc;
    }
    int rc = 0;
    if (!ds->is_dir || ds->fd < 0 || fs->is_dir || fs->dir || fs->fd < 0) {
        rc = BAD_HANDLE;
    } else {
        if (fs->writable) {
            int tr;
            do tr = ftruncate(fs->fd, 0); while (tr < 0 && errno == EINTR);
        }
        struct stat fst, ost;
        if (fstat(fs->fd, &fst) < 0) {
            rc = error(errno);
        } else if (S_ISREG(fst.st_mode) && fst.st_nlink > 0) {
            if (fstatat(ds->fd, leaf, &ost, AT_SYMLINK_NOFOLLOW) == 0) {
                if (S_ISREG(ost.st_mode) && ost.st_dev == fst.st_dev && ost.st_ino == fst.st_ino) {
                    if (unlinkat(ds->fd, leaf, 0) < 0 && errno != ENOENT) rc = error(errno);
                }
            } else if (errno != ENOENT && errno != ENOTDIR) {
                rc = error(errno);
            }
        }
    }
    int crc = finish(fs, 0, 1);
    if (!rc && crc) rc = crc;
    return finish(ds, rc, 0);
}

int blood_mediaio_probe_fd(uint64_t dir_key, Volume *out) {
    Slot *ds = pin(dir_key);
    if (!ds || !ds->is_dir || ds->fd < 0) {
        if (ds) (void)finish(ds, 0, 0);
        return BAD_HANDLE;
    }
    struct stat st;
    struct statfs fs;
    int rc = 0;
    if (fstat(ds->fd, &st) < 0 || fstatfs(ds->fd, &fs) < 0) {
        rc = error(errno);
    } else {
        out->device = (uint64_t)st.st_dev;
        out->block = (uint64_t)fs.f_bsize;
        out->total = product(out->block, fs.f_blocks);
        out->avail = product(out->block, fs.f_bavail);
#ifdef __APPLE__
        const char *name = fs.f_fstypename;
        out->length = strnlen(name, sizeof(fs.f_fstypename));
        out->readonly = !!(fs.f_flags & MNT_RDONLY);
        out->remote = !(fs.f_flags & MNT_LOCAL);
#else
        char other[17];
        const char *name = linux_fs((uint32_t)fs.f_type, other);
        out->readonly = !!(fs.f_flags & ST_RDONLY);
        out->remote = !strcmp(name, "smb") || !strcmp(name, "nfs");
        out->length = strlen(name);
#endif
        if (out->length > sizeof(out->name)) rc = INVALID;
        else memcpy(out->name, name, out->length);
    }
    return finish(ds, rc, 0);
}

int blood_mediaio_acquire_lease(uint64_t owner, uint64_t dir_key, const uint8_t *p, size_t n, uint64_t *key) {
    char leaf[NAME_MAX + 1];
    *key = 0;
    if (!owner || leaf_copy(leaf, p, n)) return INVALID;
    uint64_t minted = 0;
    Slot *child = reserve(owner, &minted);
    if (!child) return EMFILE;
    Slot *ds = pin(dir_key);
    if (!ds || !ds->is_dir || ds->fd < 0) {
        if (ds) (void)finish(ds, 0, 0);
        return finish(child, BAD_HANDLE, 1);
    }
    // Lock a fresh open file description for the directory inode first so
    // unlinking or replacing the lock file cannot split the lease domain,
    // and closing the lease releases the lock without affecting ds->fd.
    int dfd;
    do dfd = openat(ds->fd, ".", O_RDONLY | O_DIRECTORY | O_CLOEXEC);
    while (dfd < 0 && errno == EINTR);
    if (dfd < 0) {
        int de = errno;
        (void)finish(ds, 0, 0);
        return finish(child, error(de), 1);
    }
    int dir_locked = 0;
    int fl;
    do fl = flock(dfd, LOCK_EX | LOCK_NB); while (fl < 0 && errno == EINTR);
    if (fl == 0) {
        dir_locked = 1;
    } else if (!lock_unsupported_errno(errno)) {
        int fe = errno;
        (void)close(dfd);
        (void)finish(ds, 0, 0);
        return finish(child, error(fe), 1);
    }
    int fd;
    int writable = 1;
    do fd = openat(ds->fd, leaf, O_RDWR | O_CREAT | O_NOFOLLOW | O_NONBLOCK | O_CLOEXEC | O_NOCTTY, (mode_t)0600);
    while (fd < 0 && errno == EINTR);
    int e = errno;
    if (fd < 0 && (e == EACCES || e == EPERM)) {
        // An existing read-only lock file in a writable folder can still take flock(LOCK_EX).
        do fd = openat(ds->fd, leaf, O_RDONLY | O_NOFOLLOW | O_NONBLOCK | O_CLOEXEC | O_NOCTTY);
        while (fd < 0 && errno == EINTR);
        if (fd >= 0) writable = 0;
        else if (errno != ENOENT) e = errno;
    }
    (void)finish(ds, 0, 0);
    if (fd < 0) {
        (void)close(dfd);
        return finish(child, error(e), 1);
    }
    struct stat st;
    int rc = 0;
    int file_locked = 0;
    if (fstat(fd, &st) < 0) rc = error(errno);
    else if (!S_ISREG(st.st_mode)) rc = SPECIAL;
    else if (st.st_nlink == 0 || (st.st_nlink > 1 && can_hard_link(fd))) rc = FORBIDDEN;
    else {
        do fl = flock(fd, LOCK_EX | LOCK_NB); while (fl < 0 && errno == EINTR);
        if (fl == 0) {
            file_locked = 1;
            if (fstat(fd, &st) < 0) rc = error(errno);
            else if (!S_ISREG(st.st_mode)) rc = SPECIAL;
            else if (st.st_nlink == 0 || (st.st_nlink > 1 && can_hard_link(fd))) rc = FORBIDDEN;
        } else if (!lock_unsupported_errno(errno)) {
            rc = error(errno);
        }
    }
    if (rc) {
        (void)close(fd);
        (void)close(dfd);
        return finish(child, rc, 1);
    }
    if (!dir_locked && !file_locked) {
        // Volume does not support advisory locks: signal inactive lease (*key = 0).
        (void)close(fd);
        (void)close(dfd);
        return finish(child, 0, 1);
    }
    child->fd = fd;
    child->aux_fd = dfd;
    child->writable = writable;
    *key = minted;
    return finish(child, 0, 0);
}

int blood_mediaio_is_locked_at(uint64_t dir_key, const uint8_t *p, size_t n, int *locked) {
    char leaf[NAME_MAX + 1];
    *locked = 0;
    if (leaf_copy(leaf, p, n)) return INVALID;
    Slot *ds = pin(dir_key);
    if (!ds || !ds->is_dir || ds->fd < 0) {
        if (ds) (void)finish(ds, 0, 0);
        return BAD_HANDLE;
    }
    int fd;
    do fd = openat(ds->fd, leaf, O_RDWR | O_NOFOLLOW | O_NONBLOCK | O_CLOEXEC | O_NOCTTY);
    while (fd < 0 && errno == EINTR);
    int e = errno;
    if (fd < 0 && (e == EACCES || e == EPERM)) {
        // flock(LOCK_EX) works on a read-only descriptor on Linux and macOS.
        do fd = openat(ds->fd, leaf, O_RDONLY | O_NOFOLLOW | O_NONBLOCK | O_CLOEXEC | O_NOCTTY);
        while (fd < 0 && errno == EINTR);
        e = errno;
    }
    (void)finish(ds, 0, 0);
    if (fd < 0) {
        if (e == ENOENT || e == EROFS) return 0;
        return error(e);
    }
    struct stat st;
    int rc = 0;
    if (fstat(fd, &st) < 0) {
        rc = error(errno);
    } else if (!S_ISREG(st.st_mode)) {
        rc = SPECIAL;
    } else {
        int fl;
        do fl = flock(fd, LOCK_EX | LOCK_NB); while (fl < 0 && errno == EINTR);
        if (fl < 0) {
            int fe = errno;
            if (fe == EWOULDBLOCK || fe == EAGAIN) *locked = 1;
            else if (!lock_unsupported_errno(fe)) rc = error(fe);
        }
    }
    (void)close(fd);
    return rc;
}
