// Linux process, pipe and file-descriptor operations for the helper.
#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <limits.h>
#include <poll.h>
#include <signal.h>
#include <stdbool.h>
#include <stdint.h>
#include <stdlib.h>
#include <string.h>
#include <sys/prctl.h>
#include <sys/stat.h>
#include <time.h>
#include <unistd.h>

int br_output = -1;
static volatile sig_atomic_t stopping;

static void on_signal(int sig) {
    (void)sig;
    if (stopping) return;
    stopping = 1;
    // Allow normal display cleanup, even on parent death. A wedged GTK
    // thread cannot return to the event loop to observe the flag.
    alarm(2);
}

bool br_stopped(void) { return stopping != 0; }
uint32_t br_pid(void) { return (uint32_t)getpid(); }

uint64_t br_now(void) {
    struct timespec ts;
    clock_gettime(CLOCK_MONOTONIC, &ts);
    return (uint64_t)ts.tv_sec * 1000000 + ts.tv_nsec / 1000;
}

void br_sleep(uint32_t ms) {
    struct timespec ts = {ms / 1000, (ms % 1000) * 1000000L};
    if (!stopping) nanosleep(&ts, NULL);
}

bool br_isolate(void) {
    pid_t parent = getppid();
    struct sigaction act = {.sa_handler = on_signal};
    sigemptyset(&act.sa_mask);
    sigset_t unblock;
    sigemptyset(&unblock);
    sigaddset(&unblock, SIGALRM);
    sigaddset(&unblock, SIGTERM);
    if (signal(SIGALRM, SIG_DFL) == SIG_ERR || sigaction(SIGTERM, &act, NULL) ||
        sigaction(SIGINT, &act, NULL) || sigaction(SIGHUP, &act, NULL) ||
        sigprocmask(SIG_UNBLOCK, &unblock, NULL) || prctl(PR_SET_PDEATHSIG, SIGTERM) ||
        parent != getppid()) return false;
    signal(SIGPIPE, SIG_IGN);

    // The web process must neither write to nor keep open the record pipe.
    br_output = fcntl(STDOUT_FILENO, F_DUPFD_CLOEXEC, 3);
    if (br_output < 0) return false;
    int null = open("/dev/null", O_WRONLY | O_CLOEXEC);
    if (null < 0 || dup2(null, STDOUT_FILENO) < 0) return false;
    close(null);
    int flags = fcntl(br_output, F_GETFL);
    return flags >= 0 && !fcntl(br_output, F_SETFL, flags | O_NONBLOCK);
}

int32_t br_read(uint8_t *data, size_t n) {
    ssize_t got;
    do {
        if (stopping) return 0;
        got = read(STDIN_FILENO, data, n);
    } while (got < 0 && errno == EINTR);
    return (int32_t)got;
}

int32_t br_write(const uint8_t *data, size_t n) {
    size_t at = 0;
    while (at < n) {
        ssize_t sent = write(br_output, data + at, n - at);
        if (sent > 0) at += (size_t)sent;
        else if (sent < 0 && errno == EAGAIN) break;
        else if (!sent || errno != EINTR) return -1;
    }
    return (int32_t)at;
}

bool br_drain(const uint8_t *data, size_t n, uint64_t until) {
    size_t at = 0;
    while (at < n) {
        int32_t sent = br_write(data + at, n - at);
        if (sent < 0) return false;
        at += (size_t)sent;
        if (at == n) break;
        uint64_t now = br_now();
        struct pollfd pfd = {br_output, POLLOUT, 0};
        if (now >= until || poll(&pfd, 1, (int)((until - now + 999) / 1000)) <= 0) return false;
    }
    return true;
}

static bool path_copy(char dst[PATH_MAX], const uint8_t *src, size_t n) {
    if (!n || n >= PATH_MAX || memchr(src, 0, n)) return false;
    memcpy(dst, src, n);
    dst[n] = 0;
    return true;
}

static int32_t copy_out(const char *s, uint8_t *dst, size_t cap) {
    if (!s) return -ENOENT;
    size_t n = strlen(s);
    if (n > cap) return -ENAMETOOLONG;
    memcpy(dst, s, n);
    return (int32_t)n;
}

int32_t br_get(const uint8_t *key, size_t n, uint8_t *dst, size_t cap) {
    char name[PATH_MAX];
    if (!path_copy(name, key, n)) return -EINVAL;
    if (name[0] != '/') return copy_out(getenv(name), dst, cap);
    // procfs reports size zero for the kernel and process attributes.
    int fd = open(name, O_RDONLY | O_CLOEXEC);
    if (fd < 0) return -errno;
    ssize_t got;
    do { got = read(fd, dst, cap); } while (got < 0 && errno == EINTR);
    int err = errno;
    close(fd);
    return got < 0 ? -err : (int32_t)got;
}

bool br_set(const uint8_t *key, size_t n, const uint8_t *value, size_t len) {
    char name[PATH_MAX], data[PATH_MAX];
    if (!path_copy(name, key, n)) return false;
    if (!len) return !unsetenv(name);
    return path_copy(data, value, len) && !setenv(name, data, 1);
}

int32_t br_realpath(const uint8_t *path, size_t n, uint8_t *dst, size_t cap) {
    char name[PATH_MAX], resolved[PATH_MAX];
    if (!path_copy(name, path, n)) return n >= PATH_MAX ? -ENAMETOOLONG : -EINVAL;
    if (!realpath(name, resolved)) return -errno;
    return copy_out(resolved, dst, cap);
}

// mode 0: regular file, mode 1: readable directory, mode 2: search-only ancestor (O_PATH).
int32_t br_open(int32_t dir, const uint8_t *path, size_t n, uint32_t mode) {
    char name[PATH_MAX];
    if (!path_copy(name, path, n)) return -EINVAL;
    int flags = O_NOFOLLOW | O_CLOEXEC;
    if (mode == 2u) {
        flags |= O_PATH | O_DIRECTORY;
    } else if (mode == 1u) {
        flags |= O_RDONLY | O_DIRECTORY | O_NONBLOCK;
    } else if (mode == 0u) {
        flags |= O_RDONLY | O_NONBLOCK;
    } else {
        return -EINVAL;
    }
    int fd = openat(dir < 0 ? AT_FDCWD : dir, name, flags);
    if (fd < 0) return -errno;
    if (mode == 0u) {
        // Opening a FIFO must never block the GTK thread.
        struct stat st;
        int err = fstat(fd, &st) ? errno : !S_ISREG(st.st_mode) ? EISDIR : 0;
        if (err) {
            close(fd);
            return -err;
        }
        int status = fcntl(fd, F_GETFL);
        if (status >= 0) (void)fcntl(fd, F_SETFL, status & ~O_NONBLOCK);
    }
    return fd;
}

void br_close(int32_t fd) {
    if (fd >= 0) close(fd);
}

int32_t br_error(int32_t code, uint8_t *dst, size_t n) {
    return copy_out(strerror(-code), dst, n);
}
