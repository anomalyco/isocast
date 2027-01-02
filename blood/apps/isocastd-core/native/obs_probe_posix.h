// Single detached-worker POSIX header reader for optional OBS import size
// probing. Shared by isocastd-linux and isocastd (macOS).
//
// Walks every path component with openat(O_NOFOLLOW | O_NONBLOCK) and checks
// fstatfs against a strict local-filesystem allowlist before descending or
// reading, so symlinks and network/automount/FUSE volumes are never followed.
// At most one detached worker thread exists at a time; if it stalls past the
// caller's deadline, the caller returns "busy" without starting another, and
// shutdown signals stop without ever joining or waiting on a stuck thread.
//
// Request format (raw bytes, no NUL required): "<offset>:<len>:<timeout_ms>:<abs_path>"
// Reply format (ASCII):
//   "busy"               - worker already busy or timed out
//   "<file_len>:<hex>"   - bytes read at offset (lowercase hex)
//   "" (return 0)        - skipped, missing, symlink, non-local, or error
// Uses manual digit parsing (avoids GLIBC_2.38 symbols on Linux).
#ifndef ISO_OBS_PROBE_POSIX_H
#define ISO_OBS_PROBE_POSIX_H

#include <errno.h>
#include <fcntl.h>
#include <limits.h>
#include <pthread.h>
#include <stdbool.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/stat.h>
#include <time.h>
#include <unistd.h>

#ifdef __APPLE__
#include <sys/param.h>
#include <sys/mount.h>
#else
#include <sys/vfs.h>
#endif

#define ISO_OP_MAX_READ 262144u
#define ISO_OP_MAX_TIMEOUT_MS 1000u
#define ISO_OP_IDLE_MS 5000u

static pthread_once_t g_op_once = PTHREAD_ONCE_INIT;
static pthread_mutex_t g_op_mu = PTHREAD_MUTEX_INITIALIZER;
static pthread_cond_t g_op_cv;
static bool g_op_running = false;
static bool g_op_busy = false;
static bool g_op_stop = false;
static bool g_op_has_job = false;
static uint64_t g_op_seq = 0;
static uint64_t g_op_done_seq = 0;
static char g_op_path[PATH_MAX];
static uint64_t g_op_off = 0;
static size_t g_op_want = 0;
static bool g_op_ok = false;
static uint64_t g_op_file_len = 0;
static size_t g_op_got = 0;
// Allocated once on first probe and never freed, so a stuck detached worker
// cannot touch freed memory after a caller times out or during shutdown.
static uint8_t *g_op_buf = NULL;

static void iso_op_init(void) {
#ifdef __APPLE__
    (void)pthread_cond_init(&g_op_cv, NULL);
#else
    pthread_condattr_t ca;
    if (pthread_condattr_init(&ca) == 0) {
        (void)pthread_condattr_setclock(&ca, CLOCK_MONOTONIC);
        (void)pthread_cond_init(&g_op_cv, &ca);
        (void)pthread_condattr_destroy(&ca);
    } else {
        (void)pthread_cond_init(&g_op_cv, NULL);
    }
#endif
}

static int iso_op_wait_ms(uint32_t ms) {
#ifdef __APPLE__
    struct timespec rel;
    rel.tv_sec = (time_t)(ms / 1000u);
    rel.tv_nsec = (long)((ms % 1000u) * 1000000u);
    return pthread_cond_timedwait_relative_np(&g_op_cv, &g_op_mu, &rel);
#else
    struct timespec ts;
    if (clock_gettime(CLOCK_MONOTONIC, &ts) != 0) return ETIMEDOUT;
    ts.tv_sec += (time_t)(ms / 1000u);
    ts.tv_nsec += (long)((ms % 1000u) * 1000000u);
    if (ts.tv_nsec >= 1000000000L) {
        ts.tv_sec += 1;
        ts.tv_nsec -= 1000000000L;
    }
    return pthread_cond_timedwait(&g_op_cv, &g_op_mu, &ts);
#endif
}

static uint64_t iso_op_now_ms(void) {
    struct timespec ts;
#ifdef __APPLE__
    if (clock_gettime(CLOCK_MONOTONIC, &ts) != 0) return 0;
#else
    if (clock_gettime(CLOCK_MONOTONIC, &ts) != 0) return 0;
#endif
    return (uint64_t)ts.tv_sec * 1000ULL + (uint64_t)ts.tv_nsec / 1000000ULL;
}

static bool iso_op_fd_local(int fd) {
    struct statfs fs;
    if (fstatfs(fd, &fs) != 0) return false;
#ifdef __APPLE__
    if ((fs.f_flags & MNT_LOCAL) == 0) return false;
    const char *t = fs.f_fstypename;
    return strcmp(t, "apfs") == 0 || strcmp(t, "hfs") == 0 ||
        strcmp(t, "msdos") == 0 || strcmp(t, "exfat") == 0 ||
        strcmp(t, "tmpfs") == 0;
#else
    switch ((uint32_t)fs.f_type) {
    case 0xef53u:     // ext2/ext3/ext4
    case 0x9123683eu: // btrfs
    case 0x58465342u: // xfs
    case 0x2fc12fc1u: // zfs
    case 0x01021994u: // tmpfs
    case 0x5346544eu: // ntfs
    case 0x4d44u:     // vfat/msdos
    case 0x2011bab0u: // exfat
        return true;
    default:
        return false;
    }
#endif
}

static int iso_op_open_local_nofollow(const char *path, uint64_t *file_len) {
    if (!path || path[0] != '/' || path[1] == '\0') return -1;
    int dirfd = open("/", O_RDONLY | O_DIRECTORY | O_CLOEXEC);
    if (dirfd < 0) return -1;
    if (!iso_op_fd_local(dirfd)) { close(dirfd); return -1; }
    const char *p = path + 1;
    char seg[NAME_MAX + 1];
    while (*p != '\0') {
        const char *slash = strchr(p, '/');
        size_t slen = slash ? (size_t)(slash - p) : strlen(p);
        if (slen == 0 || slen > NAME_MAX) { close(dirfd); return -1; }
        if ((slen == 1 && p[0] == '.') || (slen == 2 && p[0] == '.' && p[1] == '.')) {
            close(dirfd);
            return -1;
        }
        memcpy(seg, p, slen);
        seg[slen] = '\0';
        if (slash) {
            int next = openat(dirfd, seg, O_RDONLY | O_DIRECTORY | O_NOFOLLOW | O_NONBLOCK | O_CLOEXEC);
            close(dirfd);
            if (next < 0) return -1;
            if (!iso_op_fd_local(next)) { close(next); return -1; }
            dirfd = next;
            p = slash + 1;
            if (*p == '\0') { close(dirfd); return -1; }
        } else {
            int fd = openat(dirfd, seg, O_RDONLY | O_NOFOLLOW | O_NONBLOCK | O_CLOEXEC);
            close(dirfd);
            if (fd < 0) return -1;
            struct stat st;
            if (fstat(fd, &st) != 0 || !S_ISREG(st.st_mode) || st.st_size < 8 || !iso_op_fd_local(fd)) {
                close(fd);
                return -1;
            }
            *file_len = (uint64_t)st.st_size;
            return fd;
        }
    }
    close(dirfd);
    return -1;
}

static void *iso_op_worker(void *arg) {
    (void)arg;
    pthread_mutex_lock(&g_op_mu);
    for (;;) {
        while (!g_op_has_job && !g_op_stop) {
            int rc = iso_op_wait_ms(ISO_OP_IDLE_MS);
            if (rc == ETIMEDOUT && !g_op_has_job) {
                g_op_running = false;
                pthread_mutex_unlock(&g_op_mu);
                return NULL;
            }
        }
        if (g_op_stop) {
            if (g_op_has_job) {
                g_op_has_job = false;
                g_op_ok = false;
                g_op_got = 0;
                g_op_done_seq = g_op_seq;
                g_op_busy = false;
                pthread_cond_broadcast(&g_op_cv);
            }
            g_op_running = false;
            pthread_mutex_unlock(&g_op_mu);
            return NULL;
        }
        uint64_t seq = g_op_seq;
        char path[PATH_MAX];
        memcpy(path, g_op_path, sizeof path);
        uint64_t off = g_op_off;
        size_t want = g_op_want;
        uint8_t *buf = g_op_buf;
        g_op_has_job = false;
        pthread_mutex_unlock(&g_op_mu);

        bool ok = false;
        uint64_t flen = 0;
        size_t got = 0;
        if (buf && want > 0 && want <= ISO_OP_MAX_READ && off <= (uint64_t)INT64_MAX) {
            int fd = iso_op_open_local_nofollow(path, &flen);
            if (fd >= 0) {
                if (off < flen) {
                    uint64_t avail = flen - off;
                    size_t need = avail < (uint64_t)want ? (size_t)avail : want;
                    while (got < need) {
                        ssize_t r = pread(fd, buf + got, need - got, (off_t)(off + (uint64_t)got));
                        if (r < 0) {
                            if (errno == EINTR) continue;
                            break;
                        }
                        if (r == 0) break;
                        got += (size_t)r;
                    }
                    ok = got > 0;
                }
                close(fd);
            }
        }

        pthread_mutex_lock(&g_op_mu);
        g_op_ok = ok;
        g_op_file_len = flen;
        g_op_got = got;
        g_op_done_seq = seq;
        g_op_busy = false;
        pthread_cond_broadcast(&g_op_cv);
    }
}

static bool iso_op_parse_u64(const uint8_t *s, size_t len, size_t *pos, uint64_t *out) {
    size_t i = *pos;
    if (i >= len || s[i] < '0' || s[i] > '9') return false;
    uint64_t v = 0;
    while (i < len && s[i] >= '0' && s[i] <= '9') {
        uint64_t d = (uint64_t)(s[i] - '0');
        if (v > (UINT64_MAX - d) / 10ULL) return false;
        v = v * 10ULL + d;
        i++;
    }
    if (i >= len || s[i] != ':') return false;
    *pos = i + 1;
    *out = v;
    return true;
}

static uint64_t iso_op_write_busy(uint8_t *dst, size_t cap) {
    if (cap < 4) return 0;
    memcpy(dst, "busy", 4);
    return 4;
}

static uint64_t iso_obs_probe_read(const uint8_t *req, size_t req_len, uint8_t *dst, size_t cap) {
    if (!req || !dst || cap < 8) return 0;
    size_t pos = 0;
    uint64_t off = 0, want_u = 0, tmo_u = 0;
    if (!iso_op_parse_u64(req, req_len, &pos, &off)) return 0;
    if (!iso_op_parse_u64(req, req_len, &pos, &want_u)) return 0;
    if (!iso_op_parse_u64(req, req_len, &pos, &tmo_u)) return 0;
    if (want_u == 0 || want_u > ISO_OP_MAX_READ) return 0;
    if (tmo_u == 0) return iso_op_write_busy(dst, cap);
    uint32_t tmo_ms = tmo_u > ISO_OP_MAX_TIMEOUT_MS ? ISO_OP_MAX_TIMEOUT_MS : (uint32_t)tmo_u;
    size_t plen = req_len - pos;
    if (plen < 2 || plen >= PATH_MAX || req[pos] != '/') return 0;
    if (memchr(req + pos, '\0', plen) != NULL) return 0;

    (void)pthread_once(&g_op_once, iso_op_init);
    pthread_mutex_lock(&g_op_mu);
    if (g_op_stop) {
        pthread_mutex_unlock(&g_op_mu);
        return 0;
    }
    if (g_op_busy) {
        pthread_mutex_unlock(&g_op_mu);
        return iso_op_write_busy(dst, cap);
    }
    if (!g_op_buf) {
        g_op_buf = (uint8_t *)malloc(ISO_OP_MAX_READ);
        if (!g_op_buf) {
            pthread_mutex_unlock(&g_op_mu);
            return 0;
        }
    }
    if (!g_op_running) {
        pthread_attr_t attr;
        if (pthread_attr_init(&attr) != 0) {
            pthread_mutex_unlock(&g_op_mu);
            return 0;
        }
        (void)pthread_attr_setdetachstate(&attr, PTHREAD_CREATE_DETACHED);
        pthread_t th;
        int rc = pthread_create(&th, &attr, iso_op_worker, NULL);
        (void)pthread_attr_destroy(&attr);
        if (rc != 0) {
            pthread_mutex_unlock(&g_op_mu);
            return 0;
        }
        g_op_running = true;
    }
    uint64_t seq = ++g_op_seq;
    memcpy(g_op_path, req + pos, plen);
    g_op_path[plen] = '\0';
    g_op_off = off;
    g_op_want = (size_t)want_u;
    g_op_ok = false;
    g_op_got = 0;
    g_op_file_len = 0;
    g_op_busy = true;
    g_op_has_job = true;
    pthread_cond_broadcast(&g_op_cv);

    uint64_t start = iso_op_now_ms();
    uint64_t deadline = start + (uint64_t)tmo_ms;
    while (g_op_done_seq != seq) {
        uint64_t now = iso_op_now_ms();
        if (now >= deadline) {
            pthread_mutex_unlock(&g_op_mu);
            return iso_op_write_busy(dst, cap);
        }
        uint32_t rem = (uint32_t)(deadline - now);
        if (rem == 0) rem = 1;
        int rc = iso_op_wait_ms(rem);
        if (rc == ETIMEDOUT && g_op_done_seq != seq) {
            pthread_mutex_unlock(&g_op_mu);
            return iso_op_write_busy(dst, cap);
        }
    }
    if (!g_op_ok || g_op_got == 0) {
        pthread_mutex_unlock(&g_op_mu);
        return 0;
    }
    char hdr[32];
    int hw = snprintf(hdr, sizeof hdr, "%llu:", (unsigned long long)g_op_file_len);
    if (hw <= 0 || (size_t)hw >= sizeof hdr || (size_t)hw + g_op_got * 2u > cap) {
        pthread_mutex_unlock(&g_op_mu);
        return 0;
    }
    memcpy(dst, hdr, (size_t)hw);
    static const char hex[] = "0123456789abcdef";
    uint8_t *out = dst + (size_t)hw;
    size_t got = g_op_got;
    for (size_t i = 0; i < got; ++i) {
        uint8_t b = g_op_buf[i];
        out[i * 2u] = (uint8_t)hex[b >> 4];
        out[i * 2u + 1u] = (uint8_t)hex[b & 0x0fu];
    }
    pthread_mutex_unlock(&g_op_mu);
    return (uint64_t)((size_t)hw + got * 2u);
}

// Signal an idle worker to exit without ever waiting on a stuck worker.
static void iso_obs_probe_stop(void) {
    (void)pthread_once(&g_op_once, iso_op_init);
    pthread_mutex_lock(&g_op_mu);
    g_op_stop = true;
    pthread_cond_broadcast(&g_op_cv);
    pthread_mutex_unlock(&g_op_mu);
}

#endif
