// Thin Linux OS runtime for VST3/VST2 helper processes, bounded audio worker
// rings and async control-channel draining. Discovery, caching, control RPC
// validation and policy live in Blood.
#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <limits.h>
#include <math.h>
#include <poll.h>
#include <pthread.h>
#include <sched.h>
#include <signal.h>
#include <stdatomic.h>
#include <stdbool.h>
#include <stddef.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <strings.h>
#include <sys/random.h>
#include <sys/socket.h>
#include <sys/stat.h>
#include <sys/syscall.h>
#include <sys/un.h>
#include <sys/wait.h>
#include <time.h>
#include <unistd.h>

extern char **environ;

enum {
    VST_MAX_FRAME = 4 * 1024 * 1024,
    VST_MAX_CHUNK = 1024 * 1024,
    VST_MAX_B64 = 1398104,
    VST_MAX_ENV = 65536,
    VST3_MAX_HOSTS = 16,
    VST3_BUSES = 6,
    VST3_FRAMES = 480,
    VST3_SAMPLES = 960,
    VST3_DELAY = 4,
    VST3_DEPTH = 16,
    VST3_MAX_LATENCY = 48000,
    VST3_AUDIO_IO_MS = 200,
    VST3_MAX_SLOW = 25,
    VST2_FRAMES = 480,
    VST2_SAMPLES = 960,
    VST2_PACKET = 3848,
    VST2_MAX_SLOTS = 16,
    VST2_WORKERS = 4,
    VST2_QUEUE = 3,
    VST2_GREET_MS = 2000,
    VST2_IO_MS = 100,
    VST2_MAX_SLOW = 10,
    VST2_IDLE_SEC = 2,
};

static const uint64_t SLOW_BLOCK_NS = UINT64_C(10000000);
static const uint64_t WAIT_ONE_NS = UINT64_C(2000000);
static const uint64_t WAIT_BURST_NS = UINT64_C(8000000);
static const uint64_t WAIT_MAX_DEBT_NS = UINT64_C(20000000);
static const uint64_t VST_CAP_GRACE_NS = UINT64_C(300000000);
// Backoffs total 4.2 s so a remapped replacement keeps retrying past a
// predecessor's worst-case 2 s launch deadline plus teardown grace (120 ms).
static const uint64_t VST_RETRY_WINDOW_NS = UINT64_C(4000000000);
static const uint32_t VST_START_BACKOFF_MS[6] = { 50, 150, 400, 800, 1200, 1600 };
static const float VST3_MAX_SAMPLE = 63.095734f;

enum {
    VST_SILENT_NONE = 0,
    VST_SILENT_SOFT = 1,
    VST_SILENT_HARD = 2,
    VST_SOFT_MAX_BYPASS = 8,
};
static uint8_t vst_max_mode(uint8_t a, uint8_t b) { return a > b ? a : b; }
static void vst2_clear_pending_silent(uint32_t id);
static void vst3_clear_pending_silent_bus0(uint32_t id);
static const float VST2_MAX_SAMPLE = 16.0f;

static uint64_t mono_ns(void) {
    struct timespec ts;
    if (clock_gettime(CLOCK_MONOTONIC, &ts) != 0) return 0;
    return (uint64_t)ts.tv_sec * UINT64_C(1000000000) + (uint64_t)ts.tv_nsec;
}

static void mono_deadline_ts_ns(struct timespec *out, uint64_t add_ns) {
    clock_gettime(CLOCK_MONOTONIC, out);
    uint64_t ns = (uint64_t)out->tv_nsec + (add_ns % UINT64_C(1000000000));
    out->tv_sec += (time_t)(add_ns / UINT64_C(1000000000) + ns / UINT64_C(1000000000));
    out->tv_nsec = (long)(ns % UINT64_C(1000000000));
}

static void mono_deadline_ts(struct timespec *out, uint64_t add_ms) {
    mono_deadline_ts_ns(out, add_ms * UINT64_C(1000000));
}

static void init_mono_cond(pthread_cond_t *cond) {
    pthread_condattr_t attr;
    pthread_condattr_init(&attr);
    pthread_condattr_setclock(&attr, CLOCK_MONOTONIC);
    pthread_cond_init(cond, &attr);
    pthread_condattr_destroy(&attr);
}

static void reset_normal_sched(void) {
    struct sched_param sp = { .sched_priority = 0 };
    (void)sched_setscheduler(0, SCHED_OTHER, &sp);
}

static int spawn_normal_thread(pthread_t *t, void *(*fn)(void *), void *arg) {
    pthread_attr_t attr;
    if (pthread_attr_init(&attr) != 0) return -1;
    struct sched_param sp = { .sched_priority = 0 };
    int rc = pthread_attr_setinheritsched(&attr, PTHREAD_EXPLICIT_SCHED);
    if (rc == 0) rc = pthread_attr_setschedpolicy(&attr, SCHED_OTHER);
    if (rc == 0) rc = pthread_attr_setschedparam(&attr, &sp);
    if (rc == 0) rc = pthread_create(t, &attr, fn, arg);
    if (rc != 0) rc = pthread_create(t, NULL, fn, arg);
    pthread_attr_destroy(&attr);
    return rc;
}

static bool copy_cstr(char *out, size_t cap, const uint8_t *src, size_t len) {
    if (!len || len >= cap || memchr(src, 0, len)) return false;
    memcpy(out, src, len);
    out[len] = 0;
    return true;
}

static float safe_pcm(float x) {
    return !isfinite(x) ? 0.0f : fmaxf(-VST3_MAX_SAMPLE, fminf(VST3_MAX_SAMPLE, x));
}

static void close_from(unsigned first) {
#ifdef SYS_close_range
    if (syscall(SYS_close_range, first, ~0u, 0u) == 0) return;
#endif
    long limit = sysconf(_SC_OPEN_MAX);
    if (limit <= 0 || limit > 65536) limit = 4096;
    for (int fd = (int)first; fd < (int)limit; ++fd) close(fd);
}

// Shared per-media-thread wait budget: refills at 20% of real time up to an
// 8 ms burst across frame boundaries, capped at 2 ms per single wait.
static _Thread_local uint64_t wait_refill_ns;
static _Thread_local uint64_t wait_credit_ns;

static uint64_t media_wait_budget_ns(uint64_t now) {
    if (!wait_refill_ns) {
        wait_credit_ns = WAIT_BURST_NS;
        wait_refill_ns = now;
    } else if (now > wait_refill_ns) {
        uint64_t gained = (now - wait_refill_ns) / 5;
        if (gained > WAIT_BURST_NS - wait_credit_ns) wait_credit_ns = WAIT_BURST_NS;
        else wait_credit_ns += gained;
        wait_refill_ns = now;
    }
    return wait_credit_ns < WAIT_ONE_NS ? wait_credit_ns : WAIT_ONE_NS;
}

static void media_wait_spent(uint64_t end_ns, uint64_t spent_ns) {
    if (spent_ns <= wait_credit_ns) {
        wait_credit_ns -= spent_ns;
        wait_refill_ns = end_ns;
    } else {
        uint64_t over = spent_ns - wait_credit_ns;
        if (over > WAIT_MAX_DEBT_NS) over = WAIT_MAX_DEBT_NS;
        wait_credit_ns = 0;
        wait_refill_ns = end_ns + over * 5;
    }
}

// ---------------------------------------------------------------------------
// Startup env snapshot + probe cache blob (so Blood Live layer stays stateless)
// ---------------------------------------------------------------------------

static pthread_once_t env_once = PTHREAD_ONCE_INIT;
static char *env_vals[5];
static size_t env_lens[5];
static bool env_set[5];
static bool env_too_long[5];

static void capture_env_slot(unsigned idx, const char *name) {
    const char *v = getenv(name);
    if (!v) return;
    env_set[idx] = true;
    size_t n = strlen(v);
    if (n > VST_MAX_ENV) {
        env_too_long[idx] = true;
        return;
    }
    char *copy = malloc(n + 1);
    if (!copy) {
        env_too_long[idx] = true;
        return;
    }
    memcpy(copy, v, n + 1);
    env_vals[idx] = copy;
    env_lens[idx] = n;
}

static void capture_env_once(void) {
    char exe[PATH_MAX];
    ssize_t n = readlink("/proc/self/exe", exe, sizeof exe - 1);
    if (n > 0 && (size_t)n < sizeof exe) {
        char *copy = malloc((size_t)n + 1);
        if (copy) {
            memcpy(copy, exe, (size_t)n);
            copy[n] = 0;
            env_vals[0] = copy;
            env_lens[0] = (size_t)n;
            env_set[0] = true;
        }
    }
    capture_env_slot(1, "ISOCAST_VST3_BIN");
    capture_env_slot(2, "ISOCAST_VST3_PATH");
    capture_env_slot(3, "ISOCAST_VST2_SHA256");
    capture_env_slot(4, "HOME");
}

void iso_vst_init(void) {
    pthread_once(&env_once, capture_env_once);
}

// Returns >= 0 byte length, -1 if unset, -2 if set but exceeds VST_MAX_ENV (fail closed).
int64_t iso_vst_env(uint32_t which, uint8_t *out, size_t cap) {
    pthread_once(&env_once, capture_env_once);
    if (which >= 5 || !env_set[which]) return -1;
    if (env_too_long[which] || env_lens[which] > cap) return -2;
    if (env_lens[which]) memcpy(out, env_vals[which], env_lens[which]);
    return (int64_t)env_lens[which];
}

static pthread_mutex_t cache_mu = PTHREAD_MUTEX_INITIALIZER;
static uint8_t *cache_blob;
static size_t cache_len;

uint64_t iso_vst_cache_get(uint8_t *out, size_t cap) {
    pthread_mutex_lock(&cache_mu);
    uint64_t n = (cache_blob && cache_len <= cap) ? (uint64_t)cache_len : 0;
    if (n) memcpy(out, cache_blob, (size_t)n);
    pthread_mutex_unlock(&cache_mu);
    return n;
}

bool iso_vst_cache_set(const uint8_t *data, size_t len) {
    if (len > VST_MAX_FRAME) return false;
    uint8_t *copy = NULL;
    if (len) {
        copy = malloc(len);
        if (!copy) return false;
        memcpy(copy, data, len);
    }
    pthread_mutex_lock(&cache_mu);
    free(cache_blob);
    cache_blob = copy;
    cache_len = len;
    pthread_mutex_unlock(&cache_mu);
    return true;
}

static _Atomic bool vst_scan_cancel = false;

void iso_vst_scan_cancel(bool cancel) {
    atomic_store_explicit(&vst_scan_cancel, cancel, memory_order_release);
}

bool iso_vst_scan_cancelled(void) {
    return atomic_load_explicit(&vst_scan_cancel, memory_order_acquire);
}

// ---------------------------------------------------------------------------
// Low-level POSIX socket, process and I/O helpers
// ---------------------------------------------------------------------------

bool iso_vst_exe_trusted(const uint8_t *path, size_t len, bool allow_root) {
    char exe[PATH_MAX];
    if (!copy_cstr(exe, sizeof exe, path, len) || exe[0] != '/') return false;
    struct stat own, info;
    if (stat("/proc/self/exe", &own) != 0 || lstat(exe, &info) != 0) return false;
    if (!S_ISREG(info.st_mode)) return false;
    if (info.st_uid != own.st_uid && (!allow_root || info.st_uid != 0)) return false;
    if ((info.st_mode & 06022) != 0) return false;
    return access(exe, X_OK) == 0;
}

static bool make_tmpdir_cstr(char *out, size_t cap) {
    char tmpl[PATH_MAX];
    const char *base = getenv("TMPDIR");
    if (!base || base[0] != '/' || strlen(base) > 76) base = "/tmp";
    size_t blen = strlen(base);
    while (blen > 1 && base[blen - 1] == '/') --blen;
    int n = snprintf(tmpl, sizeof tmpl, "%.*s/iv3-XXXXXX", (int)blen, base);
    if (n <= 0 || (size_t)n >= sizeof tmpl || (size_t)n + 1 > cap) return false;
    if (!mkdtemp(tmpl)) return false;
    size_t len = strlen(tmpl);
    if (len + 1 > cap) {
        (void)rmdir(tmpl);
        return false;
    }
    memcpy(out, tmpl, len + 1);
    return true;
}

uint64_t iso_vst_mkdtemp(uint8_t *out, size_t cap) {
    char dir[PATH_MAX];
    if (!make_tmpdir_cstr(dir, sizeof dir)) return 0;
    size_t len = strlen(dir);
    if (len > cap) {
        (void)rmdir(dir);
        return 0;
    }
    memcpy(out, dir, len);
    return (uint64_t)len;
}

void iso_vst_rmdir(const uint8_t *path, size_t len) {
    char dir[PATH_MAX];
    if (copy_cstr(dir, sizeof dir, path, len)) (void)rmdir(dir);
}

static int sock_listen_cstr(const char *path) {
    struct sockaddr_un addr;
    memset(&addr, 0, sizeof addr);
    addr.sun_family = AF_UNIX;
    size_t len = strlen(path);
    if (!len || len >= sizeof addr.sun_path) return -1;
    memcpy(addr.sun_path, path, len + 1);
    int fd = socket(AF_UNIX, SOCK_STREAM | SOCK_CLOEXEC | SOCK_NONBLOCK, 0);
    if (fd < 0) return -1;
    if (bind(fd, (struct sockaddr *)&addr, sizeof addr) != 0 || listen(fd, 1) != 0) {
        close(fd);
        return -1;
    }
    return fd;
}

// Transfer exact `len` bytes before `*deadline_ns` (when `*deadline_ns != 0`).
// When `*deadline_ns == 0`, wait indefinitely for the first byte, then arm
// `*deadline_ns = mono_ns() + 10 s` so header + body share one 10 s budget.
static int32_t vst_io_deadline(int fd, uint8_t *buf, size_t len, bool writing, uint64_t *deadline_ns) {
    if (len == 0) return 1;
    if (fd < 0) return -1;
    size_t done = 0;
    while (done < len) {
        int wait_ms = -1;
        if (*deadline_ns != 0) {
            uint64_t now = mono_ns();
            if (now >= *deadline_ns) return 0;
            uint64_t left = (*deadline_ns - now + 999999) / 1000000;
            wait_ms = left > (uint64_t)INT_MAX ? INT_MAX : (int)left;
        }
        struct pollfd p = { .fd = fd, .events = writing ? POLLOUT : POLLIN };
        int rc = poll(&p, 1, wait_ms);
        if (rc < 0 && errno == EINTR) continue;
        if (rc == 0) return 0;
        if (rc < 0) return -1;
        ssize_t n = writing
            ? send(fd, buf + done, len - done, MSG_NOSIGNAL | MSG_DONTWAIT)
            : recv(fd, buf + done, len - done, MSG_DONTWAIT);
        if (n < 0 && (errno == EINTR || errno == EAGAIN || errno == EWOULDBLOCK)) continue;
        if (n <= 0) return -1;
        done += (size_t)n;
        if (*deadline_ns == 0) {
            *deadline_ns = mono_ns() + UINT64_C(10000) * UINT64_C(1000000);
        }
    }
    return 1;
}

static int32_t vst_io(int fd, uint8_t *buf, size_t len, bool writing, int64_t timeout_ms) {
    uint64_t dl = timeout_ms >= 0 ? mono_ns() + (uint64_t)timeout_ms * UINT64_C(1000000) : 0;
    return vst_io_deadline(fd, buf, len, writing, &dl);
}

int32_t iso_vst_read(int32_t fd, uint8_t *buf, size_t len, int64_t timeout_ms) {
    return vst_io(fd, buf, len, false, timeout_ms);
}

int32_t iso_vst_write(int32_t fd, const uint8_t *buf, size_t len, int64_t timeout_ms) {
    return vst_io(fd, (uint8_t *)buf, len, true, timeout_ms);
}

static bool ct_eq_32(const uint8_t *a, const uint8_t *b) {
    uint8_t diff = 0;
    for (size_t i = 0; i < 32; ++i) diff |= (uint8_t)(a[i] ^ b[i]);
    return diff == 0;
}

static bool random_hex_token(char out[33]) {
    uint8_t rnd[16];
    size_t got = 0;
    while (got < sizeof rnd) {
        ssize_t n = getrandom(rnd + got, sizeof rnd - got, 0);
        if (n < 0 && errno == EINTR) continue;
        if (n <= 0) return false;
        got += (size_t)n;
    }
    static const char hex[] = "0123456789abcdef";
    for (size_t i = 0; i < 16; ++i) {
        out[i * 2] = hex[rnd[i] >> 4];
        out[i * 2 + 1] = hex[rnd[i] & 0x0f];
    }
    out[32] = 0;
    return true;
}

static void reap_pid(pid_t pid, uint32_t grace_ms) {
    if (pid <= 1) return;
    uint64_t until = mono_ns() + (uint64_t)grace_ms * UINT64_C(1000000);
    while (grace_ms > 0) {
        pid_t rc = waitpid(pid, NULL, WNOHANG);
        if (rc == pid || (rc < 0 && errno == ECHILD)) return;
        if (mono_ns() >= until) break;
        (void)poll(NULL, 0, 2);
    }
    (void)kill(-pid, SIGKILL);
    (void)kill(pid, SIGKILL);
    while (waitpid(pid, NULL, 0) < 0 && errno == EINTR) {}
}

static const char *const VST3_SAFE_ENV[] = {
    "HOME=", "USER=", "LOGNAME=", "TMPDIR=", "PATH=", "LANG=", "LC_ALL=",
    "LC_CTYPE=", "TZ=", "TERM=", "DISPLAY=", "XAUTHORITY=", "XMODIFIERS=",
    "WAYLAND_DISPLAY=", "XDG_RUNTIME_DIR=", "XDG_CONFIG_HOME=",
    "XDG_DATA_HOME=", "XDG_CACHE_HOME=", "XDG_STATE_HOME=",
    "XDG_SESSION_TYPE=", "XDG_CURRENT_DESKTOP=", "DBUS_SESSION_BUS_ADDRESS=",
    "FONTCONFIG_FILE=", "FONTCONFIG_PATH=", "GTK_THEME=", "QT_QPA_PLATFORM=",
};

static pid_t spawn_vst3(const char *prog, int *stdin_fd) {
    const char *work = getenv("TMPDIR");
    if (!work || work[0] != '/') work = "/tmp";
    char *envp[32];
    size_t env_n = 0;
    if (environ) {
        for (char **e = environ; *e && env_n + 1 < sizeof envp / sizeof envp[0]; ++e) {
            for (size_t k = 0; k < sizeof VST3_SAFE_ENV / sizeof VST3_SAFE_ENV[0]; ++k) {
                size_t plen = strlen(VST3_SAFE_ENV[k]);
                if (!strncmp(*e, VST3_SAFE_ENV[k], plen)) {
                    envp[env_n++] = *e;
                    break;
                }
            }
        }
    }
    envp[env_n] = NULL;
    char *argv[] = { (char *)prog, NULL };

    int pair[2];
    if (socketpair(AF_UNIX, SOCK_STREAM | SOCK_CLOEXEC, 0, pair) != 0) return -1;
    pid_t pid = fork();
    if (pid < 0) {
        close(pair[0]);
        close(pair[1]);
        return -1;
    }
    if (pid == 0) {
        reset_normal_sched();
        (void)setpgid(0, 0);
        (void)chdir(work);
        int in_fd = fcntl(pair[1], F_DUPFD_CLOEXEC, 3);
        if (in_fd < 0 || dup2(in_fd, STDIN_FILENO) < 0) _exit(127);
        int devnull = open("/dev/null", O_RDWR | O_CLOEXEC);
        if (devnull < 0 || dup2(devnull, STDOUT_FILENO) < 0 || dup2(devnull, STDERR_FILENO) < 0) _exit(127);
        close_from(3);
        execve(prog, argv, envp);
        _exit(127);
    }
    close(pair[1]);
    *stdin_fd = pair[0];
    return pid;
}

static int accept_vst3_peer(int server_fd, pid_t expected_pid, uint8_t role, const uint8_t *token, uint64_t deadline) {
    for (;;) {
        uint64_t now = mono_ns();
        if (now >= deadline) return -1;
        uint64_t left_ms = (deadline - now + 999999) / 1000000;
        int wait_ms = left_ms > 50 ? 50 : (int)left_ms;
        struct pollfd p = { .fd = server_fd, .events = POLLIN };
        int rc = poll(&p, 1, wait_ms);
        if (rc < 0 && errno == EINTR) continue;
        if (rc < 0) return -1;
        if (rc == 0) {
            siginfo_t info;
            memset(&info, 0, sizeof info);
            if (waitid(P_PID, (id_t)expected_pid, &info, WEXITED | WNOHANG | WNOWAIT) == 0 && info.si_pid) return -1;
            continue;
        }
        int fd = accept4(server_fd, NULL, NULL, SOCK_CLOEXEC);
        if (fd < 0) {
            if (errno == EINTR || errno == EAGAIN || errno == EWOULDBLOCK) continue;
            return -1;
        }
        struct ucred cred;
        socklen_t sz = sizeof cred;
        uint8_t hello[41];
        uint64_t dl = deadline;
        if (getsockopt(fd, SOL_SOCKET, SO_PEERCRED, &cred, &sz) == 0 && sz == sizeof cred &&
            cred.pid == expected_pid && cred.uid == geteuid() && cred.gid == getegid() &&
            vst_io_deadline(fd, hello, sizeof hello, false, &dl) == 1 &&
            memcmp(hello, "IV3H\x01\x00\x00\x00", 8) == 0 && hello[8] == role && ct_eq_32(hello + 9, token)) {
            return fd;
        }
        close(fd);
        return -1;
    }
}

static bool write_frame_deadline(int fd, const uint8_t *data, size_t len, uint64_t deadline) {
    if (!len || len > VST_MAX_FRAME) return false;
    uint8_t head[4];
    uint32_t n = (uint32_t)len;
    head[0] = (uint8_t)(n & 0xffu);
    head[1] = (uint8_t)((n >> 8) & 0xffu);
    head[2] = (uint8_t)((n >> 16) & 0xffu);
    head[3] = (uint8_t)((n >> 24) & 0xffu);
    uint64_t dl = deadline;
    return vst_io_deadline(fd, head, 4, true, &dl) == 1 &&
           vst_io_deadline(fd, (uint8_t *)data, len, true, &dl) == 1;
}

static uint8_t *read_frame_alloc(int fd, int64_t timeout_ms, size_t *out_len) {
    uint64_t dl = timeout_ms >= 0 ? mono_ns() + (uint64_t)timeout_ms * UINT64_C(1000000) : 0;
    uint8_t head[4];
    if (vst_io_deadline(fd, head, 4, false, &dl) != 1) return NULL;
    uint32_t len = (uint32_t)head[0] | ((uint32_t)head[1] << 8) |
                   ((uint32_t)head[2] << 16) | ((uint32_t)head[3] << 24);
    if (!len || len > VST_MAX_FRAME) return NULL;
    uint8_t *buf = malloc(len);
    if (!buf) return NULL;
    if (vst_io_deadline(fd, buf, len, false, &dl) != 1) {
        free(buf);
        return NULL;
    }
    *out_len = len;
    return buf;
}

// ---------------------------------------------------------------------------
// Minimal RFC 8259 top-level key inspector + strict RFC 4648 base64 validator
// used by the async control reader and the audio worker's cold-open path.
// ---------------------------------------------------------------------------

static bool skip_ws(const uint8_t *s, size_t n, size_t *p) {
    while (*p < n && (s[*p] == ' ' || s[*p] == '\t' || s[*p] == '\r' || s[*p] == '\n')) ++(*p);
    return *p < n;
}

static bool skip_json_str(const uint8_t *s, size_t n, size_t *p) {
    if (*p >= n || s[*p] != '"') return false;
    ++(*p);
    while (*p < n) {
        uint8_t c = s[(*p)++];
        if (c == '"') return true;
        if (c == '\\') {
            if (*p >= n) return false;
            ++(*p);
        } else if (c < 0x20) {
            return false;
        }
    }
    return false;
}

static bool skip_json_val(const uint8_t *s, size_t n, size_t *p, int depth) {
    if (depth > 64 || !skip_ws(s, n, p)) return false;
    uint8_t c = s[*p];
    if (c == '"') return skip_json_str(s, n, p);
    if (c == '{' || c == '[') {
        uint8_t close_ch = (c == '{') ? '}' : ']';
        ++(*p);
        if (!skip_ws(s, n, p)) return false;
        if (s[*p] == close_ch) { ++(*p); return true; }
        for (;;) {
            if (c == '{') {
                if (!skip_json_str(s, n, p) || !skip_ws(s, n, p) || s[*p] != ':') return false;
                ++(*p);
            }
            if (!skip_json_val(s, n, p, depth + 1) || !skip_ws(s, n, p)) return false;
            if (s[*p] == close_ch) { ++(*p); return true; }
            if (s[*p] != ',') return false;
            ++(*p);
            if (!skip_ws(s, n, p)) return false;
        }
    }
    while (*p < n && s[*p] != ',' && s[*p] != '}' && s[*p] != ']' &&
           s[*p] != ' ' && s[*p] != '\t' && s[*p] != '\r' && s[*p] != '\n') ++(*p);
    return true;
}

static bool json_obj_find(const uint8_t *s, size_t n, const char *key, size_t *vstart, size_t *vend) {
    size_t p = 0, klen = strlen(key);
    if (!skip_ws(s, n, &p) || s[p] != '{') return false;
    ++p;
    if (!skip_ws(s, n, &p)) return false;
    if (s[p] == '}') return false;
    for (;;) {
        size_t ks = p;
        if (!skip_json_str(s, n, &p)) return false;
        size_t ke = p;
        if (!skip_ws(s, n, &p) || s[p] != ':') return false;
        ++p;
        if (!skip_ws(s, n, &p)) return false;
        size_t vs = p;
        if (!skip_json_val(s, n, &p, 1)) return false;
        size_t ve = p;
        if (ke - ks == klen + 2 && memcmp(s + ks + 1, key, klen) == 0) {
            *vstart = vs;
            *vend = ve;
            return true;
        }
        if (!skip_ws(s, n, &p)) return false;
        if (s[p] == '}') return false;
        if (s[p] != ',') return false;
        ++p;
        if (!skip_ws(s, n, &p)) return false;
    }
}

static bool json_is_str_lit(const uint8_t *s, size_t vs, size_t ve, const char *lit) {
    size_t l = strlen(lit);
    return ve - vs == l + 2 && s[vs] == '"' && s[ve - 1] == '"' && memcmp(s + vs + 1, lit, l) == 0;
}

static bool json_parse_exact_u64(const uint8_t *s, size_t vs, size_t ve, uint64_t *out) {
    if (vs >= ve) return false;
    uint64_t acc = 0;
    for (size_t i = vs; i < ve; ++i) {
        if (s[i] < '0' || s[i] > '9') return false;
        uint64_t d = (uint64_t)(s[i] - '0');
        if (acc > (UINT64_MAX - d) / 10u) return false;
        acc = acc * 10u + d;
    }
    *out = acc;
    return true;
}

static int hex_nibble(uint8_t c) {
    if (c >= '0' && c <= '9') return c - '0';
    if (c >= 'a' && c <= 'f') return c - 'a' + 10;
    if (c >= 'A' && c <= 'F') return c - 'A' + 10;
    return -1;
}

static bool json_unescape_str(const uint8_t *s, size_t vs, size_t ve, char *out, size_t cap) {
    if (ve - vs < 2 || s[vs] != '"' || s[ve - 1] != '"') return false;
    size_t w = 0;
    for (size_t i = vs + 1; i + 1 < ve; ++i) {
        uint8_t c = s[i];
        if (c == '\\') {
            if (i + 2 >= ve) return false;
            uint8_t e = s[++i];
            if (e == '"' || e == '\\' || e == '/') c = e;
            else if (e == 'b') c = '\b';
            else if (e == 'f') c = '\f';
            else if (e == 'n') c = '\n';
            else if (e == 'r') c = '\r';
            else if (e == 't') c = '\t';
            else if (e == 'u' && i + 4 < ve - 1) {
                int h0 = hex_nibble(s[i + 1]), h1 = hex_nibble(s[i + 2]),
                    h2 = hex_nibble(s[i + 3]), h3 = hex_nibble(s[i + 4]);
                if (h0 < 0 || h1 < 0 || h2 < 0 || h3 < 0) return false;
                uint32_t cp = ((uint32_t)h0 << 12) | ((uint32_t)h1 << 8) | ((uint32_t)h2 << 4) | (uint32_t)h3;
                i += 4;
                if (cp == 0 || (cp >= 0xd800 && cp <= 0xdfff)) return false;
                if (cp < 0x80) {
                    if (w + 1 >= cap) return false;
                    out[w++] = (char)cp;
                } else if (cp < 0x800) {
                    if (w + 2 >= cap) return false;
                    out[w++] = (char)(0xc0 | (cp >> 6));
                    out[w++] = (char)(0x80 | (cp & 0x3f));
                } else {
                    if (w + 3 >= cap) return false;
                    out[w++] = (char)(0xe0 | (cp >> 12));
                    out[w++] = (char)(0x80 | ((cp >> 6) & 0x3f));
                    out[w++] = (char)(0x80 | (cp & 0x3f));
                }
                continue;
            } else {
                return false;
            }
        } else if (c == 0 || c < 0x20) {
            return false;
        }
        if (w + 1 >= cap) return false;
        out[w++] = (char)c;
    }
    out[w] = 0;
    return true;
}

static int b64_val(uint8_t c) {
    if (c >= 'A' && c <= 'Z') return c - 'A';
    if (c >= 'a' && c <= 'z') return c - 'a' + 26;
    if (c >= '0' && c <= '9') return c - '0' + 52;
    if (c == '+') return 62;
    if (c == '/') return 63;
    return -1;
}

static bool valid_b64_field(const uint8_t *s, size_t n, const char *key, size_t *out_vs, size_t *out_ve) {
    size_t vs = 0, ve = 0;
    if (out_vs) *out_vs = 0;
    if (out_ve) *out_ve = 0;
    if (!json_obj_find(s, n, key, &vs, &ve)) return true;
    if (ve - vs == 4 && memcmp(s + vs, "null", 4) == 0) return true;
    if (ve - vs < 2 || s[vs] != '"' || s[ve - 1] != '"') return false;
    const uint8_t *p = s + vs + 1;
    size_t len = (ve - vs) - 2;
    if (len == 0) return true;
    if (len > VST_MAX_B64 || (len % 4) != 0) return false;
    size_t pad = 0;
    if (p[len - 1] == '=') ++pad;
    if (p[len - 2] == '=') ++pad;
    for (size_t i = 0; i < len - pad; ++i) {
        if (b64_val(p[i]) < 0) return false;
    }
    if (pad == 1 && (b64_val(p[len - 2]) & 0x03) != 0) return false;
    if (pad == 2 && (b64_val(p[len - 3]) & 0x0f) != 0) return false;
    size_t decoded = (len / 4) * 3 - pad;
    if (decoded > VST_MAX_CHUNK) return false;
    if (out_vs) *out_vs = vs;
    if (out_ve) *out_ve = ve;
    return true;
}

static bool ends_with_vst3(const char *path) {
    size_t n = strlen(path);
    return n >= 5 && strcasecmp(path + n - 5, ".vst3") == 0;
}

static bool allowed_bundle_in_roots(const char *raw, const uint8_t *roots, size_t roots_len, char out[PATH_MAX]) {
    if (!raw || raw[0] != '/' || !ends_with_vst3(raw)) return false;
    if (!realpath(raw, out) || !ends_with_vst3(out)) return false;
    struct stat st;
    if (stat(out, &st) != 0 || !(S_ISDIR(st.st_mode) || S_ISREG(st.st_mode))) return false;
    size_t olen = strlen(out);
    size_t p = 0;
    while (p < roots_len) {
        const char *r = (const char *)(roots + p);
        size_t rlen = strnlen(r, roots_len - p);
        p += rlen + 1;
        if (rlen == 0) continue;
        if (rlen == 1 && r[0] == '/') {
            if (olen > 1 && out[0] == '/') return true;
        } else if (olen > rlen + 1 && memcmp(out, r, rlen) == 0 && out[rlen] == '/') {
            return true;
        }
    }
    return false;
}

typedef struct {
    uint8_t *data;
    size_t len, cap;
} StrBuf;

static bool sb_push(StrBuf *sb, const void *src, size_t n) {
    if (sb->len + n > VST_MAX_FRAME) return false;
    if (sb->len + n > sb->cap) {
        size_t next = sb->cap ? sb->cap * 2 : 1024;
        while (next < sb->len + n) next *= 2;
        if (next > VST_MAX_FRAME) next = VST_MAX_FRAME;
        uint8_t *grown = realloc(sb->data, next);
        if (!grown) return false;
        sb->data = grown;
        sb->cap = next;
    }
    memcpy(sb->data + sb->len, src, n);
    sb->len += n;
    return true;
}

static bool sb_push_lit(StrBuf *sb, const char *s) {
    return sb_push(sb, s, strlen(s));
}

static bool sb_push_json_str(StrBuf *sb, const char *s) {
    if (!sb_push(sb, "\"", 1)) return false;
    for (const uint8_t *p = (const uint8_t *)s; *p; ++p) {
        if (*p == '"' || *p == '\\') {
            uint8_t esc[2] = { '\\', *p };
            if (!sb_push(sb, esc, 2)) return false;
        } else if (*p < 0x20) {
            return false;
        } else {
            if (!sb_push(sb, p, 1)) return false;
        }
    }
    return sb_push(sb, "\"", 1);
}

// ---------------------------------------------------------------------------
// VST3 host launch + async control reader + 16-slot control host registry
// ---------------------------------------------------------------------------

typedef struct {
    bool used;
    bool commands;
    pid_t pid;
    int stdin_fd;
    int ctrl_fd;
    int audio_fd;
    uint64_t sequence;
    char source[256];
    char filter[256];
    uint8_t *ready_json;
    size_t ready_len;
    uint8_t *config_json;
    size_t config_len;

    pthread_mutex_t mu;
    pthread_cond_t cv;
    bool reader_started;
    pthread_t reader;
    bool alive;
    bool has_expected;
    uint64_t expected_id;
    uint8_t *latest_event;
    size_t latest_event_len;
    bool reply_ready;
    uint8_t *reply_json;
    size_t reply_len;
    uint8_t *edits_at_reply;
    size_t edits_at_reply_len;
} Vst3Host;

static void vst3_host_init(Vst3Host *h) {
    memset(h, 0, sizeof *h);
    h->pid = -1;
    h->stdin_fd = h->ctrl_fd = h->audio_fd = -1;
}

static void *vst3_reader_main(void *arg) {
    reset_normal_sched();
    Vst3Host *h = (Vst3Host *)arg;
    for (;;) {
        size_t len = 0;
        uint8_t *frame = read_frame_alloc(h->ctrl_fd, -1, &len);
        if (!frame) break;
        size_t ks = 0, ke = 0;
        if (!json_obj_find(frame, len, "kind", &ks, &ke)) {
            free(frame);
            break;
        }
        if (json_is_str_lit(frame, ks, ke, "event")) {
            if (h->commands) {
                size_t es = 0, ee = 0;
                if (json_obj_find(frame, len, "event", &es, &ee) &&
                    json_is_str_lit(frame, es, ee, "state_changed")) {
                    if (!valid_b64_field(frame, len, "state", NULL, NULL) ||
                        !valid_b64_field(frame, len, "controller_state", NULL, NULL)) {
                        free(frame);
                        break;
                    }
                    pthread_mutex_lock(&h->mu);
                    free(h->latest_event);
                    h->latest_event = frame;
                    h->latest_event_len = len;
                    pthread_mutex_unlock(&h->mu);
                    continue;
                }
            }
            free(frame);
            continue;
        }
        if (!h->commands || !json_is_str_lit(frame, ks, ke, "reply")) {
            free(frame);
            break;
        }
        size_t is = 0, ie = 0, rs = 0, re = 0;
        uint64_t id = 0;
        if (!json_obj_find(frame, len, "id", &is, &ie) || !json_parse_exact_u64(frame, is, ie, &id) ||
            !json_obj_find(frame, len, "result", &rs, &re) || frame[rs] != '{') {
            free(frame);
            break;
        }
        size_t ss = 0, se = 0;
        bool is_err = json_obj_find(frame + rs, re - rs, "status", &ss, &se) &&
                      json_is_str_lit(frame + rs, ss, se, "err");
        pthread_mutex_lock(&h->mu);
        bool matched = h->has_expected && h->expected_id == id && !h->reply_ready;
        if (matched) {
            h->has_expected = false;
            free(h->reply_json);
            h->reply_json = frame;
            h->reply_len = len;
            free(h->edits_at_reply);
            if (is_err) {
                h->edits_at_reply = NULL;
                h->edits_at_reply_len = 0;
            } else {
                h->edits_at_reply = h->latest_event;
                h->edits_at_reply_len = h->latest_event_len;
                h->latest_event = NULL;
                h->latest_event_len = 0;
            }
            h->reply_ready = true;
            pthread_cond_signal(&h->cv);
        }
        pthread_mutex_unlock(&h->mu);
        if (!matched) {
            free(frame);
            break;
        }
    }
    pthread_mutex_lock(&h->mu);
    h->alive = false;
    h->has_expected = false;
    pthread_cond_broadcast(&h->cv);
    pthread_mutex_unlock(&h->mu);
    if (h->ctrl_fd >= 0) (void)shutdown(h->ctrl_fd, SHUT_RDWR);
    return NULL;
}

static bool vst3_host_launch(Vst3Host *h, const char *exe, const char *dir, const uint8_t *init_line,
                             size_t init_len, const uint8_t *token, bool hosting, uint64_t timeout_ms) {
    uint64_t deadline = mono_ns() + timeout_ms * UINT64_C(1000000);
    char cpath[PATH_MAX], apath[PATH_MAX];
    int cn = snprintf(cpath, sizeof cpath, "%s/c", dir);
    int an = snprintf(apath, sizeof apath, "%s/a", dir);
    if (cn <= 0 || (size_t)cn >= sizeof cpath || an <= 0 || (size_t)an >= sizeof apath) {
        (void)rmdir(dir);
        return false;
    }
    int c_lfd = sock_listen_cstr(cpath);
    int a_lfd = (hosting && c_lfd >= 0) ? sock_listen_cstr(apath) : -1;
    h->pid = -1;
    h->stdin_fd = h->ctrl_fd = h->audio_fd = -1;
    if (c_lfd >= 0 && (!hosting || a_lfd >= 0)) {
        h->pid = spawn_vst3(exe, &h->stdin_fd);
        if (h->pid > 0 && h->stdin_fd >= 0) {
            uint64_t dl = deadline;
            if (vst_io_deadline(h->stdin_fd, (uint8_t *)init_line, init_len, true, &dl) == 1) {
                h->ctrl_fd = accept_vst3_peer(c_lfd, h->pid, 1, token, deadline);
                if (h->ctrl_fd >= 0 && hosting) {
                    h->audio_fd = accept_vst3_peer(a_lfd, h->pid, 2, token, deadline);
                }
            }
        }
    }
    if (a_lfd >= 0) close(a_lfd);
    if (c_lfd >= 0) close(c_lfd);
    (void)unlink(cpath);
    (void)unlink(apath);
    (void)rmdir(dir);

    if (h->ctrl_fd >= 0 && (!hosting || h->audio_fd >= 0)) {
        uint64_t now = mono_ns();
        int64_t rem = now < deadline ? (int64_t)((deadline - now + 999999) / 1000000) : 0;
        if (rem > 0) {
            h->ready_json = read_frame_alloc(h->ctrl_fd, rem, &h->ready_len);
        }
    }
    if (!h->ready_json) {
        if (h->ctrl_fd >= 0) { close(h->ctrl_fd); h->ctrl_fd = -1; }
        if (h->audio_fd >= 0) { close(h->audio_fd); h->audio_fd = -1; }
        if (h->stdin_fd >= 0) { close(h->stdin_fd); h->stdin_fd = -1; }
        if (h->pid > 0) { reap_pid(h->pid, 100); h->pid = -1; }
        return false;
    }
    return true;
}

static bool vst3_host_start_reader(Vst3Host *h, bool commands) {
    h->commands = commands;
    h->alive = true;
    h->has_expected = false;
    h->reply_ready = false;
    h->latest_event = h->reply_json = h->edits_at_reply = NULL;
    h->latest_event_len = h->reply_len = h->edits_at_reply_len = 0;
    pthread_mutex_init(&h->mu, NULL);
    init_mono_cond(&h->cv);
    if (spawn_normal_thread(&h->reader, vst3_reader_main, h) != 0) {
        pthread_cond_destroy(&h->cv);
        pthread_mutex_destroy(&h->mu);
        h->alive = false;
        return false;
    }
    h->reader_started = true;
    return true;
}

static void vst3_host_stop(Vst3Host *h) {
    if (h->ctrl_fd >= 0 && h->audio_fd >= 0) {
        char bye[96];
        int n = snprintf(bye, sizeof bye, "{\"cmd\":\"shutdown\",\"id\":%llu}",
                         (unsigned long long)(++h->sequence));
        if (n > 0 && (size_t)n < sizeof bye) {
            (void)write_frame_deadline(h->ctrl_fd, (const uint8_t *)bye, (size_t)n,
                                       mono_ns() + UINT64_C(20000000));
        }
    }
    if (h->ctrl_fd >= 0) (void)shutdown(h->ctrl_fd, SHUT_RDWR);
    if (h->reader_started) {
        pthread_join(h->reader, NULL);
        h->reader_started = false;
        pthread_cond_destroy(&h->cv);
        pthread_mutex_destroy(&h->mu);
    }
    if (h->ctrl_fd >= 0) { close(h->ctrl_fd); h->ctrl_fd = -1; }
    if (h->audio_fd >= 0) { close(h->audio_fd); h->audio_fd = -1; }
    if (h->stdin_fd >= 0) { close(h->stdin_fd); h->stdin_fd = -1; }
    if (h->pid > 0) { reap_pid(h->pid, 100); h->pid = -1; }
    free(h->ready_json); h->ready_json = NULL; h->ready_len = 0;
    free(h->config_json); h->config_json = NULL; h->config_len = 0;
    free(h->latest_event); h->latest_event = NULL; h->latest_event_len = 0;
    free(h->reply_json); h->reply_json = NULL; h->reply_len = 0;
    free(h->edits_at_reply); h->edits_at_reply = NULL; h->edits_at_reply_len = 0;
    h->used = false;
}

uint64_t iso_vst3_probe(const uint8_t *exe, size_t elen, const uint8_t *dir, size_t dlen,
                        const uint8_t *init_line, size_t ilen, const uint8_t *token, size_t tlen,
                        uint64_t timeout_ms, uint8_t *out, size_t cap) {
    char prog[PATH_MAX], tmpdir[PATH_MAX];
    bool has_dir = copy_cstr(tmpdir, sizeof tmpdir, dir, dlen);
    if (tlen != 32 || !has_dir || !copy_cstr(prog, sizeof prog, exe, elen) || iso_vst_scan_cancelled()) {
        if (has_dir) (void)rmdir(tmpdir);
        return 0;
    }
    Vst3Host h;
    vst3_host_init(&h);
    if (!vst3_host_launch(&h, prog, tmpdir, init_line, ilen, token, false, timeout_ms)) return 0;
    uint64_t n = (h.ready_len <= cap) ? (uint64_t)h.ready_len : 0;
    if (n) memcpy(out, h.ready_json, (size_t)n);
    vst3_host_stop(&h);
    return n;
}

static Vst3Host ctl_hosts[VST3_MAX_HOSTS];

int32_t iso_vst3_ctl_find(const uint8_t *src, size_t slen, const uint8_t *flt, size_t flen) {
    char s[256], f[256];
    if (!copy_cstr(s, sizeof s, src, slen) || !copy_cstr(f, sizeof f, flt, flen)) return -1;
    for (int32_t i = 0; i < VST3_MAX_HOSTS; ++i) {
        if (ctl_hosts[i].used && !strcmp(ctl_hosts[i].source, s) && !strcmp(ctl_hosts[i].filter, f)) {
            return i;
        }
    }
    return -1;
}

bool iso_vst3_ctl_alive(int32_t slot) {
    if (slot < 0 || slot >= VST3_MAX_HOSTS || !ctl_hosts[slot].used) return false;
    Vst3Host *h = &ctl_hosts[slot];
    pthread_mutex_lock(&h->mu);
    bool a = h->alive;
    pthread_mutex_unlock(&h->mu);
    return a;
}

uint32_t iso_vst3_ctl_count(void) {
    uint32_t n = 0;
    for (int i = 0; i < VST3_MAX_HOSTS; ++i) if (ctl_hosts[i].used) ++n;
    return n;
}

bool iso_vst3_ctl_slot_key(int32_t slot, uint8_t *sout, size_t scap, uint8_t *fout, size_t fcap,
                           uint64_t *slen, uint64_t *flen) {
    if (slot < 0 || slot >= VST3_MAX_HOSTS || !ctl_hosts[slot].used) return false;
    size_t sn = strlen(ctl_hosts[slot].source), fn = strlen(ctl_hosts[slot].filter);
    if (sn > scap || fn > fcap) return false;
    memcpy(sout, ctl_hosts[slot].source, sn);
    memcpy(fout, ctl_hosts[slot].filter, fn);
    *slen = sn;
    *flen = fn;
    return true;
}

uint64_t iso_vst3_ctl_get_ready(int32_t slot, uint8_t *out, size_t cap) {
    if (slot < 0 || slot >= VST3_MAX_HOSTS || !ctl_hosts[slot].used) return 0;
    Vst3Host *h = &ctl_hosts[slot];
    if (!h->ready_json || h->ready_len > cap) return 0;
    memcpy(out, h->ready_json, h->ready_len);
    return (uint64_t)h->ready_len;
}

uint64_t iso_vst3_ctl_get_config(int32_t slot, uint8_t *out, size_t cap) {
    if (slot < 0 || slot >= VST3_MAX_HOSTS || !ctl_hosts[slot].used) return 0;
    Vst3Host *h = &ctl_hosts[slot];
    if (!h->config_json || h->config_len > cap) return 0;
    memcpy(out, h->config_json, h->config_len);
    return (uint64_t)h->config_len;
}

bool iso_vst3_ctl_set_config(int32_t slot, const uint8_t *cfg, size_t len) {
    if (slot < 0 || slot >= VST3_MAX_HOSTS || !ctl_hosts[slot].used || len > VST_MAX_FRAME) return false;
    uint8_t *copy = len ? malloc(len) : NULL;
    if (len && !copy) return false;
    if (len) memcpy(copy, cfg, len);
    free(ctl_hosts[slot].config_json);
    ctl_hosts[slot].config_json = copy;
    ctl_hosts[slot].config_len = len;
    return true;
}

int32_t iso_vst3_ctl_open(const uint8_t *src, size_t slen, const uint8_t *flt, size_t flen,
                          const uint8_t *exe, size_t elen, const uint8_t *dir, size_t dlen,
                          const uint8_t *init_line, size_t ilen, const uint8_t *token, size_t tlen,
                          uint64_t timeout_ms) {
    char s[256], f[256], prog[PATH_MAX], tmpdir[PATH_MAX];
    bool has_dir = copy_cstr(tmpdir, sizeof tmpdir, dir, dlen);
    if (tlen != 32 || !has_dir || !copy_cstr(s, sizeof s, src, slen) ||
        !copy_cstr(f, sizeof f, flt, flen) || !copy_cstr(prog, sizeof prog, exe, elen)) {
        if (has_dir) (void)rmdir(tmpdir);
        return -1;
    }
    int32_t slot = -1;
    for (int32_t i = 0; i < VST3_MAX_HOSTS; ++i) {
        if (!ctl_hosts[i].used) { slot = i; break; }
    }
    if (slot < 0) {
        (void)rmdir(tmpdir);
        return -1;
    }
    Vst3Host *h = &ctl_hosts[slot];
    vst3_host_init(h);
    if (!vst3_host_launch(h, prog, tmpdir, init_line, ilen, token, true, timeout_ms)) return -1;
    if (!vst3_host_start_reader(h, true)) {
        vst3_host_stop(h);
        return -1;
    }
    strcpy(h->source, s);
    strcpy(h->filter, f);
    h->used = true;
    return slot;
}

uint64_t iso_vst3_ctl_next_seq(int32_t slot) {
    if (slot < 0 || slot >= VST3_MAX_HOSTS || !ctl_hosts[slot].used) return 0;
    return ++ctl_hosts[slot].sequence;
}

int64_t iso_vst3_ctl_cmd(int32_t slot, uint64_t tag, const uint8_t *cmd, size_t clen, uint64_t timeout_ms,
                         uint8_t *rep_out, size_t rcap, uint8_t *ed_out, size_t ecap, uint64_t *ed_len) {
    *ed_len = 0;
    if (slot < 0 || slot >= VST3_MAX_HOSTS || !ctl_hosts[slot].used) return -1;
    Vst3Host *h = &ctl_hosts[slot];
    pthread_mutex_lock(&h->mu);
    bool ok = h->alive && !h->has_expected && !h->reply_ready;
    if (ok) {
        h->has_expected = true;
        h->expected_id = tag;
    }
    pthread_mutex_unlock(&h->mu);
    if (!ok) return -1;

    uint64_t deadline = mono_ns() + timeout_ms * UINT64_C(1000000);
    struct timespec ts;
    mono_deadline_ts(&ts, timeout_ms);
    if (!write_frame_deadline(h->ctrl_fd, cmd, clen, deadline)) {
        pthread_mutex_lock(&h->mu);
        h->has_expected = false;
        pthread_mutex_unlock(&h->mu);
        return -1;
    }

    pthread_mutex_lock(&h->mu);
    while (!h->reply_ready && h->alive) {
        int rc = pthread_cond_timedwait(&h->cv, &h->mu, &ts);
        if (rc == ETIMEDOUT) break;
    }
    int64_t rlen = -1;
    if (h->reply_ready && h->reply_json && h->reply_len <= rcap) {
        memcpy(rep_out, h->reply_json, h->reply_len);
        rlen = (int64_t)h->reply_len;
        if (h->edits_at_reply && h->edits_at_reply_len <= ecap) {
            memcpy(ed_out, h->edits_at_reply, h->edits_at_reply_len);
            *ed_len = (uint64_t)h->edits_at_reply_len;
        }
    }
    free(h->reply_json); h->reply_json = NULL; h->reply_len = 0;
    free(h->edits_at_reply); h->edits_at_reply = NULL; h->edits_at_reply_len = 0;
    h->reply_ready = false;
    h->has_expected = false;
    pthread_mutex_unlock(&h->mu);
    return rlen;
}

void iso_vst3_ctl_close(int32_t slot) {
    if (slot < 0 || slot >= VST3_MAX_HOSTS || !ctl_hosts[slot].used) return;
    vst3_host_stop(&ctl_hosts[slot]);
}

void iso_vst3_ctl_close_all(void) {
    for (int32_t i = 0; i < VST3_MAX_HOSTS; ++i) {
        if (ctl_hosts[i].used) vst3_host_stop(&ctl_hosts[i]);
    }
}

int32_t iso_vst3_ctl_test_pair(int32_t *peer_fd) {
    int32_t slot = -1;
    for (int32_t i = 0; i < VST3_MAX_HOSTS; ++i) {
        if (!ctl_hosts[i].used) { slot = i; break; }
    }
    if (slot < 0) return -1;
    int pair[2];
    if (socketpair(AF_UNIX, SOCK_STREAM | SOCK_CLOEXEC, 0, pair) != 0) return -1;
    Vst3Host *h = &ctl_hosts[slot];
    vst3_host_init(h);
    h->ctrl_fd = pair[0];
    if (!vst3_host_start_reader(h, true)) {
        close(pair[0]);
        close(pair[1]);
        return -1;
    }
    strcpy(h->source, "__test");
    strcpy(h->filter, "__test");
    h->used = true;
    *peer_fd = pair[1];
    return slot;
}

// ---------------------------------------------------------------------------
// VST3 audio worker streams (6 buses x 16 slots, 4-block dry/wet ring)
// All JSON/base64/bundle validation for cold open runs on the SCHED_OTHER
// audio worker thread; the media thread never parses config JSON.
// ---------------------------------------------------------------------------

typedef struct {
    uint8_t magic[4];
    uint32_t number[2], flags;
    float main[VST3_SAMPLES], side[VST3_SAMPLES];
} Vst3WireReq;

typedef struct {
    uint8_t magic[4];
    uint32_t number[2], latency, flags;
    float main[VST3_SAMPLES];
} Vst3WireRep;

_Static_assert(sizeof(Vst3WireReq) == 7696 && sizeof(Vst3WireRep) == 3860, "VST3 v1 frame layout");

typedef struct {
    uint64_t number;
    uint32_t flags;
    float main[VST3_SAMPLES], side[VST3_SAMPLES];
} Vst3InItem;

typedef struct {
    uint64_t number;
    bool bypassed;
    float main[VST3_SAMPLES];
} Vst3OutItem;

typedef struct {
    bool valid;
    char exe[PATH_MAX];
    uint8_t *roots;
    size_t roots_len;
    uint8_t *config;
    size_t config_len;
} Vst3LaunchSpec;

typedef struct Vst3AudioStream {
    bool no_worker;
    bool cap_wait;
    bool isolated;
    bool retry_start;
    uint32_t bus, id;
    char exe[PATH_MAX];
    uint8_t *roots;
    size_t roots_len;
    uint8_t *config;
    size_t config_len;

    pthread_mutex_t mu;
    pthread_cond_t cv;
    pthread_cond_t out_cv;
    Vst3InItem in_q[VST3_DEPTH];
    unsigned in_head, in_count;
    Vst3OutItem out_q[VST3_DEPTH];
    unsigned out_head, out_count;

    _Atomic bool ready, failed, retired, bypassed, done;
    pthread_t thread;

    // Media-thread-only staging & playout buffers (no lock needed).
    float staging_main[VST3_SAMPLES], staging_side[VST3_SAMPLES];
    float dry[VST3_DELAY][VST3_SAMPLES], playing[VST3_SAMPLES];
    bool has_early;
    Vst3OutItem early;
    bool wait_armed;
    unsigned missed_score;
    uint64_t epoch, next, serial, last_used_ns;
    unsigned pos, buffered;
    bool started;
    bool reset;
    uint8_t silent_mode;
    unsigned bypass_run;
    bool ever_wet;

    struct Vst3AudioStream *next_retired;
} Vst3AudioStream;

static pthread_mutex_t vst3_audio_mu = PTHREAD_MUTEX_INITIALIZER;
static Vst3AudioStream *vst3_mixers[VST3_BUSES][VST3_MAX_HOSTS];
static Vst3LaunchSpec vst3_specs[VST3_BUSES][VST3_MAX_HOSTS];
static uint8_t vst3_pending_silent[VST3_BUSES][VST3_MAX_HOSTS];
static bool vst3_pending_reopen[VST3_BUSES][VST3_MAX_HOSTS];
static bool vst3_reserved[VST3_BUSES][VST3_MAX_HOSTS];
static uint64_t vst3_cap_since[VST3_BUSES][VST3_MAX_HOSTS];
static uint32_t vst3_demand[VST3_BUSES] = { 0xffffu, 0xffffu, 0xffffu, 0xffffu, 0xffffu, 0xffffu };
static Vst3AudioStream *vst3_retired_head;
static _Atomic unsigned vst3_audio_workers;

static void vst3_spec_clear(Vst3LaunchSpec *sp) {
    free(sp->roots);
    free(sp->config);
    memset(sp, 0, sizeof *sp);
}

static bool vst3_spec_set(Vst3LaunchSpec *sp, const char *exe, const uint8_t *roots, size_t rlen,
                          const uint8_t *cfg, size_t clen) {
    uint8_t *rc = rlen ? malloc(rlen) : NULL;
    uint8_t *cc = clen ? malloc(clen) : NULL;
    if ((rlen && !rc) || (clen && !cc)) {
        free(rc);
        free(cc);
        return false;
    }
    if (rlen) memcpy(rc, roots, rlen);
    if (clen) memcpy(cc, cfg, clen);
    vst3_spec_clear(sp);
    strcpy(sp->exe, exe);
    sp->roots = rc;
    sp->roots_len = rlen;
    sp->config = cc;
    sp->config_len = clen;
    sp->valid = true;
    return true;
}

static void vst3_clear_pending_silent_bus0(uint32_t id) {
    if (id >= VST3_MAX_HOSTS) return;
    pthread_mutex_lock(&vst3_audio_mu);
    if (!vst3_mixers[0][id]) {
        vst3_pending_silent[0][id] = VST_SILENT_NONE;
        vst3_pending_reopen[0][id] = false;
        vst3_reserved[0][id] = false;
    }
    pthread_mutex_unlock(&vst3_audio_mu);
}

static void vst3_audio_free_stream(Vst3AudioStream *s) {
    if (!s->no_worker) {
        pthread_cond_destroy(&s->out_cv);
        pthread_cond_destroy(&s->cv);
        pthread_mutex_destroy(&s->mu);
    }
    free(s->roots);
    free(s->config);
    free(s);
}

static void vst3_audio_reap_finished(void) {
    Vst3AudioStream **pp = &vst3_retired_head;
    while (*pp) {
        Vst3AudioStream *cur = *pp;
        if (cur->no_worker || atomic_load_explicit(&cur->done, memory_order_acquire)) {
            *pp = cur->next_retired;
            if (!cur->no_worker) pthread_join(cur->thread, NULL);
            vst3_audio_free_stream(cur);
        } else {
            pp = &cur->next_retired;
        }
    }
}

static bool vst3_audio_prepare_and_launch(Vst3AudioStream *s, Vst3Host *h, char want_cid[33]) {
    want_cid[0] = 0;
    const uint8_t *cfg = s->config;
    size_t clen = s->config_len;
    if (!cfg || !clen || !iso_vst_exe_trusted((const uint8_t *)s->exe, strlen(s->exe), true)) return false;

    size_t ps = 0, pe = 0;
    char raw_plugin[PATH_MAX], bundle[PATH_MAX];
    if (!json_obj_find(cfg, clen, "plugin", &ps, &pe) ||
        !json_unescape_str(cfg, ps, pe, raw_plugin, sizeof raw_plugin) ||
        !allowed_bundle_in_roots(raw_plugin, s->roots, s->roots_len, bundle)) {
        return false;
    }

    size_t cs = 0, ce = 0;
    if (json_obj_find(cfg, clen, "class_id", &cs, &ce) &&
        !(ce - cs == 4 && memcmp(cfg + cs, "null", 4) == 0)) {
        char raw_cid[64];
        if (!json_unescape_str(cfg, cs, ce, raw_cid, sizeof raw_cid) || strlen(raw_cid) != 32) return false;
        for (size_t i = 0; i < 32; ++i) {
            uint8_t c = (uint8_t)raw_cid[i];
            if (c >= 'a' && c <= 'f') c = (uint8_t)(c - 'a' + 'A');
            if (!((c >= '0' && c <= '9') || (c >= 'A' && c <= 'F'))) return false;
            want_cid[i] = (char)c;
        }
        want_cid[32] = 0;
    }

    bool sidechain = false;
    size_t scs = 0, sce = 0;
    if (!s->isolated && json_obj_find(cfg, clen, "sidechain_source", &scs, &sce)) {
        char sc_name[256];
        if (json_unescape_str(cfg, scs, sce, sc_name, sizeof sc_name) && sc_name[0] != 0) sidechain = true;
    }

    size_t st_vs = 0, st_ve = 0, ct_vs = 0, ct_ve = 0;
    if (!valid_b64_field(cfg, clen, "state", &st_vs, &st_ve) ||
        !valid_b64_field(cfg, clen, "controller_state", &ct_vs, &ct_ve)) {
        return false;
    }

    if (atomic_load_explicit(&s->retired, memory_order_acquire)) return false;

    char tmpdir[PATH_MAX], cpath[PATH_MAX], apath[PATH_MAX], token[33];
    if (!random_hex_token(token) || !make_tmpdir_cstr(tmpdir, sizeof tmpdir)) return false;
    int cn = snprintf(cpath, sizeof cpath, "%s/c", tmpdir);
    int an = snprintf(apath, sizeof apath, "%s/a", tmpdir);
    if (cn <= 0 || (size_t)cn >= sizeof cpath || an <= 0 || (size_t)an >= sizeof apath) {
        (void)rmdir(tmpdir);
        return false;
    }

    StrBuf sb = {0};
    bool ok = sb_push_lit(&sb, "{\"version\":1,\"token\":\"") &&
              sb_push(&sb, token, 32) &&
              sb_push_lit(&sb, "\",\"ctrl_endpoint\":") && sb_push_json_str(&sb, cpath) &&
              sb_push_lit(&sb, ",\"audio_endpoint\":") && sb_push_json_str(&sb, apath) &&
              sb_push_lit(&sb, ",\"mode\":{\"kind\":\"host\",\"bundle_path\":") && sb_push_json_str(&sb, bundle) &&
              sb_push_lit(&sb, ",\"sample_rate\":48000,\"max_block_size\":480,\"sidechain_enabled\":") &&
              sb_push_lit(&sb, sidechain ? "true" : "false") &&
              sb_push_lit(&sb, ",\"title\":\"Isocast\"");
    if (ok && want_cid[0]) {
        ok = sb_push_lit(&sb, ",\"class_id\":\"") && sb_push(&sb, want_cid, 32) && sb_push_lit(&sb, "\"");
    }
    if (ok && st_ve > st_vs) {
        ok = sb_push_lit(&sb, ",\"state\":") && sb_push(&sb, cfg + st_vs, st_ve - st_vs);
    }
    if (ok && ct_ve > ct_vs) {
        ok = sb_push_lit(&sb, ",\"controller_state\":") && sb_push(&sb, cfg + ct_vs, ct_ve - ct_vs);
    }
    if (ok) ok = sb_push_lit(&sb, "}}\n");
    if (!ok || atomic_load_explicit(&s->retired, memory_order_acquire)) {
        free(sb.data);
        (void)rmdir(tmpdir);
        return false;
    }

    ok = vst3_host_launch(h, s->exe, tmpdir, sb.data, sb.len, (const uint8_t *)token, true, 2000);
    free(sb.data);
    return ok;
}

static void *vst3_audio_worker(void *arg) {
    reset_normal_sched();
    Vst3AudioStream *s = (Vst3AudioStream *)arg;
    Vst3Host h;
    vst3_host_init(&h);
    char want_cid[33] = {0};

    bool open_ok = false;
    unsigned max_attempts = s->retry_start ? 7u : 1u;
    uint64_t retry_until = mono_ns() + VST_RETRY_WINDOW_NS;
    for (unsigned attempt = 0; attempt < max_attempts; ++attempt) {
        if (atomic_load_explicit(&s->retired, memory_order_acquire)) break;
        if (attempt > 0) {
            struct timespec ts;
            mono_deadline_ts(&ts, VST_START_BACKOFF_MS[attempt - 1]);
            pthread_mutex_lock(&s->mu);
            while (!atomic_load_explicit(&s->retired, memory_order_acquire)) {
                if (pthread_cond_timedwait(&s->cv, &s->mu, &ts) != 0) break;
            }
            pthread_mutex_unlock(&s->mu);
            if (atomic_load_explicit(&s->retired, memory_order_acquire)) break;
        }
        bool last_try = attempt > 0 && mono_ns() >= retry_until;
        vst3_host_init(&h);
        want_cid[0] = 0;
        open_ok = vst3_audio_prepare_and_launch(s, &h, want_cid);
        if (open_ok) {
            size_t ks = 0, ke = 0, ls = 0, le = 0, cs = 0, ce = 0;
            uint64_t lat = 0;
            open_ok = json_obj_find(h.ready_json, h.ready_len, "kind", &ks, &ke) &&
                      json_is_str_lit(h.ready_json, ks, ke, "ready") &&
                      json_obj_find(h.ready_json, h.ready_len, "latency_samples", &ls, &le) &&
                      json_parse_exact_u64(h.ready_json, ls, le, &lat) && lat <= VST3_MAX_LATENCY &&
                      json_obj_find(h.ready_json, h.ready_len, "class", &cs, &ce) && h.ready_json[cs] == '{';
            if (open_ok && want_cid[0]) {
                size_t ids = 0, ide = 0;
                open_ok = json_obj_find(h.ready_json + cs, ce - cs, "class_id", &ids, &ide) &&
                          json_is_str_lit(h.ready_json + cs, ids, ide, want_cid);
            }
            if (open_ok) open_ok = vst3_host_start_reader(&h, false);
        }
        if (open_ok) break;
        vst3_host_stop(&h);
        if (last_try) break;
    }
    free(s->roots); s->roots = NULL; s->roots_len = 0;
    free(s->config); s->config = NULL; s->config_len = 0;
    if (!open_ok) {
        vst3_host_stop(&h);
        if (!atomic_load_explicit(&s->retired, memory_order_acquire)) {
            atomic_store_explicit(&s->failed, true, memory_order_release);
        }
        pthread_mutex_lock(&s->mu);
        pthread_cond_broadcast(&s->out_cv);
        pthread_mutex_unlock(&s->mu);
        atomic_fetch_sub_explicit(&vst3_audio_workers, 1, memory_order_acq_rel);
        atomic_store_explicit(&s->done, true, memory_order_release);
        return NULL;
    }
    pthread_mutex_lock(&s->mu);
    while (s->in_count > VST3_DELAY) {
        s->in_head = (s->in_head + 1) % VST3_DEPTH;
        --s->in_count;
    }
    pthread_mutex_unlock(&s->mu);
    atomic_store_explicit(&s->ready, true, memory_order_release);

    Vst3WireReq wreq;
    Vst3WireRep wrep;
    memcpy(wreq.magic, "V3AQ", 4);
    unsigned slow_score = 0;
    uint64_t last_num = 0;
    bool ok = true;

    while (ok && !atomic_load_explicit(&s->retired, memory_order_acquire) &&
           !atomic_load_explicit(&s->failed, memory_order_acquire)) {
        Vst3InItem item;
        bool have = false;
        pthread_mutex_lock(&s->mu);
        while (s->in_count == 0 && !atomic_load_explicit(&s->retired, memory_order_acquire) &&
               !atomic_load_explicit(&s->failed, memory_order_acquire)) {
            pthread_cond_wait(&s->cv, &s->mu);
        }
        if (s->in_count > 0 && !atomic_load_explicit(&s->retired, memory_order_acquire) &&
            !atomic_load_explicit(&s->failed, memory_order_acquire)) {
            item = s->in_q[s->in_head];
            s->in_head = (s->in_head + 1) % VST3_DEPTH;
            --s->in_count;
            have = true;
        }
        pthread_mutex_unlock(&s->mu);
        if (!have) break;

        if (last_num != 0 && item.number != last_num + 1) item.flags |= 2u;
        last_num = item.number;
        memcpy(wreq.number, &item.number, 8);
        wreq.flags = item.flags;
        memcpy(wreq.main, item.main, sizeof wreq.main);
        bool has_side = (item.flags & 1u) != 0;
        size_t send_n = offsetof(Vst3WireReq, side);
        if (has_side) {
            memcpy(wreq.side, item.side, sizeof wreq.side);
            send_n = sizeof wreq;
        }

        uint64_t started = mono_ns();
        uint64_t io_dl = started + (uint64_t)VST3_AUDIO_IO_MS * UINT64_C(1000000);
        bool sent = vst_io_deadline(h.audio_fd, (uint8_t *)&wreq, send_n, true, &io_dl) == 1;
        bool got = sent && vst_io_deadline(h.audio_fd, (uint8_t *)&wrep, sizeof wrep, false, &io_dl) == 1;
        uint64_t elapsed = mono_ns() - started;

        uint64_t got_num = 0;
        memcpy(&got_num, wrep.number, 8);
        if (!got || memcmp(wrep.magic, "V3AR", 4) != 0 || got_num != item.number ||
            wrep.latency > VST3_MAX_LATENCY || (wrep.flags & ~1u) != 0) {
            ok = false;
            break;
        }
        bool byp = (wrep.flags & 1u) != 0;
        if (byp) {
            atomic_store_explicit(&s->bypassed, true, memory_order_release);
        } else if (elapsed >= SLOW_BLOCK_NS) {
            slow_score += 2;
            if (slow_score >= VST3_MAX_SLOW * 2) {
                ok = false;
                break;
            }
        } else if (slow_score > 0) {
            --slow_score;
        }

        Vst3OutItem out_item;
        out_item.number = item.number;
        out_item.bypassed = byp;
        if (!byp) {
            for (unsigned i = 0; i < VST3_SAMPLES; ++i) out_item.main[i] = safe_pcm(wrep.main[i]);
        } else {
            memset(out_item.main, 0, sizeof out_item.main);
        }

        pthread_mutex_lock(&s->mu);
        if (s->out_count == VST3_DEPTH) {
            s->out_head = (s->out_head + 1) % VST3_DEPTH;
            --s->out_count;
        }
        unsigned tail = (s->out_head + s->out_count) % VST3_DEPTH;
        s->out_q[tail] = out_item;
        ++s->out_count;
        pthread_cond_signal(&s->out_cv);
        pthread_mutex_unlock(&s->mu);
    }

    vst3_host_stop(&h);
    if (!ok && !atomic_load_explicit(&s->retired, memory_order_acquire)) {
        atomic_store_explicit(&s->failed, true, memory_order_release);
    }
    pthread_mutex_lock(&s->mu);
    pthread_cond_broadcast(&s->out_cv);
    pthread_mutex_unlock(&s->mu);
    atomic_fetch_sub_explicit(&vst3_audio_workers, 1, memory_order_acq_rel);
    atomic_store_explicit(&s->done, true, memory_order_release);
    return NULL;
}

static void vst3_copy_delay_state(Vst3AudioStream *dst, const Vst3AudioStream *src) {
    if (!dst || !src) return;
    dst->started = src->started;
    dst->epoch = src->epoch;
    dst->next = src->next;
    dst->serial = src->serial;
    dst->pos = src->pos;
    dst->buffered = src->buffered;
    memcpy(dst->dry, src->dry, sizeof dst->dry);
    memcpy(dst->playing, src->playing, sizeof dst->playing);
    memcpy(dst->staging_main, src->staging_main, sizeof dst->staging_main);
    memcpy(dst->staging_side, src->staging_side, sizeof dst->staging_side);
}

static void vst3_audio_retire_locked(Vst3AudioStream *s) {
    if (!s) return;
    if (s->no_worker) {
        vst3_audio_free_stream(s);
        return;
    }
    atomic_store_explicit(&s->retired, true, memory_order_release);
    pthread_mutex_lock(&s->mu);
    pthread_cond_broadcast(&s->cv);
    pthread_cond_broadcast(&s->out_cv);
    pthread_mutex_unlock(&s->mu);
    s->next_retired = vst3_retired_head;
    vst3_retired_head = s;
}

static bool vst3_slot_retiring_locked(uint32_t id, uint32_t bus) {
    for (Vst3AudioStream *cur = vst3_retired_head; cur; cur = cur->next_retired) {
        if (!cur->no_worker && cur->bus == bus && cur->id == id &&
            !atomic_load_explicit(&cur->done, memory_order_acquire)) {
            return true;
        }
    }
    return false;
}

static bool vst3_is_admitted(const Vst3AudioStream *s) {
    return s && !s->no_worker &&
           !atomic_load_explicit(&s->done, memory_order_acquire) &&
           !atomic_load_explicit(&s->failed, memory_order_acquire);
}

static unsigned vst3_reserved_count_locked(void) {
    unsigned n = 0;
    for (uint32_t b = 0; b < VST3_BUSES; ++b) {
        if (b == 5) continue;
        for (uint32_t i = 0; i < VST3_MAX_HOSTS; ++i) {
            if (vst3_reserved[b][i]) ++n;
        }
    }
    return n;
}

static bool vst3_at_cap_locked(uint32_t bus, uint32_t id) {
    unsigned w = atomic_load_explicit(&vst3_audio_workers, memory_order_acquire);
    if (w >= VST3_MAX_HOSTS) return true;
    if (bus != 5 && vst3_reserved[bus][id]) return false;
    return w + vst3_reserved_count_locked() >= VST3_MAX_HOSTS;
}

static void vst3_retire_slot_locked(uint32_t id, uint32_t bus, bool hard, bool known_wet) {
    Vst3AudioStream *s = vst3_mixers[bus][id];
    uint8_t cur = vst_max_mode(vst3_pending_silent[bus][id], s ? s->silent_mode : VST_SILENT_NONE);
    uint8_t next = VST_SILENT_NONE;
    if (hard || cur == VST_SILENT_HARD) {
        next = VST_SILENT_HARD;
    } else if (known_wet || cur == VST_SILENT_SOFT || (s && s->ever_wet)) {
        next = VST_SILENT_SOFT;
    }
    bool demanded = (vst3_demand[bus] & (1u << id)) != 0;
    bool keep_res = demanded && (vst3_reserved[bus][id] || vst3_is_admitted(s));
    if (s) {
        vst3_audio_retire_locked(s);
        vst3_mixers[bus][id] = NULL;
    }
    vst3_pending_silent[bus][id] = next;
    vst3_pending_reopen[bus][id] = (next != VST_SILENT_NONE);
    vst3_reserved[bus][id] = keep_res;
    vst3_cap_since[bus][id] = 0;
}

static bool vst3_evict_idle_locked(uint32_t skip_bus, uint32_t skip_id) {
    uint32_t best_b = 0, best_i = 0;
    uint64_t best_ns = UINT64_MAX;
    bool found = false;
    for (uint32_t b = 0; b < VST3_BUSES; ++b) {
        if (b == 5) continue;
        for (uint32_t i = 0; i < VST3_MAX_HOSTS; ++i) {
            if (b == skip_bus && i == skip_id) continue;
            if ((vst3_demand[b] & (1u << i)) != 0) continue;
            Vst3AudioStream *cand = vst3_mixers[b][i];
            if (!cand || cand->no_worker ||
                atomic_load_explicit(&cand->done, memory_order_acquire) ||
                atomic_load_explicit(&cand->retired, memory_order_acquire)) continue;
            if (!found || cand->last_used_ns < best_ns) {
                best_ns = cand->last_used_ns;
                best_b = b;
                best_i = i;
                found = true;
            }
        }
    }
    if (!found) return false;
    Vst3AudioStream *victim = vst3_mixers[best_b][best_i];
    uint8_t cur = vst_max_mode(vst3_pending_silent[best_b][best_i], victim->silent_mode);
    if (cur == VST_SILENT_HARD) {
        vst3_pending_silent[best_b][best_i] = VST_SILENT_HARD;
    } else if (cur == VST_SILENT_SOFT || victim->ever_wet) {
        vst3_pending_silent[best_b][best_i] = VST_SILENT_SOFT;
    }
    vst3_pending_reopen[best_b][best_i] = true;
    vst3_audio_retire_locked(victim);
    vst3_mixers[best_b][best_i] = NULL;
    return true;
}

static Vst3AudioStream *vst3_install_stub_locked(uint32_t id, uint32_t bus, bool cap_wait, const Vst3AudioStream *carry) {
    Vst3AudioStream *stub = calloc(1, sizeof *stub);
    if (!stub) return NULL;
    stub->no_worker = true;
    stub->cap_wait = cap_wait;
    stub->bus = bus;
    stub->id = id;
    // Only a hard privacy latch stays silent on a failure or cap-wait stub.
    stub->silent_mode = (bus != 5 && vst3_pending_silent[bus][id] == VST_SILENT_HARD)
                            ? VST_SILENT_HARD : VST_SILENT_NONE;
    vst3_pending_silent[bus][id] = VST_SILENT_NONE;
    vst3_pending_reopen[bus][id] = false;
    if (!cap_wait) vst3_reserved[bus][id] = false;
    atomic_store_explicit(&stub->failed, true, memory_order_release);
    atomic_store_explicit(&stub->done, true, memory_order_release);
    if (carry && stub->silent_mode == VST_SILENT_NONE) vst3_copy_delay_state(stub, carry);
    vst3_mixers[bus][id] = stub;
    return stub;
}

static void vst_fill_unready(float *block, size_t n, bool silent) {
    if (silent) {
        memset(block, 0, n * sizeof(float));
    } else {
        for (size_t i = 0; i < n; ++i) block[i] = safe_pcm(block[i]);
    }
}

static Vst3AudioStream *vst3_audio_spawn_from_spec_locked(uint32_t id, uint32_t bus,
                                                          const Vst3LaunchSpec *sp, uint64_t now) {
    Vst3AudioStream *s = calloc(1, sizeof *s);
    if (!s) { vst3_reserved[bus][id] = false; return NULL; }
    s->bus = bus;
    s->id = id;
    s->isolated = (bus == 5);
    strcpy(s->exe, sp->exe);
    s->roots = sp->roots_len ? malloc(sp->roots_len) : NULL;
    s->config = sp->config_len ? malloc(sp->config_len) : NULL;
    if ((sp->roots_len && !s->roots) || (sp->config_len && !s->config)) {
        free(s->roots);
        free(s->config);
        free(s);
        vst3_reserved[bus][id] = false;
        return NULL;
    }
    if (sp->roots_len) memcpy(s->roots, sp->roots, sp->roots_len);
    s->roots_len = sp->roots_len;
    if (sp->config_len) memcpy(s->config, sp->config, sp->config_len);
    s->config_len = sp->config_len;
    s->reset = true;
    s->wait_armed = true;
    s->last_used_ns = now;
    s->silent_mode = (bus != 5) ? vst3_pending_silent[bus][id] : VST_SILENT_NONE;
    s->retry_start = (s->silent_mode != VST_SILENT_NONE) || vst3_pending_reopen[bus][id];
    pthread_mutex_init(&s->mu, NULL);
    init_mono_cond(&s->cv);
    init_mono_cond(&s->out_cv);
    atomic_fetch_add_explicit(&vst3_audio_workers, 1, memory_order_acq_rel);
    if (spawn_normal_thread(&s->thread, vst3_audio_worker, s) != 0) {
        atomic_fetch_sub_explicit(&vst3_audio_workers, 1, memory_order_acq_rel);
        vst3_audio_free_stream(s);
        (void)vst3_install_stub_locked(id, bus, false, NULL);
        return NULL;
    }
    vst3_pending_silent[bus][id] = VST_SILENT_NONE;
    vst3_pending_reopen[bus][id] = false;
    vst3_reserved[bus][id] = false;
    vst3_cap_since[bus][id] = 0;
    vst3_mixers[bus][id] = s;
    return s;
}

void iso_vst3_audio_fail(uint32_t id, uint32_t bus) {
    if (id >= VST3_MAX_HOSTS || bus >= VST3_BUSES) return;
    pthread_mutex_lock(&vst3_audio_mu);
    vst3_audio_reap_finished();
    Vst3AudioStream *prev = vst3_mixers[bus][id];
    vst3_spec_clear(&vst3_specs[bus][id]);
    if (prev && prev->no_worker) {
        prev->cap_wait = false;
        uint8_t m = vst_max_mode(prev->silent_mode, vst3_pending_silent[bus][id]);
        prev->silent_mode = (bus != 5 && m == VST_SILENT_HARD) ? VST_SILENT_HARD : VST_SILENT_NONE;
        vst3_pending_silent[bus][id] = VST_SILENT_NONE;
        vst3_pending_reopen[bus][id] = false;
        vst3_reserved[bus][id] = false;
        atomic_store_explicit(&prev->failed, true, memory_order_release);
        pthread_mutex_unlock(&vst3_audio_mu);
        if (bus == 0) vst2_clear_pending_silent(id);
        return;
    }
    if (prev && bus != 5 && prev->silent_mode == VST_SILENT_HARD) {
        vst3_pending_silent[bus][id] = VST_SILENT_HARD;
    }
    vst3_reserved[bus][id] = false;
    vst3_mixers[bus][id] = NULL;
    (void)vst3_install_stub_locked(id, bus, false, prev);
    if (prev) vst3_audio_retire_locked(prev);
    pthread_mutex_unlock(&vst3_audio_mu);
    if (bus == 0) vst2_clear_pending_silent(id);
}

bool iso_vst3_audio_open(uint32_t id, uint32_t bus, const uint8_t *exe, size_t elen,
                         const uint8_t *roots, size_t rlen, const uint8_t *cfg, size_t clen) {
    if (id >= VST3_MAX_HOSTS || bus >= VST3_BUSES || clen > VST_MAX_FRAME || rlen > VST_MAX_ENV) {
        iso_vst3_audio_fail(id, bus);
        return false;
    }
    char prog[PATH_MAX];
    if (!copy_cstr(prog, sizeof prog, exe, elen)) {
        iso_vst3_audio_fail(id, bus);
        return false;
    }

    uint64_t now = mono_ns();
    pthread_mutex_lock(&vst3_audio_mu);
    vst3_audio_reap_finished();
    Vst3AudioStream *prev = vst3_mixers[bus][id];
    Vst3AudioStream *carry = NULL;
    if (prev) {
        if (bus != 5) vst3_pending_silent[bus][id] = vst_max_mode(vst3_pending_silent[bus][id], prev->silent_mode);
        if (prev->no_worker && vst3_pending_silent[bus][id] == VST_SILENT_NONE) {
            carry = prev;
        } else {
            vst3_audio_retire_locked(prev);
        }
        vst3_mixers[bus][id] = NULL;
    }
    if (!vst3_spec_set(&vst3_specs[bus][id], prog, roots, rlen, cfg, clen)) {
        if (carry) vst3_mixers[bus][id] = carry;
        vst3_reserved[bus][id] = false;
        pthread_mutex_unlock(&vst3_audio_mu);
        return false;
    }
    if (vst3_slot_retiring_locked(id, bus)) {
        if (carry) vst3_audio_retire_locked(carry);
        pthread_mutex_unlock(&vst3_audio_mu);
        if (bus == 0) vst2_clear_pending_silent(id);
        return true;
    }
    if (vst3_at_cap_locked(bus, id)) {
        if (carry) {
            carry->cap_wait = true;
            vst3_mixers[bus][id] = carry;
        } else if (!(bus != 5 && vst3_pending_silent[bus][id] != VST_SILENT_NONE)) {
            (void)vst3_install_stub_locked(id, bus, true, NULL);
        }
        pthread_mutex_unlock(&vst3_audio_mu);
        return false;
    }
    Vst3AudioStream *s = vst3_audio_spawn_from_spec_locked(id, bus, &vst3_specs[bus][id], now);
    if (s && carry && s->silent_mode == VST_SILENT_NONE) vst3_copy_delay_state(s, carry);
    if (carry) vst3_audio_retire_locked(carry);
    pthread_mutex_unlock(&vst3_audio_mu);
    if (s && bus == 0) vst2_clear_pending_silent(id);
    return s != NULL;
}

void iso_vst3_audio_retire(uint32_t id, uint32_t bus) {
    if (id >= VST3_MAX_HOSTS || bus >= VST3_BUSES || bus == 5) return;
    pthread_mutex_lock(&vst3_audio_mu);
    vst3_audio_reap_finished();
    vst3_retire_slot_locked(id, bus, true, false);
    pthread_mutex_unlock(&vst3_audio_mu);
}

void iso_vst3_audio_restart(uint32_t id, uint32_t bus, bool known_wet) {
    if (id >= VST3_MAX_HOSTS || bus >= VST3_BUSES || bus == 5) return;
    pthread_mutex_lock(&vst3_audio_mu);
    vst3_audio_reap_finished();
    vst3_retire_slot_locked(id, bus, false, known_wet);
    pthread_mutex_unlock(&vst3_audio_mu);
}

bool iso_vst3_audio_latched(uint32_t id, uint32_t bus) {
    if (id >= VST3_MAX_HOSTS || bus >= VST3_BUSES || bus == 5) return false;
    pthread_mutex_lock(&vst3_audio_mu);
    bool out = vst3_pending_silent[bus][id] == VST_SILENT_HARD ||
               (vst3_mixers[bus][id] && vst3_mixers[bus][id]->silent_mode == VST_SILENT_HARD);
    pthread_mutex_unlock(&vst3_audio_mu);
    return out;
}

bool iso_vst3_audio_was_wet(uint32_t id, uint32_t bus) {
    if (id >= VST3_MAX_HOSTS || bus >= VST3_BUSES || bus == 5) return false;
    pthread_mutex_lock(&vst3_audio_mu);
    Vst3AudioStream *s = vst3_mixers[bus][id];
    bool out = vst3_pending_silent[bus][id] == VST_SILENT_SOFT ||
               (s && (s->ever_wet || s->silent_mode == VST_SILENT_SOFT));
    pthread_mutex_unlock(&vst3_audio_mu);
    return out;
}

void iso_vst3_audio_demand(uint32_t bus, uint32_t mask) {
    if (bus >= VST3_BUSES || bus == 5) return;
    uint32_t m = mask & 0xffffu;
    pthread_mutex_lock(&vst3_audio_mu);
    vst3_demand[bus] = m;
    for (unsigned i = 0; i < VST3_MAX_HOSTS; ++i) {
        if ((m & (1u << i)) == 0) vst3_reserved[bus][i] = false;
    }
    pthread_mutex_unlock(&vst3_audio_mu);
}

// Returns: 1 = OK, 0 = failed/bypassed (warn), -1 = not open yet, -2 = silent open needed.
int32_t iso_vst3_audio_step(uint32_t id, uint32_t bus, uint64_t epoch, uint64_t at,
                            float *block, size_t n, const float *side, size_t count) {
    if (id >= VST3_MAX_HOSTS || bus >= VST3_BUSES || n != 256 || (count && count != 256)) return 0;
    uint64_t now = mono_ns();
    bool clear_vst2_bus0 = false;
    bool cap_grace = false;
    pthread_mutex_lock(&vst3_audio_mu);
    if (vst3_retired_head) vst3_audio_reap_finished();
    Vst3AudioStream *s = vst3_mixers[bus][id];
    if (s && s->started && bus != 5 && epoch != s->epoch) {
        // Privacy boundary: retire the old helper (or dry delay stub) off the
        // media thread and recreate from saved launch details once it exits;
        // stay silent until wet.
        vst3_retire_slot_locked(id, bus, true, false);
        s = NULL;
        vst3_audio_reap_finished();
    }
    if (!s || s->cap_wait) {
        uint8_t pm = (bus != 5) ? vst_max_mode(vst3_pending_silent[bus][id], s ? s->silent_mode : VST_SILENT_NONE)
                                : VST_SILENT_NONE;
        if (vst3_slot_retiring_locked(id, bus)) {
            pthread_mutex_unlock(&vst3_audio_mu);
            vst_fill_unready(block, n, pm != VST_SILENT_NONE);
            return 1;
        }
        if (vst3_at_cap_locked(bus, id)) {
            bool draining = vst3_retired_head != NULL;
            if (!draining && vst3_evict_idle_locked(bus, id)) draining = true;
            if (vst3_cap_since[bus][id] == 0) vst3_cap_since[bus][id] = now;
            cap_grace = draining || (now - vst3_cap_since[bus][id] < VST_CAP_GRACE_NS);
            if (pm == VST_SILENT_HARD || (pm == VST_SILENT_SOFT && cap_grace)) {
                pthread_mutex_unlock(&vst3_audio_mu);
                vst_fill_unready(block, n, true);
                return cap_grace ? 1 : 0;
            }
            if (pm == VST_SILENT_SOFT) {
                vst3_pending_silent[bus][id] = VST_SILENT_NONE;
                vst3_reserved[bus][id] = false;
                if (s) s->silent_mode = VST_SILENT_NONE;
                clear_vst2_bus0 = (bus == 0);
            }
            if (!s) {
                // Keep the dry delay ring running while all 16 worker slots are busy so
                // bypassed audio stays aligned with the mixer's VST3 latency compensation.
                s = vst3_install_stub_locked(id, bus, true, NULL);
                if (!s) {
                    pthread_mutex_unlock(&vst3_audio_mu);
                    if (clear_vst2_bus0) vst2_clear_pending_silent(id);
                    vst_fill_unready(block, n, false);
                    return cap_grace ? 1 : 0;
                }
            }
        } else {
            vst3_cap_since[bus][id] = 0;
            if (!vst3_specs[bus][id].valid) {
                pthread_mutex_unlock(&vst3_audio_mu);
                return pm != VST_SILENT_NONE ? -2 : -1;
            }
            Vst3AudioStream *carry = (s && s->no_worker && pm == VST_SILENT_NONE) ? s : NULL;
            if (s && !carry) {
                if (bus != 5) vst3_pending_silent[bus][id] = vst_max_mode(vst3_pending_silent[bus][id], s->silent_mode);
                vst3_audio_retire_locked(s);
            }
            vst3_mixers[bus][id] = NULL;
            s = vst3_audio_spawn_from_spec_locked(id, bus, &vst3_specs[bus][id], now);
            if (s && carry && s->silent_mode == VST_SILENT_NONE) vst3_copy_delay_state(s, carry);
            if (carry) vst3_audio_retire_locked(carry);
            if (s && bus == 0) clear_vst2_bus0 = true;
            if (!s) {
                if (pm == VST_SILENT_SOFT) {
                    vst3_pending_silent[bus][id] = VST_SILENT_NONE;
                    clear_vst2_bus0 = (bus == 0);
                }
                s = vst3_mixers[bus][id];
                if (!s || pm == VST_SILENT_HARD) {
                    pthread_mutex_unlock(&vst3_audio_mu);
                    if (clear_vst2_bus0) vst2_clear_pending_silent(id);
                    vst_fill_unready(block, n, pm == VST_SILENT_HARD);
                    return 0;
                }
            }
        }
    }
    s->last_used_ns = now;
    pthread_mutex_unlock(&vst3_audio_mu);
    if (clear_vst2_bus0) vst2_clear_pending_silent(id);

    if (!s->started) {
        s->started = true;
        s->epoch = epoch;
        s->next = at;
        s->pos = s->buffered = 0;
        s->reset = true;
    } else if (at != s->next) {
        s->pos = s->buffered = 0;
        s->reset = true;
    }
    s->next = at + 128;

    if (s->silent_mode != VST_SILENT_NONE) {
        if (atomic_load_explicit(&s->failed, memory_order_acquire)) {
            if (s->silent_mode == VST_SILENT_HARD) {
                memset(block, 0, n * sizeof(float));
                return 0;
            }
            s->silent_mode = VST_SILENT_NONE;
        } else if (!atomic_load_explicit(&s->ready, memory_order_acquire)) {
            memset(block, 0, n * sizeof(float));
            s->pos = s->buffered = 0;
            s->reset = true;
            return 1;
        }
    }

    for (unsigned j = 0; j < 128; ++j) {
        unsigned k = (unsigned)(s->serial % VST3_DELAY);
        if (s->pos == 0 && s->buffered == VST3_DELAY) {
            if (s->no_worker) {
                memcpy(s->playing, s->dry[k], sizeof s->playing);
            } else {
                uint64_t wanted = s->serial - VST3_DELAY + 1;
                bool got_wet = false;
                bool got_bypassed = false;
                bool did_wait = false;
                for (unsigned tries = 0; tries <= VST3_DEPTH + 2; ++tries) {
                    Vst3OutItem resp;
                    bool have = false;
                    if (s->has_early) {
                        resp = s->early;
                        s->has_early = false;
                        have = true;
                    } else {
                        pthread_mutex_lock(&s->mu);
                        if (s->out_count == 0 && !did_wait && s->wait_armed &&
                            atomic_load_explicit(&s->ready, memory_order_acquire) &&
                            !atomic_load_explicit(&s->failed, memory_order_acquire) &&
                            !atomic_load_explicit(&s->retired, memory_order_acquire)) {
                            uint64_t t0 = mono_ns();
                            uint64_t avail = media_wait_budget_ns(t0);
                            if (avail > 0) {
                                did_wait = true;
                                struct timespec ts;
                                mono_deadline_ts_ns(&ts, avail);
                                bool timed_out = false;
                                while (s->out_count == 0 &&
                                       !atomic_load_explicit(&s->failed, memory_order_acquire) &&
                                       !atomic_load_explicit(&s->retired, memory_order_acquire)) {
                                    if (pthread_cond_timedwait(&s->out_cv, &s->mu, &ts) == ETIMEDOUT) {
                                        timed_out = true;
                                        break;
                                    }
                                }
                                uint64_t t1 = mono_ns();
                                media_wait_spent(t1, t1 > t0 ? t1 - t0 : 0);
                                if (timed_out && s->out_count == 0) s->wait_armed = false;
                            }
                        }
                        if (s->out_count > 0) {
                            resp = s->out_q[s->out_head];
                            s->out_head = (s->out_head + 1) % VST3_DEPTH;
                            --s->out_count;
                            have = true;
                        }
                        pthread_mutex_unlock(&s->mu);
                    }
                    if (!have) break;
                    if (resp.number == wanted) {
                        if (resp.bypassed) {
                            got_bypassed = true;
                        } else {
                            memcpy(s->playing, resp.main, sizeof s->playing);
                            got_wet = true;
                        }
                        break;
                    }
                    if (resp.number > wanted) {
                        s->early = resp;
                        s->has_early = true;
                        break;
                    }
                }
                if (got_wet) {
                    s->ever_wet = true;
                    s->silent_mode = VST_SILENT_NONE;
                    s->bypass_run = 0;
                    if (!did_wait) s->wait_armed = true;
                    if (s->missed_score > 0) --s->missed_score;
                } else {
                    if (got_bypassed && s->silent_mode == VST_SILENT_SOFT &&
                        ++s->bypass_run >= VST_SOFT_MAX_BYPASS) {
                        s->silent_mode = VST_SILENT_NONE;
                    }
                    if (s->silent_mode != VST_SILENT_NONE) {
                        memset(s->playing, 0, sizeof s->playing);
                    } else {
                        memcpy(s->playing, s->dry[k], sizeof s->playing);
                    }
                    if (!got_bypassed && atomic_load_explicit(&s->ready, memory_order_acquire) &&
                        !atomic_load_explicit(&s->failed, memory_order_acquire) &&
                        !atomic_load_explicit(&s->retired, memory_order_acquire)) {
                        s->missed_score += 2;
                        if (s->missed_score >= VST3_MAX_SLOW * 2) {
                            atomic_store_explicit(&s->failed, true, memory_order_release);
                            pthread_mutex_lock(&s->mu);
                            pthread_cond_broadcast(&s->cv);
                            pthread_mutex_unlock(&s->mu);
                        }
                    }
                }
            }
        }
        for (unsigned ch = 0; ch < 2; ++ch) {
            unsigned i = ch * 128 + j, p = s->pos * 2 + ch;
            float val = safe_pcm(block[i]);
            s->dry[k][p] = s->staging_main[p] = val;
            if (count) s->staging_side[p] = safe_pcm(side[i]);
            block[i] = s->buffered == VST3_DELAY ? safe_pcm(s->playing[p]) : 0.0f;
        }
        if (++s->pos == VST3_FRAMES) {
            uint64_t number = ++s->serial;
            if (s->no_worker || atomic_load_explicit(&s->failed, memory_order_acquire)) {
                s->reset = true;
            } else {
                uint32_t flags = (count ? 1u : 0u) | (s->reset ? 2u : 0u);
                s->reset = false;
                pthread_mutex_lock(&s->mu);
                if (s->in_count < VST3_DEPTH) {
                    unsigned tail = (s->in_head + s->in_count) % VST3_DEPTH;
                    s->in_q[tail].number = number;
                    s->in_q[tail].flags = flags;
                    memcpy(s->in_q[tail].main, s->staging_main, sizeof s->staging_main);
                    if (count) memcpy(s->in_q[tail].side, s->staging_side, sizeof s->staging_side);
                    ++s->in_count;
                    pthread_cond_signal(&s->cv);
                } else {
                    s->reset = true;
                }
                pthread_mutex_unlock(&s->mu);
            }
            s->pos = 0;
            if (s->buffered < VST3_DELAY) ++s->buffered;
        }
    }
    if (s->cap_wait) return cap_grace ? 1 : 0;
    return (!s->no_worker &&
            !atomic_load_explicit(&s->failed, memory_order_acquire) &&
            !atomic_load_explicit(&s->bypassed, memory_order_acquire)) ? 1 : 0;
}

void iso_vst3_audio_close(uint32_t bus) {
    pthread_mutex_lock(&vst3_audio_mu);
    for (unsigned j = 0; j < VST3_BUSES; ++j) {
        if (bus < VST3_BUSES && bus != j) continue;
        vst3_demand[j] = 0xffffu;
        for (unsigned i = 0; i < VST3_MAX_HOSTS; ++i) {
            vst3_pending_silent[j][i] = VST_SILENT_NONE;
            vst3_pending_reopen[j][i] = false;
            vst3_reserved[j][i] = false;
            vst3_cap_since[j][i] = 0;
            vst3_spec_clear(&vst3_specs[j][i]);
            if (vst3_mixers[j][i]) {
                vst3_audio_retire_locked(vst3_mixers[j][i]);
                vst3_mixers[j][i] = NULL;
            }
        }
    }
    vst3_audio_reap_finished();
    pthread_mutex_unlock(&vst3_audio_mu);
}

void iso_vst3_audio_wait(void) {
    iso_vst3_audio_close(VST3_BUSES);
    for (;;) {
        pthread_mutex_lock(&vst3_audio_mu);
        Vst3AudioStream *cur = vst3_retired_head;
        if (cur) vst3_retired_head = cur->next_retired;
        pthread_mutex_unlock(&vst3_audio_mu);
        if (!cur) break;
        if (!cur->no_worker) pthread_join(cur->thread, NULL);
        vst3_audio_free_stream(cur);
    }
}

// ---------------------------------------------------------------------------
// VST2 bounded audio workers (4 slots, queue depth 3, 960-frame delay line,
// pinned O_PATH|O_NOFOLLOW sibling, /proc/self/fd exec, strict |s| <= 16 check)
// ---------------------------------------------------------------------------

static pid_t spawn_vst2(const char *prog, const char *digest, const char *effect, int *sock_fd) {
    struct stat own, meta;
    if (stat("/proc/self/exe", &own) != 0) return -1;
    int exe_fd = open(prog, O_PATH | O_NOFOLLOW | O_CLOEXEC);
    if (exe_fd < 0) return -1;
    if (fstat(exe_fd, &meta) != 0 || !S_ISREG(meta.st_mode) ||
        meta.st_uid != own.st_uid || (meta.st_mode & 06022) != 0) {
        close(exe_fd);
        return -1;
    }

    int pair[2];
    if (socketpair(AF_UNIX, SOCK_DGRAM | SOCK_CLOEXEC, 0, pair) != 0) {
        close(exe_fd);
        return -1;
    }
    char pid_str[32];
    int pn = snprintf(pid_str, sizeof pid_str, "%ld", (long)getpid());
    if (pn <= 0 || (size_t)pn >= sizeof pid_str) {
        close(pair[0]);
        close(pair[1]);
        close(exe_fd);
        return -1;
    }

    char *argv[] = { "/proc/self/fd/3", pid_str, (char *)digest, (char *)effect, NULL };
    char *envp[] = { NULL };

    pid_t pid = fork();
    if (pid < 0) {
        close(pair[0]);
        close(pair[1]);
        close(exe_fd);
        return -1;
    }
    if (pid == 0) {
        reset_normal_sched();
        (void)setpgid(0, 0);
        if (chdir("/") != 0) _exit(127);
        int pinned = fcntl(exe_fd, F_DUPFD_CLOEXEC, 4);
        if (pinned < 0) _exit(127);
        if (pair[1] == STDIN_FILENO) {
            if (fcntl(STDIN_FILENO, F_SETFD, 0) != 0) _exit(127);
        } else if (dup2(pair[1], STDIN_FILENO) < 0) {
            _exit(127);
        }
        int devnull = open("/dev/null", O_RDWR | O_CLOEXEC);
        if (devnull < 0 || dup2(devnull, STDOUT_FILENO) < 0 || dup2(devnull, STDERR_FILENO) < 0) _exit(127);
        if (dup2(pinned, 3) < 0 || fcntl(3, F_SETFD, FD_CLOEXEC) != 0) _exit(127);
        close_from(4);
        execve("/proc/self/fd/3", argv, envp);
        _exit(127);
    }
    close(pair[1]);
    close(exe_fd);
    *sock_fd = pair[0];
    return pid;
}

static bool dgram_send_ms(int fd, const uint8_t *buf, size_t len, uint32_t timeout_ms) {
    uint64_t deadline = mono_ns() + (uint64_t)timeout_ms * UINT64_C(1000000);
    for (;;) {
        uint64_t now = mono_ns();
        if (now >= deadline) return false;
        uint64_t left = (deadline - now + 999999) / 1000000;
        struct pollfd p = { .fd = fd, .events = POLLOUT };
        int rc = poll(&p, 1, left > (uint64_t)INT_MAX ? INT_MAX : (int)left);
        if (rc < 0 && errno == EINTR) continue;
        if (rc <= 0) return false;
        ssize_t n = send(fd, buf, len, MSG_NOSIGNAL | MSG_DONTWAIT);
        if (n < 0 && (errno == EINTR || errno == EAGAIN || errno == EWOULDBLOCK)) continue;
        return n == (ssize_t)len;
    }
}

static ssize_t dgram_recv_ms(int fd, uint8_t *buf, size_t cap, uint32_t timeout_ms) {
    uint64_t deadline = mono_ns() + (uint64_t)timeout_ms * UINT64_C(1000000);
    for (;;) {
        uint64_t now = mono_ns();
        if (now >= deadline) return -1;
        uint64_t left = (deadline - now + 999999) / 1000000;
        struct pollfd p = { .fd = fd, .events = POLLIN };
        int rc = poll(&p, 1, left > (uint64_t)INT_MAX ? INT_MAX : (int)left);
        if (rc < 0 && errno == EINTR) continue;
        if (rc <= 0) return -1;
        ssize_t n = recv(fd, buf, cap, MSG_DONTWAIT);
        if (n < 0 && (errno == EINTR || errno == EAGAIN || errno == EWOULDBLOCK)) continue;
        return n;
    }
}

typedef struct {
    uint64_t number;
    float samples[VST2_SAMPLES];
} Vst2Block;

typedef struct {
    bool valid;
    char exe[PATH_MAX];
    char digest[65];
    char effect[PATH_MAX];
} Vst2LaunchSpec;

typedef struct Vst2Stream {
    bool no_worker;
    bool retry_start;
    uint32_t id;
    char exe[PATH_MAX];
    char digest[65];
    char effect[PATH_MAX];

    pthread_mutex_t mu;
    pthread_cond_t cv;
    pthread_cond_t out_cv;
    Vst2Block in_q[VST2_QUEUE];
    unsigned in_head, in_count;
    Vst2Block out_q[VST2_QUEUE];
    unsigned out_head, out_count;

    _Atomic bool ready, failed, retired, done, idle_rearm;
    pthread_t thread;

    // Media-thread-only 960-frame dry/wet delay line.
    float delay[2][VST2_SAMPLES];
    bool has_early;
    Vst2Block early;
    bool started;
    bool wait_armed;
    uint8_t silent_mode;
    bool ever_wet;
    unsigned missed_score;
    uint64_t epoch, next, number, last_used_ns;
    unsigned offset;

    struct Vst2Stream *next_retired;
} Vst2Stream;

static pthread_mutex_t vst2_mu = PTHREAD_MUTEX_INITIALIZER;
static Vst2Stream *vst2_slots[VST2_MAX_SLOTS];
static Vst2LaunchSpec vst2_specs[VST2_MAX_SLOTS];
static uint8_t vst2_pending_silent[VST2_MAX_SLOTS];
static bool vst2_pending_reopen[VST2_MAX_SLOTS];
static bool vst2_reserved[VST2_MAX_SLOTS];
static uint64_t vst2_cap_since[VST2_MAX_SLOTS];
static uint32_t vst2_demand = 0xffffu;
static Vst2Stream *vst2_retired_head;
static _Atomic unsigned vst2_workers;

static void vst2_clear_pending_silent(uint32_t id) {
    if (id >= VST2_MAX_SLOTS) return;
    pthread_mutex_lock(&vst2_mu);
    if (!vst2_slots[id]) {
        vst2_pending_silent[id] = VST_SILENT_NONE;
        vst2_pending_reopen[id] = false;
        vst2_reserved[id] = false;
    }
    pthread_mutex_unlock(&vst2_mu);
}

static void vst2_free_stream(Vst2Stream *s) {
    if (!s->no_worker) {
        pthread_cond_destroy(&s->out_cv);
        pthread_cond_destroy(&s->cv);
        pthread_mutex_destroy(&s->mu);
    }
    free(s);
}

static void vst2_reap_finished(void) {
    Vst2Stream **pp = &vst2_retired_head;
    while (*pp) {
        Vst2Stream *cur = *pp;
        if (cur->no_worker || atomic_load_explicit(&cur->done, memory_order_acquire)) {
            *pp = cur->next_retired;
            if (!cur->no_worker) pthread_join(cur->thread, NULL);
            vst2_free_stream(cur);
        } else {
            pp = &cur->next_retired;
        }
    }
}

static void *vst2_worker_main(void *arg) {
    reset_normal_sched();
    Vst2Stream *s = (Vst2Stream *)arg;
    uint8_t packet[VST2_PACKET + 1];
    uint8_t hello[32];

    while (!atomic_load_explicit(&s->retired, memory_order_acquire) &&
           !atomic_load_explicit(&s->failed, memory_order_acquire)) {
        Vst2Block blk;
        bool have = false;
        pthread_mutex_lock(&s->mu);
        while (s->in_count == 0 && !atomic_load_explicit(&s->retired, memory_order_acquire) &&
               !atomic_load_explicit(&s->failed, memory_order_acquire)) {
            pthread_cond_wait(&s->cv, &s->mu);
        }
        if (s->in_count > 0 && !atomic_load_explicit(&s->retired, memory_order_acquire) &&
            !atomic_load_explicit(&s->failed, memory_order_acquire)) {
            blk = s->in_q[s->in_head];
            s->in_head = (s->in_head + 1) % VST2_QUEUE;
            --s->in_count;
            have = true;
        }
        pthread_mutex_unlock(&s->mu);
        if (!have) break;

        int fd = -1;
        pid_t pid = -1;
        bool started_ok = false;
        unsigned max_attempts = s->retry_start ? 7u : 1u;
        uint64_t retry_until = mono_ns() + VST_RETRY_WINDOW_NS;
        for (unsigned attempt = 0; attempt < max_attempts; ++attempt) {
            if (atomic_load_explicit(&s->retired, memory_order_acquire) ||
                atomic_load_explicit(&s->failed, memory_order_acquire)) break;
            if (attempt > 0) {
                struct timespec ts;
                mono_deadline_ts(&ts, VST_START_BACKOFF_MS[attempt - 1]);
                pthread_mutex_lock(&s->mu);
                while (!atomic_load_explicit(&s->retired, memory_order_acquire) &&
                       !atomic_load_explicit(&s->failed, memory_order_acquire)) {
                    if (pthread_cond_timedwait(&s->cv, &s->mu, &ts) != 0) break;
                }
                pthread_mutex_unlock(&s->mu);
                if (atomic_load_explicit(&s->retired, memory_order_acquire) ||
                    atomic_load_explicit(&s->failed, memory_order_acquire)) break;
            }
            bool last_try = attempt > 0 && mono_ns() >= retry_until;
            fd = -1;
            pid = spawn_vst2(s->exe, s->digest, s->effect, &fd);
            if (pid > 0 && fd >= 0) {
                ssize_t hlen = dgram_recv_ms(fd, hello, sizeof hello, VST2_GREET_MS);
                if (hlen == 14 && memcmp(hello, "ISOCAST-VST2/1", 14) == 0) {
                    started_ok = true;
                    break;
                }
            }
            if (fd >= 0) { close(fd); fd = -1; }
            if (pid > 0) { reap_pid(pid, 0); pid = -1; }
            if (last_try) break;
        }
        if (!started_ok) {
            if (!atomic_load_explicit(&s->retired, memory_order_acquire)) {
                atomic_store_explicit(&s->failed, true, memory_order_release);
            }
            pthread_mutex_lock(&s->mu);
            pthread_cond_broadcast(&s->out_cv);
            pthread_mutex_unlock(&s->mu);
            break;
        }
        atomic_store_explicit(&s->ready, true, memory_order_release);

        pthread_mutex_lock(&s->mu);
        while (s->in_count > 0) {
            blk = s->in_q[s->in_head];
            s->in_head = (s->in_head + 1) % VST2_QUEUE;
            --s->in_count;
        }
        pthread_mutex_unlock(&s->mu);

        unsigned slow_score = 0;
        bool ok = true;
        bool idle = false;
        while (ok && !atomic_load_explicit(&s->retired, memory_order_acquire) &&
               !atomic_load_explicit(&s->failed, memory_order_acquire)) {
            memcpy(packet, &blk.number, 8);
            memcpy(packet + 8, blk.samples, VST2_SAMPLES * sizeof(float));
            uint64_t started = mono_ns();
            bool sent = dgram_send_ms(fd, packet, VST2_PACKET, VST2_IO_MS);
            ssize_t got = sent ? dgram_recv_ms(fd, packet, sizeof packet, VST2_IO_MS) : -1;
            uint64_t elapsed = mono_ns() - started;
            uint64_t rep_num = 0;
            if (got == VST2_PACKET) memcpy(&rep_num, packet, 8);
            if (!sent || got != VST2_PACKET || rep_num != blk.number) {
                ok = false;
                break;
            }
            memcpy(blk.samples, packet + 8, VST2_SAMPLES * sizeof(float));
            for (unsigned i = 0; i < VST2_SAMPLES; ++i) {
                float x = blk.samples[i];
                if (!isfinite(x) || fabsf(x) > VST2_MAX_SAMPLE) {
                    ok = false;
                    break;
                }
            }
            if (!ok) break;
            if (elapsed >= SLOW_BLOCK_NS) {
                slow_score += 2;
                if (slow_score >= VST2_MAX_SLOW * 2) {
                    ok = false;
                    break;
                }
            } else if (slow_score > 0) {
                --slow_score;
            }
            pthread_mutex_lock(&s->mu);
            if (s->out_count < VST2_QUEUE) {
                unsigned tail = (s->out_head + s->out_count) % VST2_QUEUE;
                s->out_q[tail] = blk;
                ++s->out_count;
                pthread_cond_signal(&s->out_cv);
            }
            struct timespec ts;
            mono_deadline_ts(&ts, (uint64_t)VST2_IDLE_SEC * 1000u);
            while (s->in_count == 0 && !atomic_load_explicit(&s->retired, memory_order_acquire) &&
                   !atomic_load_explicit(&s->failed, memory_order_acquire)) {
                int rc = pthread_cond_timedwait(&s->cv, &s->mu, &ts);
                if (rc == ETIMEDOUT && s->in_count == 0) {
                    idle = true;
                    break;
                }
            }
            if (!idle && s->in_count > 0 && !atomic_load_explicit(&s->retired, memory_order_acquire) &&
                !atomic_load_explicit(&s->failed, memory_order_acquire)) {
                blk = s->in_q[s->in_head];
                s->in_head = (s->in_head + 1) % VST2_QUEUE;
                --s->in_count;
            } else {
                if (idle) {
                    // Drop replies from the closing child and ask the media thread to
                    // hold once-wet output silent until the relaunched child replies.
                    s->out_head = 0;
                    s->out_count = 0;
                    atomic_store_explicit(&s->idle_rearm, true, memory_order_release);
                    atomic_store_explicit(&s->ready, false, memory_order_release);
                }
                pthread_mutex_unlock(&s->mu);
                break;
            }
            pthread_mutex_unlock(&s->mu);
        }

        atomic_store_explicit(&s->ready, false, memory_order_release);
        close(fd);
        reap_pid(pid, 0);
        if (!ok) {
            if (!atomic_load_explicit(&s->retired, memory_order_acquire)) {
                atomic_store_explicit(&s->failed, true, memory_order_release);
            }
            pthread_mutex_lock(&s->mu);
            pthread_cond_broadcast(&s->out_cv);
            pthread_mutex_unlock(&s->mu);
            break;
        }
        if (!idle) break;
    }

    atomic_fetch_sub_explicit(&vst2_workers, 1, memory_order_acq_rel);
    atomic_store_explicit(&s->done, true, memory_order_release);
    return NULL;
}

static void vst2_retire_locked(Vst2Stream *s) {
    if (!s) return;
    if (!s->no_worker) {
        atomic_store_explicit(&s->retired, true, memory_order_release);
        pthread_mutex_lock(&s->mu);
        pthread_cond_broadcast(&s->cv);
        pthread_cond_broadcast(&s->out_cv);
        pthread_mutex_unlock(&s->mu);
    }
    s->next_retired = vst2_retired_head;
    vst2_retired_head = s;
}

static bool vst2_slot_retiring_locked(uint32_t id) {
    for (Vst2Stream *cur = vst2_retired_head; cur; cur = cur->next_retired) {
        if (!cur->no_worker && cur->id == id &&
            !atomic_load_explicit(&cur->done, memory_order_acquire)) {
            return true;
        }
    }
    return false;
}

static bool vst2_is_admitted(const Vst2Stream *s) {
    return s && !s->no_worker &&
           !atomic_load_explicit(&s->done, memory_order_acquire) &&
           !atomic_load_explicit(&s->failed, memory_order_acquire);
}

static unsigned vst2_reserved_count_locked(void) {
    unsigned n = 0;
    for (uint32_t i = 0; i < VST2_MAX_SLOTS; ++i) {
        if (vst2_reserved[i]) ++n;
    }
    return n;
}

static bool vst2_at_cap_locked(uint32_t id) {
    unsigned w = atomic_load_explicit(&vst2_workers, memory_order_acquire);
    if (w >= VST2_WORKERS) return true;
    if (vst2_reserved[id]) return false;
    return w + vst2_reserved_count_locked() >= VST2_WORKERS;
}

static void vst2_retire_slot_locked(uint32_t id, bool hard, bool known_wet) {
    Vst2Stream *s = vst2_slots[id];
    uint8_t cur = vst_max_mode(vst2_pending_silent[id], s ? s->silent_mode : VST_SILENT_NONE);
    uint8_t next = VST_SILENT_NONE;
    if (hard || cur == VST_SILENT_HARD) {
        next = VST_SILENT_HARD;
    } else if (known_wet || cur == VST_SILENT_SOFT || (s && s->ever_wet)) {
        next = VST_SILENT_SOFT;
    }
    bool demanded = (vst2_demand & (1u << id)) != 0;
    bool keep_res = demanded && (vst2_reserved[id] || vst2_is_admitted(s));
    if (s) {
        vst2_retire_locked(s);
        vst2_slots[id] = NULL;
    }
    vst2_pending_silent[id] = next;
    vst2_pending_reopen[id] = (next != VST_SILENT_NONE);
    vst2_reserved[id] = keep_res;
    vst2_cap_since[id] = 0;
}

static bool vst2_evict_idle_locked(uint32_t skip_id) {
    uint32_t best_i = 0;
    uint64_t best_ns = UINT64_MAX;
    bool found = false;
    for (uint32_t i = 0; i < VST2_MAX_SLOTS; ++i) {
        if (i == skip_id) continue;
        if ((vst2_demand & (1u << i)) != 0) continue;
        Vst2Stream *cand = vst2_slots[i];
        if (!cand || cand->no_worker ||
            atomic_load_explicit(&cand->done, memory_order_acquire) ||
            atomic_load_explicit(&cand->retired, memory_order_acquire)) continue;
        if (!found || cand->last_used_ns < best_ns) {
            best_ns = cand->last_used_ns;
            best_i = i;
            found = true;
        }
    }
    if (!found) return false;
    Vst2Stream *victim = vst2_slots[best_i];
    uint8_t cur = vst_max_mode(vst2_pending_silent[best_i], victim->silent_mode);
    if (cur == VST_SILENT_HARD) {
        vst2_pending_silent[best_i] = VST_SILENT_HARD;
    } else if (cur == VST_SILENT_SOFT || victim->ever_wet) {
        vst2_pending_silent[best_i] = VST_SILENT_SOFT;
    }
    vst2_pending_reopen[best_i] = true;
    vst2_retire_locked(victim);
    vst2_slots[best_i] = NULL;
    return true;
}

static void vst2_install_failed_stub_locked(uint32_t id) {
    Vst2Stream *stub = calloc(1, sizeof *stub);
    if (!stub) return;
    stub->no_worker = true;
    stub->id = id;
    stub->silent_mode = (vst2_pending_silent[id] == VST_SILENT_HARD) ? VST_SILENT_HARD : VST_SILENT_NONE;
    vst2_pending_silent[id] = VST_SILENT_NONE;
    vst2_pending_reopen[id] = false;
    vst2_reserved[id] = false;
    atomic_store_explicit(&stub->failed, true, memory_order_release);
    atomic_store_explicit(&stub->done, true, memory_order_release);
    vst2_slots[id] = stub;
}

static Vst2Stream *vst2_spawn_from_spec_locked(uint32_t id, const Vst2LaunchSpec *sp, uint64_t now) {
    Vst2Stream *s = calloc(1, sizeof *s);
    if (!s) { vst2_reserved[id] = false; return NULL; }
    s->id = id;
    strcpy(s->exe, sp->exe);
    strcpy(s->digest, sp->digest);
    strcpy(s->effect, sp->effect);
    s->wait_armed = true;
    s->last_used_ns = now;
    s->silent_mode = vst2_pending_silent[id];
    s->retry_start = (s->silent_mode != VST_SILENT_NONE) || vst2_pending_reopen[id];
    pthread_mutex_init(&s->mu, NULL);
    init_mono_cond(&s->cv);
    init_mono_cond(&s->out_cv);
    atomic_fetch_add_explicit(&vst2_workers, 1, memory_order_acq_rel);
    if (spawn_normal_thread(&s->thread, vst2_worker_main, s) != 0) {
        atomic_fetch_sub_explicit(&vst2_workers, 1, memory_order_acq_rel);
        vst2_free_stream(s);
        vst2_install_failed_stub_locked(id);
        return NULL;
    }
    vst2_pending_silent[id] = VST_SILENT_NONE;
    vst2_pending_reopen[id] = false;
    vst2_reserved[id] = false;
    vst2_cap_since[id] = 0;
    vst2_slots[id] = s;
    return s;
}

void iso_vst2_audio_fail(uint32_t id) {
    if (id >= VST2_MAX_SLOTS) return;
    pthread_mutex_lock(&vst2_mu);
    vst2_reap_finished();
    if (vst2_slots[id]) {
        if (vst2_slots[id]->silent_mode == VST_SILENT_HARD) vst2_pending_silent[id] = VST_SILENT_HARD;
        vst2_retire_locked(vst2_slots[id]);
        vst2_slots[id] = NULL;
    }
    vst2_reserved[id] = false;
    memset(&vst2_specs[id], 0, sizeof vst2_specs[id]);
    vst2_install_failed_stub_locked(id);
    pthread_mutex_unlock(&vst2_mu);
    vst3_clear_pending_silent_bus0(id);
}

bool iso_vst2_audio_open(uint32_t id, const uint8_t *exe, size_t elen, const uint8_t *digest,
                         size_t dlen, const uint8_t *effect, size_t flen) {
    if (id >= VST2_MAX_SLOTS || dlen != 64) {
        iso_vst2_audio_fail(id);
        return false;
    }
    char prog[PATH_MAX], dig[65], eff[PATH_MAX];
    if (!copy_cstr(prog, sizeof prog, exe, elen) || !copy_cstr(dig, sizeof dig, digest, dlen) ||
        !copy_cstr(eff, sizeof eff, effect, flen)) {
        iso_vst2_audio_fail(id);
        return false;
    }

    uint64_t now = mono_ns();
    pthread_mutex_lock(&vst2_mu);
    vst2_reap_finished();
    if (vst2_slots[id]) {
        vst2_pending_silent[id] = vst_max_mode(vst2_pending_silent[id], vst2_slots[id]->silent_mode);
        vst2_retire_locked(vst2_slots[id]);
        vst2_slots[id] = NULL;
    }
    strcpy(vst2_specs[id].exe, prog);
    strcpy(vst2_specs[id].digest, dig);
    strcpy(vst2_specs[id].effect, eff);
    vst2_specs[id].valid = true;
    if (vst2_slot_retiring_locked(id)) {
        pthread_mutex_unlock(&vst2_mu);
        vst3_clear_pending_silent_bus0(id);
        return true;
    }
    if (vst2_at_cap_locked(id)) {
        pthread_mutex_unlock(&vst2_mu);
        return false;
    }
    Vst2Stream *s = vst2_spawn_from_spec_locked(id, &vst2_specs[id], now);
    pthread_mutex_unlock(&vst2_mu);
    if (s) vst3_clear_pending_silent_bus0(id);
    return s != NULL;
}

void iso_vst2_audio_retire(uint32_t id) {
    if (id >= VST2_MAX_SLOTS) return;
    pthread_mutex_lock(&vst2_mu);
    vst2_reap_finished();
    vst2_retire_slot_locked(id, true, false);
    pthread_mutex_unlock(&vst2_mu);
}

void iso_vst2_audio_restart(uint32_t id, bool known_wet) {
    if (id >= VST2_MAX_SLOTS) return;
    pthread_mutex_lock(&vst2_mu);
    vst2_reap_finished();
    vst2_retire_slot_locked(id, false, known_wet);
    pthread_mutex_unlock(&vst2_mu);
}

bool iso_vst2_audio_latched(uint32_t id) {
    if (id >= VST2_MAX_SLOTS) return false;
    pthread_mutex_lock(&vst2_mu);
    bool out = vst2_pending_silent[id] == VST_SILENT_HARD ||
               (vst2_slots[id] && vst2_slots[id]->silent_mode == VST_SILENT_HARD);
    pthread_mutex_unlock(&vst2_mu);
    return out;
}

bool iso_vst2_audio_was_wet(uint32_t id) {
    if (id >= VST2_MAX_SLOTS) return false;
    pthread_mutex_lock(&vst2_mu);
    Vst2Stream *s = vst2_slots[id];
    bool out = vst2_pending_silent[id] == VST_SILENT_SOFT ||
               (s && (s->ever_wet || s->silent_mode == VST_SILENT_SOFT));
    pthread_mutex_unlock(&vst2_mu);
    return out;
}

void iso_vst2_audio_demand(uint32_t mask) {
    uint32_t m = mask & 0xffffu;
    pthread_mutex_lock(&vst2_mu);
    vst2_demand = m;
    for (unsigned i = 0; i < VST2_MAX_SLOTS; ++i) {
        if ((m & (1u << i)) == 0) vst2_reserved[i] = false;
    }
    pthread_mutex_unlock(&vst2_mu);
}

int32_t iso_vst2_audio_step(uint32_t id, uint64_t epoch, uint64_t at, float *block, size_t n) {
    if (id >= VST2_MAX_SLOTS || n != 256) return 0;
    uint64_t now = mono_ns();
    bool spawned_from_spec = false;
    pthread_mutex_lock(&vst2_mu);
    if (vst2_retired_head) vst2_reap_finished();
    Vst2Stream *s = vst2_slots[id];
    if (s && !s->no_worker && s->started && epoch != s->epoch) {
        // Privacy boundary: retire the old VST2 helper process off the media
        // thread and spawn a fresh instance once it exits; stay silent until wet.
        vst2_retire_slot_locked(id, true, false);
        s = NULL;
        vst2_reap_finished();
    }
    if (!s) {
        uint8_t pm = vst2_pending_silent[id];
        if (vst2_slot_retiring_locked(id)) {
            pthread_mutex_unlock(&vst2_mu);
            vst_fill_unready(block, n, pm != VST_SILENT_NONE);
            return 1;
        }
        if (vst2_at_cap_locked(id)) {
            bool draining = vst2_retired_head != NULL;
            if (!draining && vst2_evict_idle_locked(id)) draining = true;
            if (vst2_cap_since[id] == 0) vst2_cap_since[id] = now;
            bool grace = draining || (now - vst2_cap_since[id] < VST_CAP_GRACE_NS);
            bool released = false;
            if (pm == VST_SILENT_SOFT && !grace) {
                vst2_pending_silent[id] = VST_SILENT_NONE;
                vst2_reserved[id] = false;
                pm = VST_SILENT_NONE;
                released = true;
            }
            pthread_mutex_unlock(&vst2_mu);
            if (released) vst3_clear_pending_silent_bus0(id);
            vst_fill_unready(block, n, pm != VST_SILENT_NONE);
            return grace ? 1 : 0;
        }
        vst2_cap_since[id] = 0;
        if (!vst2_specs[id].valid) {
            pthread_mutex_unlock(&vst2_mu);
            return pm != VST_SILENT_NONE ? -2 : -1;
        }
        s = vst2_spawn_from_spec_locked(id, &vst2_specs[id], now);
        spawned_from_spec = (s != NULL);
        if (!s) {
            bool released = false;
            if (pm == VST_SILENT_SOFT) {
                vst2_pending_silent[id] = VST_SILENT_NONE;
                released = true;
            }
            pthread_mutex_unlock(&vst2_mu);
            if (released) vst3_clear_pending_silent_bus0(id);
            vst_fill_unready(block, n, pm == VST_SILENT_HARD);
            return 0;
        }
    }
    s->last_used_ns = now;
    pthread_mutex_unlock(&vst2_mu);
    if (spawned_from_spec) vst3_clear_pending_silent_bus0(id);

    if (s->no_worker) {
        vst_fill_unready(block, n, s->silent_mode == VST_SILENT_HARD);
        return 0;
    }

    if (!s->started) {
        s->started = true;
        s->epoch = epoch;
        s->next = at;
    } else if (at != s->next) {
        memset(s->delay, 0, sizeof s->delay);
        s->has_early = false;
        s->number += 3;
        s->offset = 0;
    }
    s->next = at + 128;

    if (atomic_exchange_explicit(&s->idle_rearm, false, memory_order_acq_rel) && s->ever_wet) {
        if (s->silent_mode == VST_SILENT_NONE) s->silent_mode = VST_SILENT_SOFT;
        s->has_early = false;
    }
    if (s->silent_mode != VST_SILENT_NONE && atomic_load_explicit(&s->failed, memory_order_acquire)) {
        if (s->silent_mode == VST_SILENT_HARD) {
            memset(block, 0, n * sizeof(float));
            return 0;
        }
        s->silent_mode = VST_SILENT_NONE;
    }

    for (unsigned j = 0; j < 128; ++j) {
        unsigned slot = (unsigned)(s->number % 2);
        if (s->offset == 0 && s->number >= 2) {
            uint64_t due = s->number - 2;
            bool got_wet = false;
            bool did_wait = false;
            for (unsigned tries = 0; tries <= VST2_QUEUE + 2; ++tries) {
                Vst2Block resp;
                bool have = false;
                if (s->has_early) {
                    resp = s->early;
                    s->has_early = false;
                    have = true;
                } else {
                    pthread_mutex_lock(&s->mu);
                    if (s->out_count == 0 && !did_wait && s->wait_armed &&
                        atomic_load_explicit(&s->ready, memory_order_acquire) &&
                        !atomic_load_explicit(&s->failed, memory_order_acquire) &&
                        !atomic_load_explicit(&s->retired, memory_order_acquire)) {
                        uint64_t t0 = mono_ns();
                        uint64_t avail = media_wait_budget_ns(t0);
                        if (avail > 0) {
                            did_wait = true;
                            struct timespec ts;
                            mono_deadline_ts_ns(&ts, avail);
                            bool timed_out = false;
                            while (s->out_count == 0 &&
                                   !atomic_load_explicit(&s->failed, memory_order_acquire) &&
                                   !atomic_load_explicit(&s->retired, memory_order_acquire)) {
                                if (pthread_cond_timedwait(&s->out_cv, &s->mu, &ts) == ETIMEDOUT) {
                                    timed_out = true;
                                    break;
                                }
                            }
                            uint64_t t1 = mono_ns();
                            media_wait_spent(t1, t1 > t0 ? t1 - t0 : 0);
                            if (timed_out && s->out_count == 0) s->wait_armed = false;
                        }
                    }
                    if (s->out_count > 0) {
                        resp = s->out_q[s->out_head];
                        s->out_head = (s->out_head + 1) % VST2_QUEUE;
                        --s->out_count;
                        have = true;
                    }
                    pthread_mutex_unlock(&s->mu);
                }
                if (!have) break;
                if (resp.number == due) {
                    memcpy(s->delay[slot], resp.samples, sizeof s->delay[slot]);
                    got_wet = true;
                    break;
                }
                if (resp.number > due) {
                    s->early = resp;
                    s->has_early = true;
                    break;
                }
            }
            if (got_wet) {
                s->ever_wet = true;
                s->silent_mode = VST_SILENT_NONE;
                if (!did_wait) s->wait_armed = true;
                if (s->missed_score > 0) --s->missed_score;
            } else if (s->ever_wet &&
                       !atomic_load_explicit(&s->ready, memory_order_acquire) &&
                       !atomic_load_explicit(&s->failed, memory_order_acquire)) {
                if (s->silent_mode == VST_SILENT_NONE) s->silent_mode = VST_SILENT_SOFT;
            } else if (atomic_load_explicit(&s->ready, memory_order_acquire) &&
                       !atomic_load_explicit(&s->failed, memory_order_acquire) &&
                       !atomic_load_explicit(&s->retired, memory_order_acquire)) {
                s->missed_score += 2;
                if (s->missed_score >= VST2_MAX_SLOW * 2) {
                    atomic_store_explicit(&s->failed, true, memory_order_release);
                    pthread_mutex_lock(&s->mu);
                    pthread_cond_broadcast(&s->cv);
                    pthread_mutex_unlock(&s->mu);
                }
            }
        }
        unsigned p = s->offset * 2;
        float in_l = safe_pcm(block[j]);
        float in_r = safe_pcm(block[128 + j]);
        if (s->silent_mode != VST_SILENT_NONE) {
            block[j] = 0.0f;
            block[128 + j] = 0.0f;
        } else {
            block[j] = safe_pcm(s->delay[slot][p]);
            block[128 + j] = safe_pcm(s->delay[slot][p + 1]);
        }
        s->delay[slot][p] = in_l;
        s->delay[slot][p + 1] = in_r;
        if (++s->offset == VST2_FRAMES) {
            if (!atomic_load_explicit(&s->failed, memory_order_acquire)) {
                pthread_mutex_lock(&s->mu);
                if (s->in_count == VST2_QUEUE && !atomic_load_explicit(&s->ready, memory_order_acquire)) {
                    s->in_head = (s->in_head + 1) % VST2_QUEUE;
                    --s->in_count;
                }
                if (s->in_count < VST2_QUEUE) {
                    unsigned tail = (s->in_head + s->in_count) % VST2_QUEUE;
                    s->in_q[tail].number = s->number;
                    memcpy(s->in_q[tail].samples, s->delay[slot], sizeof s->delay[slot]);
                    ++s->in_count;
                    pthread_cond_signal(&s->cv);
                }
                pthread_mutex_unlock(&s->mu);
            }
            ++s->number;
            s->offset = 0;
        }
    }
    return atomic_load_explicit(&s->failed, memory_order_acquire) ? 0 : 1;
}

void iso_vst2_audio_close(void) {
    pthread_mutex_lock(&vst2_mu);
    vst2_demand = 0xffffu;
    for (unsigned i = 0; i < VST2_MAX_SLOTS; ++i) {
        vst2_pending_silent[i] = VST_SILENT_NONE;
        vst2_pending_reopen[i] = false;
        vst2_reserved[i] = false;
        vst2_cap_since[i] = 0;
        memset(&vst2_specs[i], 0, sizeof vst2_specs[i]);
        if (vst2_slots[i]) {
            vst2_retire_locked(vst2_slots[i]);
            vst2_slots[i] = NULL;
        }
    }
    vst2_reap_finished();
    pthread_mutex_unlock(&vst2_mu);
}

void iso_vst2_audio_wait(void) {
    iso_vst2_audio_close();
    for (;;) {
        pthread_mutex_lock(&vst2_mu);
        Vst2Stream *cur = vst2_retired_head;
        if (cur) vst2_retired_head = cur->next_retired;
        pthread_mutex_unlock(&vst2_mu);
        if (!cur) break;
        if (!cur->no_worker) pthread_join(cur->thread, NULL);
        vst2_free_stream(cur);
    }
}
