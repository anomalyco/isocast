#define _GNU_SOURCE
#include "sys.h"

#include <dirent.h>
#include <errno.h>
#include <fcntl.h>
#include <limits.h>
#include <signal.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/prctl.h>
#include <sys/socket.h>
#include <sys/stat.h>
#include <sys/syscall.h>
#include <sys/uio.h>
#include <time.h>
#include <unistd.h>

static int g_rec_fd = -1;
static int g_media_fd = -1;

static int32_t copy_err(uint8_t *err, size_t cap, const char *msg) {
    if (!err || cap == 0 || !msg) return -1;
    size_t n = strlen(msg);
    if (n > cap) n = cap;
    memcpy(err, msg, n);
    return (int32_t)n;
}

int32_t isom_harden_parent(int32_t parent_pid, uint8_t *err, size_t err_cap) {
    // Install parent-death signal BEFORE checking the supplied parent PID so a
    // daemon exit between spawn and check cannot leave an orphaned helper.
    if (prctl(PR_SET_PDEATHSIG, SIGKILL) < 0) {
        return copy_err(err, err_cap, strerror(errno));
    }
    if (parent_pid <= 0 || (int32_t)getppid() != parent_pid) {
        return copy_err(err, err_cap, "daemon exited before helper startup");
    }
    // Sweep inherited descriptors > 2 before creating the private record fd.
    long cr = -1;
#ifdef SYS_close_range
    cr = syscall(SYS_close_range, 3u, ~0u, 0u);
#endif
    if (cr < 0) {
        DIR *d = opendir("/proc/self/fd");
        if (!d) {
            return copy_err(err, err_cap, "listing inherited descriptors");
        }
        int dir_fd = dirfd(d);
        int *fds = NULL;
        size_t count = 0;
        size_t cap = 0;
        struct dirent *ent;
        while ((ent = readdir(d)) != NULL) {
            if (ent->d_name[0] == '.') continue;
            long v = 0;
            bool digits = ent->d_name[0] != '\0';
            for (const char *p = ent->d_name; *p; ++p) {
                if (*p < '0' || *p > '9' || v > (INT_MAX - 9) / 10) {
                    digits = false;
                    break;
                }
                v = v * 10 + (*p - '0');
            }
            if (!digits || v <= 2) continue;
            if ((int)v == dir_fd) continue;
            if (count == cap) {
                size_t ncap = cap ? cap * 2u : 64u;
                int *nf = realloc(fds, ncap * sizeof(int));
                if (!nf) {
                    free(fds);
                    closedir(d);
                    return copy_err(err, err_cap, "out of memory listing descriptors");
                }
                fds = nf;
                cap = ncap;
            }
            fds[count++] = (int)v;
        }
        closedir(d);
        for (size_t i = 0; i < count; ++i) {
            (void)close(fds[i]);
        }
        free(fds);
    }
    return 0;
}

int32_t isom_setup_records(void) {
    if (g_rec_fd >= 0) return 0;
    signal(SIGPIPE, SIG_IGN);
    int dup_fd = fcntl(STDOUT_FILENO, F_DUPFD_CLOEXEC, 3);
    if (dup_fd < 0) return -1;
    int rc;
    do {
        rc = dup2(STDERR_FILENO, STDOUT_FILENO);
    } while (rc < 0 && errno == EINTR);
    if (rc < 0) {
        close(dup_fd);
        return -1;
    }
    g_rec_fd = dup_fd;
    return 0;
}

static int open_regular_nofollow(const uint8_t *path, size_t len) {
    if (!path || len <= 1 || len >= PATH_MAX || path[0] != '/' || path[len - 1] == '/') return -1;
    if (memchr(path, 0, len) != NULL) return -1;
    int dir = open("/", O_PATH | O_DIRECTORY | O_CLOEXEC);
    if (dir < 0) return -1;
    const uint8_t *p = path + 1;
    const uint8_t *end = path + len;
    while (p < end) {
        const uint8_t *slash = memchr(p, '/', (size_t)(end - p));
        size_t seg = slash ? (size_t)(slash - p) : (size_t)(end - p);
        if (seg == 0 || seg > NAME_MAX) { close(dir); return -1; }
        char comp[NAME_MAX + 1];
        memcpy(comp, p, seg);
        comp[seg] = '\0';
        if (strcmp(comp, ".") == 0 || strcmp(comp, "..") == 0) { close(dir); return -1; }
        bool more = (slash != NULL);
        int flags = (more ? (O_PATH | O_DIRECTORY) : (O_RDONLY | O_NONBLOCK)) | O_NOFOLLOW | O_CLOEXEC;
        int next = openat(dir, comp, flags);
        close(dir);
        if (next < 0) return -1;
        dir = next;
        p = more ? (slash + 1) : end;
    }
    struct stat st;
    if (fstat(dir, &st) != 0 || !S_ISREG(st.st_mode)) {
        close(dir);
        return -1;
    }
    int fl = fcntl(dir, F_GETFL);
    if (fl >= 0) (void)fcntl(dir, F_SETFL, fl & ~O_NONBLOCK);
    return dir;
}

int isom_media_fd(void) {
    return g_media_fd;
}

int isom_open_media_fd(const uint8_t *path, size_t path_len) {
    if (g_media_fd >= 0) return g_media_fd;
    int fd = open_regular_nofollow(path, path_len);
    if (fd >= 0) g_media_fd = fd;
    return g_media_fd;
}

int32_t isom_read_in(uint8_t *buf, size_t len) {
    size_t got = 0;
    while (got < len) {
        struct iovec iov = { .iov_base = buf + got, .iov_len = len - got };
        union {
            char buf[CMSG_SPACE(sizeof(int) * 4)];
            struct cmsghdr align;
        } ctrl;
        memset(&ctrl, 0, sizeof ctrl);
        struct msghdr msg;
        memset(&msg, 0, sizeof msg);
        msg.msg_iov = &iov;
        msg.msg_iovlen = 1;
        msg.msg_control = ctrl.buf;
        msg.msg_controllen = sizeof ctrl.buf;
        ssize_t n = recvmsg(STDIN_FILENO, &msg, MSG_CMSG_CLOEXEC);
        if (n < 0 && errno == ENOTSOCK) {
            n = read(STDIN_FILENO, buf + got, len - got);
            if (n > 0) {
                got += (size_t)n;
                continue;
            }
            if (n == 0) return 0;
            if (errno == EINTR) continue;
            return -1;
        }
        if (n < 0) {
            if (errno == EINTR) continue;
            return -1;
        }
        bool bad = (msg.msg_flags & MSG_CTRUNC) != 0;
        for (struct cmsghdr *cmsg = CMSG_FIRSTHDR(&msg); cmsg; cmsg = CMSG_NXTHDR(&msg, cmsg)) {
            if (cmsg->cmsg_level != SOL_SOCKET || cmsg->cmsg_type != SCM_RIGHTS) continue;
            if (cmsg->cmsg_len < CMSG_LEN(0)) { bad = true; continue; }
            size_t count = (cmsg->cmsg_len - CMSG_LEN(0)) / sizeof(int);
            const unsigned char *data = CMSG_DATA(cmsg);
            for (size_t i = 0; i < count; ++i) {
                int fd = -1;
                memcpy(&fd, data + i * sizeof(int), sizeof(int));
                if (fd < 0) { bad = true; continue; }
                struct stat st;
                if (bad || g_media_fd >= 0 || fstat(fd, &st) != 0 || !S_ISREG(st.st_mode)) {
                    close(fd);
                    bad = true;
                    continue;
                }
                int fl = fcntl(fd, F_GETFL);
                if (fl >= 0) (void)fcntl(fd, F_SETFL, fl & ~O_NONBLOCK);
                g_media_fd = fd;
            }
        }
        if (bad) return -1;
        if (n == 0) return 0;
        got += (size_t)n;
    }
    return 1;
}

int32_t isom_write_rec(const uint8_t *head, size_t head_len,
                       const uint8_t *body, size_t body_len) {
    if (g_rec_fd < 0) return -1;
    const uint8_t *h = head;
    size_t hl = head_len;
    const uint8_t *b = body;
    size_t bl = body_len;
    while (hl > 0 || bl > 0) {
        struct iovec iov[2];
        int iovcnt = 0;
        if (hl > 0) {
            iov[iovcnt].iov_base = (void *)h;
            iov[iovcnt].iov_len = hl;
            iovcnt++;
        }
        if (bl > 0) {
            iov[iovcnt].iov_base = (void *)b;
            iov[iovcnt].iov_len = bl;
            iovcnt++;
        }
        ssize_t n = writev(g_rec_fd, iov, iovcnt);
        if (n > 0) {
            size_t took = (size_t)n;
            size_t from_h = took < hl ? took : hl;
            h += from_h;
            hl -= from_h;
            size_t from_b = took - from_h;
            b += from_b;
            bl -= from_b;
            continue;
        }
        if (n == 0) return -1;
        if (errno == EINTR) continue;
        return -1;
    }
    return 0;
}

int32_t isom_read_file_prefix(const uint8_t *path, size_t path_len,
                              uint8_t *out, size_t cap) {
    if (!out) return -1;
    int fd = isom_open_media_fd(path, path_len);
    if (fd < 0) return -1;
    size_t total = 0;
    while (total < cap) {
        ssize_t n = pread(fd, out + total, cap - total, (off_t)total);
        if (n > 0) {
            total += (size_t)n;
            continue;
        }
        if (n == 0) break;
        if (errno == EINTR) continue;
        return -1;
    }
    return (int32_t)total;
}

bool isom_path_exists(const uint8_t *path, size_t path_len) {
    return isom_open_media_fd(path, path_len) >= 0;
}

uint32_t isom_cpu_count(void) {
    long n = sysconf(_SC_NPROCESSORS_ONLN);
    return n > 0 ? (uint32_t)n : 1u;
}

uint64_t isom_now_ns(void) {
    struct timespec ts;
    if (clock_gettime(CLOCK_MONOTONIC, &ts) != 0) return 0;
    return (uint64_t)ts.tv_sec * 1000000000ULL + (uint64_t)ts.tv_nsec;
}

void isom_sleep_ms(uint32_t ms) {
    struct timespec ts;
    ts.tv_sec = (time_t)(ms / 1000u);
    ts.tv_nsec = (long)(ms % 1000u) * 1000000L;
    while (nanosleep(&ts, &ts) < 0 && errno == EINTR) {}
}