#include <errno.h>
#include <fcntl.h>
#include <poll.h>
#include <signal.h>
#include <stdbool.h>
#include <stdint.h>
#include <stdlib.h>
#include <string.h>
#include <sys/socket.h>
#include "../../../pkg/reactor/posix/recv_bytes.h"
#include <sys/stat.h>
#include <sys/time.h>
#include <time.h>
#include <sys/un.h>
#include <unistd.h>
#include <sys/file.h>
#include <sys/resource.h>

// Raise the process soft descriptor limit toward the hard limit (capped at
// macOS OPEN_MAX = 10240) before opening sockets or child helpers.
void iso_raise_nofile(void) {
    const rlim_t target = 10240;
    struct rlimit limit;
    if (getrlimit(RLIMIT_NOFILE, &limit) != 0) return;
    rlim_t next = limit.rlim_max == RLIM_INFINITY || limit.rlim_max > target ? target : limit.rlim_max;
    if (limit.rlim_cur != RLIM_INFINITY && limit.rlim_cur < next) {
        limit.rlim_cur = next;
        (void)setrlimit(RLIMIT_NOFILE, &limit);
    }
}
#include <stdio.h>
#include <limits.h>

// Retain this non-inheritable descriptor until process exit, even on a
// failed startup. Never unlink the file: every contender locks the same inode.
int32_t iso_lock(const char *src, size_t n) {
    char path[PATH_MAX], pid[32];
    if (!n || n >= sizeof path || memchr(src, 0, n)) return -1;
    memcpy(path, src, n);
    path[n] = 0;
    int fd = open(path, O_RDWR | O_CREAT | O_CLOEXEC | O_NOFOLLOW | O_NONBLOCK, 0600);
    if (fd < 0) return -1;
    struct stat st;
    if (fstat(fd, &st) || !S_ISREG(st.st_mode) || st.st_uid != geteuid() || st.st_nlink != 1) {
        close(fd);
        return -1;
    }
    if (flock(fd, LOCK_EX | LOCK_NB)) {
        int result = errno == EWOULDBLOCK ? 1 : -1;
        close(fd);
        return result;
    }
    int count = snprintf(pid, sizeof pid, "%ld\n", (long)getpid());
    if (count <= 0 || count >= (int)sizeof pid || ftruncate(fd, 0) ||
        write(fd, pid, (size_t)count) != count) {
        close(fd);
        return -1;
    }
    return 0;
}

uint64_t iso_stamp(char *out, size_t cap) {
    static const char stamp[] =
#if __has_include("build.inc")
#include "build.inc"
#else
        "unknown::dev"
#endif
    ;
    if (cap < sizeof stamp - 1) return 0;
    memcpy(out, stamp, sizeof stamp - 1);
    return sizeof stamp - 1;
}

static const unsigned char library[] = {
#if __has_include("library.inc")
#include "library.inc"
#else
    0
#endif
};

uint64_t iso_embed(const char *parent, size_t n, char *out, size_t cap) {
    const char suffix[] = "/.shader-XXXXXX";
    if (sizeof library < 4 || n + sizeof suffix > cap || memchr(parent, 0, n)) return 0;
    memcpy(out, parent, n);
    memcpy(out + n, suffix, sizeof suffix);
    int fd = mkstemp(out);
    if (fd < 0) return 0;
    size_t pos = 0;
    while (pos < sizeof library) {
        ssize_t k = write(fd, library + pos, sizeof library - pos);
        if (k < 0 && errno == EINTR) continue;
        if (k <= 0) break;
        pos += k;
    }
    if (close(fd) || pos != sizeof library) { unlink(out); return 0; }
    return strlen(out);
}

void iso_unlink(const char *name, size_t len) {
    char path[1024];
    if (len < sizeof path) {
        memcpy(path, name, len);
        path[len] = 0;
        unlink(path);
    }
}

uint64_t iso_inode(const char *name, size_t len) {
    char path[1024];
    if (!len || len >= sizeof path || memchr(name, 0, len)) return 0;
    memcpy(path, name, len);
    path[len] = 0;
    struct stat st;
    return lstat(path, &st) ? 0 : (uint64_t)st.st_ino;
}

uint64_t iso_wall(void) {
    struct timeval tv;
    gettimeofday(&tv, NULL);
    return (uint64_t)tv.tv_sec * 1000 + tv.tv_usec / 1000;
}
int32_t iso_tz_offset(int64_t unix_sec) {
    time_t t = (time_t)unix_sec;
    struct tm lt;
    if (!localtime_r(&t, &lt)) return 0;
    return (int32_t)lt.tm_gmtoff;
}
uint64_t iso_pid(void) { return getpid(); }

bool iso_stdin_closed(void) {
    struct pollfd pfd = { .fd = 0, .events = POLLIN, .revents = 0 };
    int r;
    do r = poll(&pfd, 1, 0); while (r < 0 && errno == EINTR);
    if (r < 0) return true;
    if (r == 0) return false;
    if (pfd.revents & (POLLHUP | POLLERR | POLLNVAL)) return true;
    if (pfd.revents & POLLIN) {
        uint8_t byte = 0;
        ssize_t n;
        do n = read(0, &byte, 1); while (n < 0 && errno == EINTR);
        return n >= 0 || (errno != EAGAIN && errno != EWOULDBLOCK);
    }
    return false;
}
void iso_random(void *dst, size_t len) { arc4random_buf(dst, len); }

// Read one native stderr block or one credential datagram. Seed material
// stays out of logs. The relay drains the producer through EOF on shutdown.
int32_t iso_relay_read(void *dst, size_t cap) {
    static int seed = -2;
    if (seed == -2) {
        signal(SIGTERM, SIG_IGN);
        signal(SIGINT, SIG_IGN);
        signal(SIGHUP, SIG_IGN);
        int type = 0;
        socklen_t len = sizeof type;
        seed = (!getsockopt(3, SOL_SOCKET, SO_TYPE, &type, &len) && type == SOCK_DGRAM) ? 3 : -1;
    }
    for (;;) {
        struct pollfd p[2] = {{seed, POLLIN, 0}, {STDIN_FILENO, POLLIN, 0}};
        if (poll(p, 2, -1) < 0) {
            if (errno == EINTR) continue;
            return -1;
        }
        if (p[0].revents) {
            ssize_t n = blood_recv_bytes(seed, dst, cap, MSG_DONTWAIT);
            if (n < 0 && errno == EMSGSIZE) n = (ssize_t)cap; // a truncated seed still withholds the log
            if (n > 0) return (int32_t)n + 4096;
            if (n < 0 && (errno == EINTR || errno == EAGAIN)) continue;
            seed = -1;
            continue;
        }
        ssize_t n = read(STDIN_FILENO, dst, cap);
        if (n < 0 && errno == EINTR) continue;
        return (int32_t)n;
    }
}

// A connected, nonblocking self-pipe through our own owner-only listener.
// No runtime locks, allocation or framework calls in the signal handler.
static volatile sig_atomic_t self_fd = -1;
static void terminate(int sig) {
    (void)sig;
    int saved = errno;
    static const char msg[] = "{\"jsonrpc\":\"2.0\",\"method\":\"shutdown\"}\n";
    if (self_fd >= 0) (void)write(self_fd, msg, sizeof msg - 1);
    errno = saved;
}

extern void iso_app_checkin(void);

bool iso_signals(const char *path, size_t len) {
    struct sockaddr_un addr = {.sun_family = AF_UNIX, .sun_len = sizeof addr};
    if (len >= sizeof addr.sun_path || memchr(path, 0, len)) return false;
    memcpy(addr.sun_path, path, len);
    int fd = socket(AF_UNIX, SOCK_STREAM, 0);
    if (fd < 0) return false;
    if (connect(fd, (struct sockaddr *)&addr, sizeof addr) || fcntl(fd, F_SETFL, O_NONBLOCK)) {
        close(fd);
        return false;
    }
    self_fd = fd;
    signal(SIGPIPE, SIG_IGN);
    signal(SIGINT, terminate);
    signal(SIGTERM, terminate);
    iso_app_checkin();
    return true;
}


// Per-worker histogram with exact maxima, 1 us buckets up to 256 us and
// 128 buckets per octave above that. No allocator or sorting on the pacer.
#include <mach/mach_time.h>
#include <mach/mach.h>
#include <pthread.h>

enum { stages = 13, bins = 4096 };
typedef struct { uint32_t n, counts[bins]; uint64_t max, at; } Histogram;
static _Thread_local struct {
    Histogram h[stages];
    uint64_t slot;
    mach_timebase_info_data_t tb;
} timings;

void iso_begin_times(void) {
    memset(&timings, 0, sizeof timings);
    mach_timebase_info(&timings.tb);
}

static void observe(unsigned stage, uint64_t us) {
    if (stage >= stages) return;
    Histogram *h = &timings.h[stage];
    if (us > h->max) { h->max = us; h->at = timings.slot; }
    unsigned shift = us < 256 ? 0 : 56 - __builtin_clzll(us);
    unsigned index = (unsigned)(us >> shift) + 128 * shift;
    ++h->counts[index < bins ? index : bins - 1];
    ++h->n;
}

uint64_t iso_mark(void) { return mach_absolute_time(); }
void iso_span(uint32_t stage, uint64_t start) {
    uint64_t ns = (mach_absolute_time()-start)*timings.tb.numer/timings.tb.denom;
    observe(stage, (ns+500)/1000);
}
bool iso_policy_default(void) {
    thread_time_constraint_policy_data_t p = {0};
    mach_msg_type_number_t n = THREAD_TIME_CONSTRAINT_POLICY_COUNT;
    boolean_t def = FALSE;
    return !thread_policy_get(pthread_mach_thread_np(pthread_self()), THREAD_TIME_CONSTRAINT_POLICY,
            (thread_policy_t)&p, &n, &def) && def;
}
void iso_wake(uint64_t slot, uint64_t us, bool slept, uint64_t wait_us, uint64_t media_us) {
    timings.slot = slot;
    observe(0, us);
    if (slept) { observe(1, us); observe(2, wait_us); }
    observe(9, media_us);
}
void iso_gpu(uint64_t ns) { observe(8, (ns+500)/1000); }
uint64_t iso_quantile(uint32_t stage, uint32_t pct) {
    if (stage >= stages) return 0;
    const Histogram *h = &timings.h[stage];
    if (pct == 102) return h->n;
    if (!h->n || pct == 100) return h->max;
    if (pct == 101) return h->at;
    uint64_t target = (uint64_t)h->n * pct / 100;
    for (unsigned i = 0; i < bins; ++i) {
        if (target < h->counts[i]) {
            unsigned shift = i < 256 ? 0 : i/128 - 1;
            return ((uint64_t)i - 128*shift) << shift;
        }
        target -= h->counts[i];
    }
    return h->max;
}

#include <sys/event.h>

// NOTE_MACHTIME uses mach_absolute_time, the epoch of the 141120000 Hz
// media clock. An explicit leeway would reintroduce timer coalescing.
int32_t iso_timer(void) {
    int fd = kqueue();
    if (fd >= 0) fcntl(fd, F_SETFD, FD_CLOEXEC);
    return fd;
}
void iso_timer_close(int32_t fd) { if (fd >= 0) close(fd); }
bool iso_wait(int32_t fd, uint64_t tick) {
    if (fd < 0) return false;
    uint64_t div = (uint64_t)timings.tb.numer*141120000;
    __uint128_t units = ((__uint128_t)tick*timings.tb.denom*1000000000 + div-1)/div;
    if (units >= INT64_MAX-4) return false;
    struct kevent64_s add = {
        .ident = 1, .filter = EVFILT_TIMER, .flags = EV_ADD | EV_ONESHOT,
        .fflags = NOTE_ABSOLUTE | NOTE_MACHTIME | NOTE_CRITICAL, .data = (int64_t)units,
    };
    for (int retry = 0; retry < 4; ++retry, ++add.data) {
        struct kevent64_s ev;
        int n;
        do { n = kevent64(fd, &add, 1, &ev, 1, 0, NULL); } while (n < 0 && errno == EINTR);
        if (n != 1 || (ev.flags & EV_ERROR)) return false;
        if (mach_absolute_time() >= units) return true;
    }
    return false;
}

#include "../../isocastd-core/native/relay_spawn.h"
