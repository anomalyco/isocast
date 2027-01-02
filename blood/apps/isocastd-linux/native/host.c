#define _GNU_SOURCE
#define VK_NO_PROTOTYPES
#include <vulkan/vulkan.h>
#include <dlfcn.h>
#include <pthread.h>
#include <dirent.h>
#include <dlfcn.h>
#include <errno.h>
#include <fcntl.h>
#include <limits.h>
#include <poll.h>
#include <pthread.h>
#include <pwd.h>
#include <signal.h>
#include <spawn.h>
#include <stdatomic.h>
#include <sys/wait.h>
#include <stdbool.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/eventfd.h>
#include <sys/random.h>
#include <sys/socket.h>
#include <sys/stat.h>
#include <sys/timerfd.h>
#include <sys/un.h>
#include <sys/utsname.h>
#include "../../isocastd-core/native/relay_spawn.h"
#include "../../isocastd-core/native/obs_probe_posix.h"
#include <time.h>
#include <unistd.h>
#include <dlfcn.h>
#include <pthread.h>
#include <spawn.h>
#include <sys/file.h>
#include <sys/resource.h>
#include <sys/wait.h>

// Raise the process soft descriptor limit toward the hard limit (capped at
// 10240, matching OPEN_MAX on macOS) before opening sockets or child helpers.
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

void iso_init_driver_env(void) {
    /* Entry thread only, before any worker threads start. On NixOS, VA-API
     * drivers live in /run/opengl-driver/lib/dri; keep any caller override. */
    const char *cur = getenv("LIBVA_DRIVERS_PATH");
    if ((!cur || !cur[0]) && access("/run/opengl-driver/lib/dri", X_OK) == 0) {
        (void)setenv("LIBVA_DRIVERS_PATH", "/run/opengl-driver/lib/dri", 1);
    }
}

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

#if __has_include("shaders.inc")
#include "shaders.inc"
#else
// Native checks may link before the offline shader build. Opening must fail.
static const uint8_t layer_vert[1], layer_frag[1], pack_comp[1];
#endif

static const struct { const char *name; const uint8_t *data; size_t size; } shaders[] = {
    {"layer.vert.spv", layer_vert, sizeof layer_vert},
    {"layer.frag.spv", layer_frag, sizeof layer_frag},
    {"pack.comp.spv", pack_comp, sizeof pack_comp},
};

static bool path_copy(char *out, const char *src, size_t n) {
    if (!n || n >= PATH_MAX || memchr(src, 0, n)) return false;
    memcpy(out, src, n);
    out[n] = 0;
    return true;
}

void iso_shader_cleanup(const char *src, size_t n) {
    char path[PATH_MAX];
    if (!path_copy(path, src, n)) return;
    int dir = open(path, O_DIRECTORY | O_NOFOLLOW | O_CLOEXEC);
    if (dir < 0) return;
    for (size_t i = 0; i < sizeof shaders / sizeof *shaders; i++) unlinkat(dir, shaders[i].name, 0);
    close(dir);
    rmdir(path);
}

uint64_t embed_shader_path(const char *parent, size_t n, char *out, size_t cap) {
    static const char suffix[] = "/.shaders-XXXXXX";
    if (sizeof layer_vert < 4 || n > PATH_MAX - sizeof suffix ||
        n + sizeof suffix > cap || !path_copy(out, parent, n)) return 0;
    memcpy(out + n, suffix, sizeof suffix);
    if (!mkdtemp(out)) return 0;
    int dir = open(out, O_DIRECTORY | O_NOFOLLOW | O_CLOEXEC);
    if (dir < 0) { rmdir(out); return 0; }
    bool ok = true;
    for (size_t i = 0; ok && i < sizeof shaders / sizeof *shaders; i++) {
        int fd = openat(dir, shaders[i].name, O_WRONLY | O_CREAT | O_EXCL | O_CLOEXEC, 0600);
        if (fd < 0) { ok = false; break; }
        size_t pos = 0;
        while (pos < shaders[i].size) {
            ssize_t k = write(fd, shaders[i].data + pos, shaders[i].size - pos);
            if (k < 0 && errno == EINTR) continue;
            if (k <= 0) break;
            pos += (size_t)k;
        }
        ok = close(fd) == 0 && pos == shaders[i].size;
    }
    close(dir);
    if (!ok) { iso_shader_cleanup(out, strlen(out)); return 0; }
    return strlen(out);
}

void iso_unlink(const char *src, size_t n) {
    char path[PATH_MAX];
    if (path_copy(path, src, n)) unlink(path);
}

bool iso_publish(const char *src, size_t n, const char *dst, size_t m) {
    char a[PATH_MAX], b[PATH_MAX];
    if (!path_copy(a, src, n) || !path_copy(b, dst, m)) return false;
    // Linking a completed temporary file is atomic and never clobbers a take.
    if (link(a, b)) return false;
    unlink(a);
    return true;
}

uint64_t iso_inode(const char *src, size_t n) {
    char path[PATH_MAX];
    struct stat s;
    if (!path_copy(path, src, n) || lstat(path, &s)) return 0;
    uint64_t id = s.st_ino ^ (uint64_t)s.st_dev * UINT64_C(0x9e3779b97f4a7c15);
    return id ? id : 1;
}

uint64_t iso_wall(void) {
    struct timespec ts;
    if (clock_gettime(CLOCK_REALTIME, &ts)) return 0;
    return (uint64_t)ts.tv_sec * 1000 + ts.tv_nsec / 1000000;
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

uint64_t iso_account_home(uint8_t *out, size_t cap) {
    uid_t uid = geteuid();
    long hint = sysconf(_SC_GETPW_R_SIZE_MAX);
    size_t bcap = (hint > 0 && hint <= 65536) ? (size_t)hint : 4096;
    if (bcap < 1024) bcap = 1024;
    while (bcap <= 65536) {
        char *buf = malloc(bcap);
        if (!buf) return 0;
        struct passwd pwd;
        struct passwd *res = NULL;
        int rc = getpwuid_r(uid, &pwd, buf, bcap, &res);
        if (rc == ERANGE && bcap < 65536) {
            free(buf);
            bcap *= 2;
            if (bcap > 65536) bcap = 65536;
            continue;
        }
        uint64_t written = 0;
        if (rc == 0 && res && res->pw_dir && res->pw_dir[0] == '/') {
            char resolved[PATH_MAX];
            const char *src = realpath(res->pw_dir, resolved) ? resolved : res->pw_dir;
            size_t n = strlen(src);
            if (n > 0 && n <= cap) {
                memcpy(out, src, n);
                written = (uint64_t)n;
            }
        }
        free(buf);
        return written;
    }
    return 0;
}

void iso_random(uint8_t *dst, size_t len) {
    while (len) {
        ssize_t n = getrandom(dst, len, 0);
        if (n < 0 && errno == EINTR) continue;
        if (n > 0) { dst += n; len -= (size_t)n; continue; }
        int fd = open("/dev/urandom", O_RDONLY | O_CLOEXEC);
        if (fd < 0) abort();
        while (len) {
            n = read(fd, dst, len);
            if (n < 0 && errno == EINTR) continue;
            if (n <= 0) break;
            dst += n;
            len -= (size_t)n;
        }
        close(fd);
        if (len) abort();
        return;
    }
}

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
            ssize_t n = recv(seed, dst, cap, MSG_DONTWAIT);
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

// Both descriptors are process lifetime. Only async-signal-safe writes here.
// The local RPC wakes epoll; eventfd also interrupts an outstanding media wait.
static volatile sig_atomic_t control = -1, wakeup = -1;
static void terminate(int sig) {
    (void)sig;
    int saved = errno;
    static const char msg[] = "{\"jsonrpc\":\"2.0\",\"method\":\"shutdown\"}\n";
    const uint64_t one = 1;
    if (control >= 0) (void)write(control, msg, sizeof msg - 1);
    if (wakeup >= 0) (void)write(wakeup, &one, sizeof one);
    errno = saved;
}

bool iso_signals(const char *path, size_t len) {
    struct sockaddr_un addr = {.sun_family = AF_UNIX};
    if (!len || len >= sizeof addr.sun_path || memchr(path, 0, len)) return false;
    memcpy(addr.sun_path, path, len);
    int fd = socket(AF_UNIX, SOCK_STREAM | SOCK_CLOEXEC | SOCK_NONBLOCK, 0);
    if (fd < 0) return false;
    if (connect(fd, (struct sockaddr *)&addr, sizeof addr)) { close(fd); return false; }
    int ev = eventfd(0, EFD_CLOEXEC | EFD_NONBLOCK);
    if (ev < 0) { close(fd); return false; }
    control = fd;
    wakeup = ev;
    struct sigaction a = {.sa_handler = SIG_IGN};
    sigemptyset(&a.sa_mask);
    if (sigaction(SIGPIPE, &a, NULL)) return false;
    a.sa_handler = terminate;
    return !sigaction(SIGINT, &a, NULL) && !sigaction(SIGTERM, &a, NULL);
}

int32_t iso_timer(void) { return timerfd_create(CLOCK_MONOTONIC, TFD_CLOEXEC | TFD_NONBLOCK); }
void iso_timer_close(int32_t fd) { if (fd >= 0) close(fd); }

bool iso_wait(int32_t fd, uint64_t ticks) {
    const uint64_t hz = 141120000;
    if (fd < 0 || !ticks) return false;
    struct itimerspec at = {.it_value = {
        .tv_sec = ticks / hz, .tv_nsec = ((ticks % hz) * 1000000000 + hz - 1) / hz
    }};
    if (timerfd_settime(fd, TFD_TIMER_ABSTIME, &at, NULL)) return false;
    struct pollfd p[] = {{fd, POLLIN, 0}, {wakeup, POLLIN, 0}};
    int rc;
    do { rc = poll(p, 2, -1); } while (rc < 0 && errno == EINTR);
    if (rc <= 0) return false;
    uint64_t n;
    if (p[1].revents) { (void)read(p[1].fd, &n, sizeof n); return false; }
    return read(fd, &n, sizeof n) == sizeof n;
}

// Per-worker histogram with exact maxima, 1 us buckets up to 256 us and
// 128 buckets per octave above that. No allocator or sorting on the pacer.

enum { stages = 13, bins = 4096 };
typedef struct { uint32_t n, counts[bins]; uint64_t max, at; } Histogram;
static _Thread_local struct {
    Histogram h[stages];
    uint64_t slot;
} timings;

void iso_begin_times(void) {
    memset(&timings, 0, sizeof timings);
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

uint64_t iso_mark(void) {
    struct timespec ts;
    if (clock_gettime(CLOCK_MONOTONIC, &ts)) return 0;
    return (uint64_t)ts.tv_sec * 1000000000 + ts.tv_nsec;
}
void iso_span(uint32_t stage, uint64_t start) {
    observe(stage, (iso_mark() - start + 500) / 1000);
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

// Reading access bits and sysfs is sufficient. Never open a video device
// for discovery: even a read-only open may light its recording indicator.
uint32_t iso_os_probe(uint32_t action) {
    DIR *dir = opendir("/dev");
    if (!dir) return 0;
    uint32_t state = 0;
    unsigned total = 0, named = 0;
    bool usable = false, named_usable = false;
    struct dirent *e;
    while ((e = readdir(dir))) {
        const char *n = e->d_name;
        if (strncmp(n, "video", 5) || !n[5] || strspn(n+5, "0123456789") != strlen(n+5)) continue;
        char dev[PATH_MAX], base[PATH_MAX], path[PATH_MAX + 16];
        if (strlen(n) > 32) continue;
        snprintf(dev, sizeof dev, "/dev/%s", n);
        bool rw = access(dev, R_OK | W_OK) == 0;
        if (action == 0) {
            state = rw ? 1 : 2;
            if (rw) break;
            continue;
        }
        snprintf(base, sizeof base, "/sys/class/video4linux/%s", n);
        snprintf(path, sizeof path, "%s/max_openers", base);
        if (access(path, F_OK)) continue;
        snprintf(path, sizeof path, "%s/format", base);
        if (access(path, F_OK)) continue;
        total++;
        usable = rw;
        snprintf(path, sizeof path, "%s/name", base);
        FILE *file = fopen(path, "r");
        if (file) {
            char name[128];
            if (fgets(name, sizeof name, file)) {
                name[strcspn(name, "\r\n")] = 0;
                if (strcmp(name, "Isocast Camera") == 0) { named++; named_usable = rw; }
            }
            fclose(file);
        }
    }
    closedir(dir);
    if (action == 0) return state;
    if (named) { total = named; usable = named_usable; }
    if (total > 1) return 3;
    return !total ? 0 : usable ? 1 : 2;
}

static pthread_once_t sw_vk_once = PTHREAD_ONCE_INIT;
static bool sw_vk_cached = false;

static void probe_vk_software(void) {
    void *lib = dlopen("libvulkan.so.1", RTLD_NOW | RTLD_LOCAL);
    if (!lib) return;
    PFN_vkGetInstanceProcAddr get_proc = (PFN_vkGetInstanceProcAddr)dlsym(lib, "vkGetInstanceProcAddr");
    if (!get_proc) { dlclose(lib); return; }
    PFN_vkCreateInstance create_inst = (PFN_vkCreateInstance)get_proc(VK_NULL_HANDLE, "vkCreateInstance");
    if (!create_inst) { dlclose(lib); return; }
    VkApplicationInfo app = {
        .sType = VK_STRUCTURE_TYPE_APPLICATION_INFO,
        .pApplicationName = "isocast",
        .apiVersion = VK_API_VERSION_1_3,
    };
    VkInstanceCreateInfo ci = {
        .sType = VK_STRUCTURE_TYPE_INSTANCE_CREATE_INFO,
        .pApplicationInfo = &app,
    };
    VkInstance inst = VK_NULL_HANDLE;
    if (create_inst(&ci, NULL, &inst) != VK_SUCCESS || !inst) { dlclose(lib); return; }
    PFN_vkDestroyInstance destroy_inst = (PFN_vkDestroyInstance)get_proc(inst, "vkDestroyInstance");
    PFN_vkEnumeratePhysicalDevices enum_devs = (PFN_vkEnumeratePhysicalDevices)get_proc(inst, "vkEnumeratePhysicalDevices");
    PFN_vkGetPhysicalDeviceProperties get_props = (PFN_vkGetPhysicalDeviceProperties)get_proc(inst, "vkGetPhysicalDeviceProperties");
    PFN_vkGetPhysicalDeviceQueueFamilyProperties get_q = (PFN_vkGetPhysicalDeviceQueueFamilyProperties)get_proc(inst, "vkGetPhysicalDeviceQueueFamilyProperties");
    uint32_t count = 0;
    if (enum_devs && get_props && get_q && enum_devs(inst, &count, NULL) == VK_SUCCESS && count > 0) {
        VkPhysicalDevice *devs = calloc(count, sizeof(*devs));
        if (devs && enum_devs(inst, &count, devs) == VK_SUCCESS) {
            unsigned best = 0;
            for (uint32_t i = 0; i < count; ++i) {
                VkPhysicalDeviceProperties p;
                get_props(devs[i], &p);
                unsigned rank = p.deviceType == VK_PHYSICAL_DEVICE_TYPE_DISCRETE_GPU ? 3u :
                                p.deviceType == VK_PHYSICAL_DEVICE_TYPE_CPU ? 1u : 2u;
                if (rank <= best || p.apiVersion < VK_API_VERSION_1_3) continue;
                uint32_t qn = 0;
                get_q(devs[i], &qn, NULL);
                if (!qn) continue;
                VkQueueFamilyProperties *q = calloc(qn, sizeof(*q));
                if (!q) continue;
                get_q(devs[i], &qn, q);
                VkQueueFlags need = VK_QUEUE_GRAPHICS_BIT | VK_QUEUE_COMPUTE_BIT;
                bool ok = false;
                for (uint32_t j = 0; j < qn; ++j) {
                    if (q[j].queueCount && (q[j].queueFlags & need) == need) { ok = true; break; }
                }
                free(q);
                if (ok) best = rank;
            }
            sw_vk_cached = (best == 1u);
        }
        free(devs);
    }
    if (destroy_inst) destroy_inst(inst, NULL);
    dlclose(lib);
}

static bool linux_software_renderer(void) {
    pthread_once(&sw_vk_once, probe_vk_software);
    return sw_vk_cached;
}

static const char ISO_OH_INSTALLER[] = "/usr/bin/isocast-openh264-install";
static pthread_mutex_t g_oh_lock = PTHREAD_MUTEX_INITIALIZER;
static pid_t g_oh_pid = -1;
static int g_oh_err_fd = -1;
static uint64_t g_oh_deadline_ms = 0;
static char g_oh_err[4096];
static size_t g_oh_err_len = 0;

static uint64_t iso_mono_ms(void) {
    struct timespec ts;
    if (clock_gettime(CLOCK_MONOTONIC, &ts) != 0) return 0;
    return (uint64_t)ts.tv_sec * 1000ULL + (uint64_t)(ts.tv_nsec / 1000000L);
}

static bool iso_oh_overridden(void) {
    const char *a = getenv("ISOCAST_OPENH264");
    const char *b = getenv("BLOOD_OPENH264_PATH");
    return (a && *a) || (b && *b);
}

// Locate either the root-owned packaged downloader (/usr/bin/isocast-openh264-install)
// or a tarball install.sh beside the running engine binary (owned by the current
// user or root and not writable by group or others, in a directory not writable by group or others).
static bool iso_oh_find_installer(char *out, size_t cap, bool *tarball) {
    uid_t uid = geteuid();
    if (uid == 0) return false;
    struct stat st;
    if (lstat(ISO_OH_INSTALLER, &st) == 0 && S_ISREG(st.st_mode) &&
        st.st_uid == 0 && (st.st_mode & 0022) == 0 && (st.st_mode & 0111) != 0) {
        if (strlen(ISO_OH_INSTALLER) + 1 > cap) return false;
        memcpy(out, ISO_OH_INSTALLER, sizeof ISO_OH_INSTALLER);
        *tarball = false;
        return true;
    }
    char exe[PATH_MAX];
    ssize_t len = readlink("/proc/self/exe", exe, sizeof exe - 1);
    if (len <= 0 || (size_t)len >= sizeof exe - 1) return false;
    exe[len] = '\0';
    char *slash = strrchr(exe, '/');
    if (!slash || slash == exe) return false;
    *slash = '\0';
    struct stat dst;
    if (stat(exe, &dst) != 0 || !S_ISDIR(dst.st_mode)) return false;
    if ((dst.st_uid != uid && dst.st_uid != 0) || (dst.st_mode & 0022) != 0) return false;
    int w = snprintf(out, cap, "%s/install.sh", exe);
    if (w <= 0 || (size_t)w >= cap) return false;
    if (lstat(out, &st) != 0 || !S_ISREG(st.st_mode)) return false;
    if ((st.st_uid != uid && st.st_uid != 0) || (st.st_mode & 0022) != 0 || (st.st_mode & 0111) == 0) return false;
    *tarball = true;
    return true;
}

// Keep only printable ASCII so a split or non-UTF-8 stderr byte never causes
// Blood's UTF-8 decoder to drop the entire JSON error payload.
static void iso_sanitize_ascii(char *s, size_t len) {
    for (size_t i = 0; i < len; ++i) {
        unsigned char c = (unsigned char)s[i];
        if (c < 0x20 || c >= 0x7f) s[i] = '?';
    }
}

static bool iso_portal_installed(void) {
    const char *dbus = getenv("DBUS_SESSION_BUS_ADDRESS");
    if (!dbus || !*dbus) return false;
    if (access("/usr/libexec/xdg-desktop-portal", X_OK) != 0 &&
        access("/usr/lib/xdg-desktop-portal", X_OK) != 0) {
        return false;
    }
    DIR *d = opendir("/usr/share/xdg-desktop-portal/portals");
    if (!d) return false;
    bool has_backend = false;
    struct dirent *e;
    while ((e = readdir(d)) != NULL) {
        size_t len = strlen(e->d_name);
        if (len > 7 && strcmp(e->d_name + len - 7, ".portal") == 0) {
            has_backend = true;
            break;
        }
    }
    closedir(d);
    return has_backend;
}

static void iso_oh_drain_locked(void) {
    if (g_oh_err_fd < 0) return;
    char tmp[512];
    for (int i = 0; i < 16; ++i) {
        ssize_t r = read(g_oh_err_fd, tmp, sizeof tmp);
        if (r <= 0) break;
        size_t rn = (size_t)r;
        if (rn >= sizeof g_oh_err - 1) {
            memcpy(g_oh_err, tmp + rn - (sizeof g_oh_err - 1), sizeof g_oh_err - 1);
            g_oh_err_len = sizeof g_oh_err - 1;
        } else {
            if (g_oh_err_len + rn > sizeof g_oh_err - 1) {
                size_t drop = g_oh_err_len + rn - (sizeof g_oh_err - 1);
                memmove(g_oh_err, g_oh_err + drop, g_oh_err_len - drop);
                g_oh_err_len -= drop;
            }
            memcpy(g_oh_err + g_oh_err_len, tmp, rn);
            g_oh_err_len += rn;
        }
        g_oh_err[g_oh_err_len] = '\0';
    }
}

static void iso_oh_signal_group(pid_t pid, int sig) {
    if (kill(-pid, sig) != 0 && errno == ESRCH) (void)kill(pid, sig);
}

static void iso_oh_stop_locked(void) {
    if (g_oh_pid > 0) {
        iso_oh_signal_group(g_oh_pid, SIGTERM);
        int status = 0;
        for (int i = 0; i < 20; ++i) {
            pid_t r = waitpid(g_oh_pid, &status, WNOHANG);
            if (r == g_oh_pid || (r < 0 && errno != EINTR)) { g_oh_pid = -1; break; }
            struct timespec ts = {0, 10000000L};
            nanosleep(&ts, NULL);
        }
        if (g_oh_pid > 0) {
            iso_oh_signal_group(g_oh_pid, SIGKILL);
            while (waitpid(g_oh_pid, &status, 0) < 0 && errno == EINTR) {}
            g_oh_pid = -1;
        }
    }
    if (g_oh_err_fd >= 0) { close(g_oh_err_fd); g_oh_err_fd = -1; }
    g_oh_err_len = 0;
    g_oh_err[0] = '\0';
    g_oh_deadline_ms = 0;
}

static uint64_t iso_oh_error(uint8_t *dst, size_t cap, int code, const char *msg) {
    char esc[1024];
    size_t ep = 0;
    if (!iso_json_esc(esc, sizeof esc, &ep, msg, strlen(msg))) {
        msg = "OpenH264 installation failed";
        ep = 0;
        (void)iso_json_esc(esc, sizeof esc, &ep, msg, strlen(msg));
    }
    esc[ep] = '\0';
    int wrote = snprintf((char *)dst, cap, "{\"code\":%d,\"message\":\"%s\"}", code, esc);
    return (wrote > 0 && (size_t)wrote < cap) ? (uint64_t)wrote : 0;
}

static uint64_t iso_oh_start(uint8_t *dst, size_t cap) {
    pthread_mutex_lock(&g_oh_lock);
    if (g_oh_pid > 0) {
        pthread_mutex_unlock(&g_oh_lock);
        return iso_oh_error(dst, cap, -32001, "An OpenH264 download is already running.");
    }
    if (iso_oh_overridden()) {
        pthread_mutex_unlock(&g_oh_lock);
        return iso_oh_error(dst, cap, -32003, "OpenH264 is overridden by ISOCAST_OPENH264 or BLOOD_OPENH264_PATH.");
    }
    if (geteuid() == 0) {
        pthread_mutex_unlock(&g_oh_lock);
        return iso_oh_error(dst, cap, -32003, "Run isocast-openh264-install as your user, without sudo.");
    }
    char prog[PATH_MAX];
    bool tarball = false;
    if (!iso_oh_find_installer(prog, sizeof prog, &tarball)) {
        pthread_mutex_unlock(&g_oh_lock);
        return iso_oh_error(dst, cap, -32003, "No OpenH264 installer is installed.");
    }
    int pfd[2] = {-1, -1};
    // Keep the child's stderr write end blocking; only the daemon's read end is non-blocking.
    if (pipe2(pfd, O_CLOEXEC) != 0) {
        pthread_mutex_unlock(&g_oh_lock);
        return iso_oh_error(dst, cap, -32000, "Could not start the OpenH264 downloader.");
    }
    int fl = fcntl(pfd[0], F_GETFL, 0);
    if (fl < 0 || fcntl(pfd[0], F_SETFL, fl | O_NONBLOCK) != 0) {
        close(pfd[0]); close(pfd[1]);
        pthread_mutex_unlock(&g_oh_lock);
        return iso_oh_error(dst, cap, -32000, "Could not start the OpenH264 downloader.");
    }
    posix_spawn_file_actions_t actions;
    if (posix_spawn_file_actions_init(&actions) != 0) {
        close(pfd[0]); close(pfd[1]);
        pthread_mutex_unlock(&g_oh_lock);
        return iso_oh_error(dst, cap, -32000, "Could not start the OpenH264 downloader.");
    }
    posix_spawnattr_t attr;
    if (posix_spawnattr_init(&attr) != 0) {
        posix_spawn_file_actions_destroy(&actions);
        close(pfd[0]); close(pfd[1]);
        pthread_mutex_unlock(&g_oh_lock);
        return iso_oh_error(dst, cap, -32000, "Could not start the OpenH264 downloader.");
    }
    sigset_t empty_mask, def_sigs;
    sigemptyset(&empty_mask);
    sigfillset(&def_sigs);
    sigdelset(&def_sigs, SIGKILL);
    sigdelset(&def_sigs, SIGSTOP);
    short flags = (short)(POSIX_SPAWN_SETPGROUP | POSIX_SPAWN_SETSIGMASK | POSIX_SPAWN_SETSIGDEF);
    bool setup_ok =
        posix_spawn_file_actions_addopen(&actions, 0, "/dev/null", O_RDONLY, 0) == 0 &&
        posix_spawn_file_actions_addopen(&actions, 1, "/dev/null", O_WRONLY, 0) == 0 &&
        posix_spawn_file_actions_adddup2(&actions, pfd[1], 2) == 0 &&
        posix_spawn_file_actions_addclose(&actions, pfd[0]) == 0 &&
        posix_spawn_file_actions_addclose(&actions, pfd[1]) == 0 &&
        posix_spawnattr_setflags(&attr, flags) == 0 &&
        posix_spawnattr_setpgroup(&attr, 0) == 0 &&
        posix_spawnattr_setsigmask(&attr, &empty_mask) == 0 &&
        posix_spawnattr_setsigdefault(&attr, &def_sigs) == 0;
    if (!setup_ok) {
        posix_spawnattr_destroy(&attr);
        posix_spawn_file_actions_destroy(&actions);
        close(pfd[0]); close(pfd[1]);
        pthread_mutex_unlock(&g_oh_lock);
        return iso_oh_error(dst, cap, -32000, "Could not start the OpenH264 downloader.");
    }
    // Pass only the minimal environment the downloader needs; never leak
    // daemon secrets (such as ISOCAST_STREAM_KEY) or loader overrides.
    static const char *const keep[] = {
        "HOME", "XDG_DATA_HOME", "TMPDIR", "SSL_CERT_FILE", "SSL_CERT_DIR",
        "CURL_CA_BUNDLE", "HTTPS_PROXY", "https_proxy", "HTTP_PROXY", "http_proxy",
        "NO_PROXY", "no_proxy",
    };
    char env_buf[14][1024];
    char *envp[16];
    size_t ec = 0;
    snprintf(env_buf[ec], sizeof env_buf[ec], "PATH=/usr/bin:/bin");
    envp[ec] = env_buf[ec];
    ec++;
    for (size_t i = 0; i < sizeof keep / sizeof keep[0] && ec < 14; ++i) {
        const char *val = getenv(keep[i]);
        if (!val || !*val) continue;
        int w = snprintf(env_buf[ec], sizeof env_buf[ec], "%s=%s", keep[i], val);
        if (w > 0 && (size_t)w < sizeof env_buf[ec]) {
            envp[ec] = env_buf[ec];
            ec++;
        }
    }
    envp[ec] = NULL;
    char flag[] = "--openh264";
    char *argv[3] = { prog, tarball ? flag : NULL, NULL };
    pid_t pid = -1;
    int rc = posix_spawn(&pid, prog, &actions, &attr, argv, envp);
    posix_spawnattr_destroy(&attr);
    posix_spawn_file_actions_destroy(&actions);
    close(pfd[1]);
    if (rc != 0 || pid <= 0) {
        close(pfd[0]);
        pthread_mutex_unlock(&g_oh_lock);
        return iso_oh_error(dst, cap, -32000, "Could not launch the OpenH264 installer.");
    }
    g_oh_pid = pid;
    g_oh_err_fd = pfd[0];
    g_oh_err_len = 0;
    g_oh_err[0] = '\0';
    g_oh_deadline_ms = iso_mono_ms() + 180000ULL;
    pthread_mutex_unlock(&g_oh_lock);
    int wrote = snprintf((char *)dst, cap, "{\"pending\":true}");
    return (wrote > 0 && (size_t)wrote < cap) ? (uint64_t)wrote : 0;
}

static uint64_t iso_oh_poll(uint8_t *dst, size_t cap) {
    pthread_mutex_lock(&g_oh_lock);
    if (g_oh_pid <= 0) {
        pthread_mutex_unlock(&g_oh_lock);
        return iso_oh_error(dst, cap, -32001, "No OpenH264 download is running.");
    }
    iso_oh_drain_locked();
    int status = 0;
    pid_t r;
    do { r = waitpid(g_oh_pid, &status, WNOHANG); } while (r < 0 && errno == EINTR);
    if (r == 0) {
        if (iso_mono_ms() >= g_oh_deadline_ms) {
            iso_oh_stop_locked();
            pthread_mutex_unlock(&g_oh_lock);
            return iso_oh_error(dst, cap, -32000, "Couldn't install OpenH264: download timed out.");
        }
        pthread_mutex_unlock(&g_oh_lock);
        int wrote = snprintf((char *)dst, cap, "{\"pending\":true}");
        return (wrote > 0 && (size_t)wrote < cap) ? (uint64_t)wrote : 0;
    }
    iso_oh_drain_locked();
    g_oh_pid = -1;
    if (g_oh_err_fd >= 0) { close(g_oh_err_fd); g_oh_err_fd = -1; }
    g_oh_deadline_ms = 0;
    if (r > 0 && WIFEXITED(status) && WEXITSTATUS(status) == 0) {
        g_oh_err_len = 0;
        pthread_mutex_unlock(&g_oh_lock);
        int wrote = snprintf((char *)dst, cap, "{\"ok\":true}");
        return (wrote > 0 && (size_t)wrote < cap) ? (uint64_t)wrote : 0;
    }
    // Extract the last non-empty stderr line, matching the Rust wizard.
    char reason[512] = "Run isocast-openh264-install to retry.";
    size_t end = g_oh_err_len;
    while (end > 0 && (g_oh_err[end - 1] == '\n' || g_oh_err[end - 1] == '\r' ||
                       g_oh_err[end - 1] == ' ' || g_oh_err[end - 1] == '\t')) {
        end--;
    }
    if (end > 0) {
        size_t start = end;
        while (start > 0 && g_oh_err[start - 1] != '\n' && g_oh_err[start - 1] != '\r') start--;
        while (start < end && (g_oh_err[start] == ' ' || g_oh_err[start] == '\t')) start++;
        size_t len = end - start;
        if (len >= sizeof reason) len = sizeof reason - 1;
        if (len > 0) {
            memcpy(reason, g_oh_err + start, len);
            iso_sanitize_ascii(reason, len);
            reason[len] = '\0';
        }
    }
    g_oh_err_len = 0;
    pthread_mutex_unlock(&g_oh_lock);
    char msg[600];
    snprintf(msg, sizeof msg, "Couldn't install OpenH264: %s", reason);
    return iso_oh_error(dst, cap, -32000, msg);
}

// Lazy libdbus-1 sleep inhibitor: session ScreenSaver first, then logind fd.
// Zero compile-time header dependency and zero DT_NEEDED entries.
typedef uint32_t iso_dbus_bool_t;
typedef struct IsoDBusConn IsoDBusConn;
typedef struct IsoDBusMsg IsoDBusMsg;
typedef struct {
    const char *name;
    const char *message;
    unsigned int d1 : 1, d2 : 1, d3 : 1, d4 : 1, d5 : 1;
    void *pad;
} IsoDBusErr;

static struct {
    bool tried;
    bool ok;
    void *lib;
    void (*error_init)(IsoDBusErr *);
    void (*error_free)(IsoDBusErr *);
    IsoDBusConn *(*bus_get_private)(int, IsoDBusErr *);
    void (*conn_set_exit)(IsoDBusConn *, iso_dbus_bool_t);
    void (*conn_close)(IsoDBusConn *);
    void (*conn_unref)(IsoDBusConn *);
    void (*conn_flush)(IsoDBusConn *);
    IsoDBusMsg *(*msg_new_call)(const char *, const char *, const char *, const char *);
    void (*msg_unref)(IsoDBusMsg *);
    iso_dbus_bool_t (*msg_append_args)(IsoDBusMsg *, int, ...);
    iso_dbus_bool_t (*msg_get_args)(IsoDBusMsg *, IsoDBusErr *, int, ...);
    IsoDBusMsg *(*send_block)(IsoDBusConn *, IsoDBusMsg *, int, IsoDBusErr *);
    iso_dbus_bool_t (*send)(IsoDBusConn *, IsoDBusMsg *, uint32_t *);
    iso_dbus_bool_t (*threads_init)(void);
} iso_adb;

static IsoDBusConn *iso_awake_conn = NULL;
static uint32_t iso_awake_cookie = 0;
static bool iso_awake_has_cookie = false;
static int iso_awake_fd = -1;

static bool iso_load_awake_dbus(void) {
    if (iso_adb.tried) return iso_adb.ok;
    iso_adb.tried = true;
    iso_adb.lib = dlopen("libdbus-1.so.3", RTLD_NOW | RTLD_LOCAL);
    if (!iso_adb.lib) return false;
#define ISO_AS(field, sym) do { *(void **)(&iso_adb.field) = dlsym(iso_adb.lib, sym); if (!iso_adb.field) return false; } while (0)
    ISO_AS(error_init, "dbus_error_init");
    ISO_AS(error_free, "dbus_error_free");
    ISO_AS(bus_get_private, "dbus_bus_get_private");
    ISO_AS(conn_set_exit, "dbus_connection_set_exit_on_disconnect");
    ISO_AS(conn_close, "dbus_connection_close");
    ISO_AS(conn_unref, "dbus_connection_unref");
    ISO_AS(conn_flush, "dbus_connection_flush");
    ISO_AS(msg_new_call, "dbus_message_new_method_call");
    ISO_AS(msg_unref, "dbus_message_unref");
    ISO_AS(msg_append_args, "dbus_message_append_args");
    ISO_AS(msg_get_args, "dbus_message_get_args");
    ISO_AS(send_block, "dbus_connection_send_with_reply_and_block");
    ISO_AS(send, "dbus_connection_send");
    *(void **)(&iso_adb.threads_init) = dlsym(iso_adb.lib, "dbus_threads_init_default");
    if (iso_adb.threads_init) (void)iso_adb.threads_init();
#undef ISO_AS
    iso_adb.ok = true;
    return true;
}

static void iso_keep_awake_off_sync(void) {
    if (iso_awake_conn && iso_adb.ok) {
        if (iso_awake_has_cookie) {
            IsoDBusMsg *m = iso_adb.msg_new_call(
                "org.freedesktop.ScreenSaver", "/org/freedesktop/ScreenSaver",
                "org.freedesktop.ScreenSaver", "UnInhibit");
            if (m) {
                uint32_t c = iso_awake_cookie;
                if (iso_adb.msg_append_args(m, 'u', &c, 0)) {
                    (void)iso_adb.send(iso_awake_conn, m, NULL);
                    iso_adb.conn_flush(iso_awake_conn);
                }
                iso_adb.msg_unref(m);
            }
        }
        iso_adb.conn_close(iso_awake_conn);
        iso_adb.conn_unref(iso_awake_conn);
    }
    iso_awake_conn = NULL;
    iso_awake_cookie = 0;
    iso_awake_has_cookie = false;
    if (iso_awake_fd >= 0) {
        close(iso_awake_fd);
        iso_awake_fd = -1;
    }
}

static bool iso_keep_awake_on_sync(char *reason, size_t rcap) {
    reason[0] = '\0';
    if (iso_awake_has_cookie || iso_awake_fd >= 0) return true;
    if (!iso_load_awake_dbus()) {
        snprintf(reason, rcap, "libdbus-1.so.3 is unavailable for sleep inhibition.");
        return false;
    }
    const char *who = "Isocast";
    const char *why = "Isocast is active";
    const char *sess = getenv("DBUS_SESSION_BUS_ADDRESS");
    if (sess && sess[0]) {
        IsoDBusErr err;
        iso_adb.error_init(&err);
        IsoDBusConn *conn = iso_adb.bus_get_private(0, &err);
        if (conn) {
            iso_adb.conn_set_exit(conn, 0);
            IsoDBusMsg *m = iso_adb.msg_new_call(
                "org.freedesktop.ScreenSaver", "/org/freedesktop/ScreenSaver",
                "org.freedesktop.ScreenSaver", "Inhibit");
            if (m && iso_adb.msg_append_args(m, 's', &who, 's', &why, 0)) {
                IsoDBusMsg *rep = iso_adb.send_block(conn, m, 250, &err);
                if (rep) {
                    uint32_t cookie = 0;
                    if (iso_adb.msg_get_args(rep, &err, 'u', &cookie, 0)) {
                        iso_adb.msg_unref(rep);
                        iso_adb.msg_unref(m);
                        iso_adb.error_free(&err);
                        iso_awake_conn = conn;
                        iso_awake_cookie = cookie;
                        iso_awake_has_cookie = true;
                        return true;
                    }
                    iso_adb.msg_unref(rep);
                }
            }
            if (m) iso_adb.msg_unref(m);
            iso_adb.conn_close(conn);
            iso_adb.conn_unref(conn);
        }
        iso_adb.error_free(&err);
    }
    IsoDBusErr err;
    iso_adb.error_init(&err);
    IsoDBusConn *sys = iso_adb.bus_get_private(1, &err);
    if (sys) {
        iso_adb.conn_set_exit(sys, 0);
        const char *what = "sleep:idle";
        const char *mode = "block";
        IsoDBusMsg *m = iso_adb.msg_new_call(
            "org.freedesktop.login1", "/org/freedesktop/login1",
            "org.freedesktop.login1.Manager", "Inhibit");
        if (m && iso_adb.msg_append_args(m, 's', &what, 's', &who, 's', &why, 's', &mode, 0)) {
            IsoDBusMsg *rep = iso_adb.send_block(sys, m, 250, &err);
            if (rep) {
                int fd = -1;
                if (iso_adb.msg_get_args(rep, &err, 'h', &fd, 0) && fd >= 0) {
                    (void)fcntl(fd, F_SETFD, FD_CLOEXEC);
                    iso_awake_fd = fd;
                    iso_adb.msg_unref(rep);
                    iso_adb.msg_unref(m);
                    iso_adb.conn_close(sys);
                    iso_adb.conn_unref(sys);
                    iso_adb.error_free(&err);
                    return true;
                }
                iso_adb.msg_unref(rep);
            }
        }
        if (m) iso_adb.msg_unref(m);
        iso_adb.conn_close(sys);
        iso_adb.conn_unref(sys);
    }
    if (err.message && err.message[0]) {
        snprintf(reason, rcap, "D-Bus sleep inhibitor unavailable: %s", err.message);
    } else {
        snprintf(reason, rcap, "No desktop ScreenSaver or logind sleep inhibitor is available.");
    }
    iso_adb.error_free(&err);
    return false;
}

// Run D-Bus inhibit/uninhibit on a dedicated background thread so a wedged
// session or system bus can never stall the reactor thread beyond 15 ms.
static pthread_mutex_t iso_aw_mu = PTHREAD_MUTEX_INITIALIZER;
static pthread_cond_t iso_aw_cv = PTHREAD_COND_INITIALIZER;
static bool iso_aw_started = false;
static bool iso_aw_want = false;
static bool iso_aw_active = false;
static uint64_t iso_aw_gen = 0;
static uint64_t iso_aw_done = 0;
static char iso_aw_reason[256] = {0};

static void *iso_awake_worker(void *arg) {
    (void)arg;
    pthread_mutex_lock(&iso_aw_mu);
    for (;;) {
        while (iso_aw_done == iso_aw_gen) {
            pthread_cond_wait(&iso_aw_cv, &iso_aw_mu);
        }
        uint64_t target = iso_aw_gen;
        bool want = iso_aw_want;
        pthread_mutex_unlock(&iso_aw_mu);

        char reason[256] = {0};
        bool ok = false;
        if (want) {
            ok = iso_keep_awake_on_sync(reason, sizeof reason);
        } else {
            iso_keep_awake_off_sync();
        }

        pthread_mutex_lock(&iso_aw_mu);
        iso_aw_active = ok;
        snprintf(iso_aw_reason, sizeof iso_aw_reason, "%s", reason);
        iso_aw_done = target;
        pthread_cond_broadcast(&iso_aw_cv);
    }
    return NULL;
}

static uint64_t iso_awake_format(uint8_t *dst, size_t cap, bool active, bool pending, const char *reason) {
    char esc[512] = {0};
    size_t ep = 0;
    if (!iso_json_esc(esc, sizeof esc, &ep, reason, strlen(reason))) esc[0] = '\0';
    int wrote = snprintf((char *)dst, cap,
                         "{\"active\":%s,\"pending\":%s,\"reason\":\"%s\"}",
                         active ? "true" : "false", pending ? "true" : "false", esc);
    return (wrote > 0 && (size_t)wrote < cap) ? (uint64_t)wrote : 0;
}

static uint64_t iso_awake_request(bool set, bool want, uint8_t *dst, size_t cap) {
    pthread_mutex_lock(&iso_aw_mu);
    if (set) {
        if (!want && !iso_aw_started && !iso_aw_active) {
            pthread_mutex_unlock(&iso_aw_mu);
            return iso_awake_format(dst, cap, false, false, "");
        }
        iso_aw_want = want;
        iso_aw_gen += 1;
        if (!iso_aw_started) {
            pthread_t th;
            pthread_attr_t attr;
            pthread_attr_init(&attr);
            pthread_attr_setdetachstate(&attr, PTHREAD_CREATE_DETACHED);
            if (pthread_create(&th, &attr, iso_awake_worker, NULL) == 0) {
                iso_aw_started = true;
            } else {
                iso_aw_done = iso_aw_gen;
                snprintf(iso_aw_reason, sizeof iso_aw_reason, "Could not start sleep inhibitor thread.");
            }
            pthread_attr_destroy(&attr);
        }
        uint64_t target = iso_aw_gen;
        pthread_cond_broadcast(&iso_aw_cv);
        if (iso_aw_started && iso_aw_done < target) {
            struct timespec ts;
            if (clock_gettime(CLOCK_MONOTONIC, &ts) == 0) {
                ts.tv_nsec += 15000000L;
                if (ts.tv_nsec >= 1000000000L) { ts.tv_sec += 1; ts.tv_nsec -= 1000000000L; }
                while (iso_aw_done < target) {
                    if (pthread_cond_clockwait(&iso_aw_cv, &iso_aw_mu, CLOCK_MONOTONIC, &ts) != 0) break;
                }
            }
        }
    }
    bool active = iso_aw_active;
    bool pending = iso_aw_done != iso_aw_gen;
    char reason[256];
    snprintf(reason, sizeof reason, "%s", iso_aw_reason);
    pthread_mutex_unlock(&iso_aw_mu);
    return iso_awake_format(dst, cap, active, pending, reason);
}

static bool iso_on_battery(void) {
    DIR *d = opendir("/sys/class/power_supply");
    if (!d) return false;
    bool discharging = false;
    struct dirent *ent;
    while ((ent = readdir(d)) != NULL) {
        if (ent->d_name[0] == '.') continue;
        char path[512];
        char buf[64];
        int pn = snprintf(path, sizeof path, "/sys/class/power_supply/%s/type", ent->d_name);
        if (pn <= 0 || (size_t)pn >= sizeof path) continue;
        FILE *f = fopen(path, "r");
        if (!f) continue;
        bool is_bat = fgets(buf, sizeof buf, f) && strncmp(buf, "Battery", 7) == 0;
        fclose(f);
        if (!is_bat) continue;
        // Ignore peripheral batteries (wireless mice, keyboards, headsets).
        pn = snprintf(path, sizeof path, "/sys/class/power_supply/%s/scope", ent->d_name);
        if (pn > 0 && (size_t)pn < sizeof path) {
            f = fopen(path, "r");
            if (f) {
                bool is_dev = fgets(buf, sizeof buf, f) && strncmp(buf, "Device", 6) == 0;
                fclose(f);
                if (is_dev) continue;
            }
        }
        pn = snprintf(path, sizeof path, "/sys/class/power_supply/%s/status", ent->d_name);
        if (pn <= 0 || (size_t)pn >= sizeof path) continue;
        f = fopen(path, "r");
        if (!f) continue;
        bool dis = fgets(buf, sizeof buf, f) && strncmp(buf, "Discharging", 11) == 0;
        fclose(f);
        if (dis) { discharging = true; break; }
    }
    closedir(d);
    return discharging;
}

uint64_t iso_os_info(const uint8_t *name, size_t n, uint8_t *dst, size_t cap) {
    if (!name || !n || !dst || !cap) return 0;
    if (n == 12 && memcmp(name, "linux_checks", 12) == 0) {
        void *pw_lib = dlopen("libpipewire-0.3.so.0", RTLD_LAZY | RTLD_LOCAL);
        bool pw = pw_lib != NULL;
        if (pw_lib) dlclose(pw_lib);
        const char *disp = getenv("DISPLAY");
        const char *wl = getenv("WAYLAND_DISPLAY");
        const char *stype = getenv("XDG_SESSION_TYPE");
        bool x11 = (disp && *disp) && ((stype && strcmp(stype, "x11") == 0) || (!wl || !*wl));
        bool portal = iso_portal_installed();
        bool over = iso_oh_overridden();
        char inst_path[PATH_MAX];
        bool tarball = false;
        bool inst = !over && iso_oh_find_installer(inst_path, sizeof inst_path, &tarball);
        char cmd_raw[PATH_MAX + 16] = {0};
        char cmd_esc[2048] = {0};
        size_t cp = 0;
        if (inst) {
            int cw = tarball
                ? snprintf(cmd_raw, sizeof cmd_raw, "%s --openh264", inst_path)
                : snprintf(cmd_raw, sizeof cmd_raw, "%s", inst_path);
            if (cw <= 0 || (size_t)cw >= sizeof cmd_raw ||
                !iso_json_esc(cmd_esc, sizeof cmd_esc, &cp, cmd_raw, (size_t)cw)) {
                inst = false;
                cp = 0;
            }
            cmd_esc[cp] = '\0';
        }
        int wrote = snprintf((char *)dst, cap,
            "{\"pipewire\":%s,\"x11\":%s,\"portal\":%s,\"openh264_override\":%s,\"openh264_installer\":%s,\"openh264_installer_cmd\":\"%s\"}",
            pw ? "true" : "false", x11 ? "true" : "false", portal ? "true" : "false",
            over ? "true" : "false", inst ? "true" : "false", cmd_esc);
        return (wrote > 0 && (size_t)wrote < cap) ? (uint64_t)wrote : 0;
    }
    if (n == 22 && memcmp(name, "openh264_install_start", 22) == 0) return iso_oh_start(dst, cap);
    if (n == 21 && memcmp(name, "openh264_install_poll", 21) == 0) return iso_oh_poll(dst, cap);
    if (n == 23 && memcmp(name, "openh264_install_cancel", 23) == 0) {
        pthread_mutex_lock(&g_oh_lock);
        iso_oh_stop_locked();
        pthread_mutex_unlock(&g_oh_lock);
        int wrote = snprintf((char *)dst, cap, "{\"ok\":true}");
        return (wrote > 0 && (size_t)wrote < cap) ? (uint64_t)wrote : 0;
    }
    if (n > 15 && memcmp(name, "obs_probe_read:", 15) == 0) {
        return iso_obs_probe_read(name + 15, n - 15, dst, cap);
    }
    if (n == 14 && memcmp(name, "obs_probe_stop", 14) == 0) {
        iso_obs_probe_stop();
        return 0;
    }
    if (n == 19 && memcmp(name, "native_relay_status", 19) == 0) {
        return (uint64_t)iso_relay_health_json((char *)dst, cap);
    }
    if (n == 13 && memcmp(name, "keep_awake_on", 13) == 0) {
        return iso_awake_request(true, true, dst, cap);
    }
    if (n == 14 && memcmp(name, "keep_awake_off", 14) == 0) {
        return iso_awake_request(true, false, dst, cap);
    }
    if (n == 15 && memcmp(name, "keep_awake_poll", 15) == 0) {
        return iso_awake_request(false, false, dst, cap);
    }
    if (n == 11 && memcmp(name, "power_state", 11) == 0) {
        int wrote = snprintf((char *)dst, cap, "{\"battery\":%s,\"low_power\":false,\"throttled\":false}",
                             iso_on_battery() ? "true" : "false");
        return (wrote > 0 && (size_t)wrote < cap) ? (uint64_t)wrote : 0;
    }
    if (n == 13 && memcmp(name, "process_usage", 13) == 0) {
        struct timespec cpu;
        if (clock_gettime(CLOCK_PROCESS_CPUTIME_ID, &cpu) != 0) return 0;
        uint64_t cpu_us = (uint64_t)cpu.tv_sec * 1000000ULL + (uint64_t)cpu.tv_nsec / 1000ULL;
        long cores = sysconf(_SC_NPROCESSORS_ONLN);
        if (cores < 1) cores = 1;
        uint64_t rss_bytes = 0;
        bool has_rss = false;
        FILE *f = fopen("/proc/self/statm", "r");
        if (f) {
            unsigned long long res_p = 0;
            char statm[128];
            const char *q = fgets(statm, sizeof statm, f) ? strchr(statm, ' ') : NULL;
            if (q && q[1] >= '0' && q[1] <= '9') {
                for (++q; *q >= '0' && *q <= '9'; ++q) res_p = res_p * 10 + (unsigned)(*q - '0');
                long ps = sysconf(_SC_PAGESIZE);
                if (ps > 0) { rss_bytes = (uint64_t)res_p * (uint64_t)ps; has_rss = true; }
            }
            fclose(f);
        }
        int wrote = has_rss
            ? snprintf((char *)dst, cap, "{\"cpu_us\":%llu,\"cores\":%ld,\"memory_bytes\":%llu}",
                       (unsigned long long)cpu_us, cores, (unsigned long long)rss_bytes)
            : snprintf((char *)dst, cap, "{\"cpu_us\":%llu,\"cores\":%ld}",
                       (unsigned long long)cpu_us, cores);
        return (wrote > 0 && (size_t)wrote < cap) ? (uint64_t)wrote : 0;
    }
    if (n == 12 && memcmp(name, "machine_info", 12) == 0) {
        char chip[128] = "unknown";
        FILE *cpu = fopen("/proc/cpuinfo", "r");
        if (cpu) {
            char line[256];
            while (fgets(line, sizeof line, cpu)) {
                if (strncmp(line, "model name", 10) == 0 || strncmp(line, "Model", 5) == 0) {
                    char *colon = strchr(line, ':');
                    if (colon) {
                        char *s = colon + 1;
                        while (*s == ' ' || *s == '\t') ++s;
                        s[strcspn(s, "\r\n")] = '\0';
                        if (*s) { snprintf(chip, sizeof chip, "%s", s); break; }
                    }
                }
            }
            fclose(cpu);
        }
        struct utsname un;
        if (strcmp(chip, "unknown") == 0 && uname(&un) == 0 && un.machine[0]) {
            snprintf(chip, sizeof chip, "%s", un.machine);
        }
        double mem_gb = 0.0;
        FILE *mem = fopen("/proc/meminfo", "r");
        if (mem) {
            char line[256];
            while (fgets(line, sizeof line, mem)) {
                unsigned long long kb = 0;
                if (strncmp(line, "MemTotal:", 9) == 0) {
                    const char *q = line + 9;
                    while (*q == ' ' || *q == '\t') ++q;
                    for (; *q >= '0' && *q <= '9'; ++q) kb = kb * 10 + (unsigned)(*q - '0');
                    mem_gb = (double)kb / 1048576.0;
                    break;
                }
            }
            fclose(mem);
        }
        long cores = sysconf(_SC_NPROCESSORS_ONLN);
        if (cores < 1) cores = 1;
        char os_str[128] = "Linux";
        FILE *osr = fopen("/etc/os-release", "r");
        if (osr) {
            char line[256];
            while (fgets(line, sizeof line, osr)) {
                if (strncmp(line, "PRETTY_NAME=", 12) == 0) {
                    char *s = line + 12;
                    s[strcspn(s, "\r\n")] = '\0';
                    if (*s == '"') ++s;
                    size_t sl = strlen(s);
                    if (sl > 0 && s[sl - 1] == '"') s[sl - 1] = '\0';
                    if (*s) { snprintf(os_str, sizeof os_str, "%s", s); break; }
                }
            }
            fclose(osr);
        }
        char chip_esc[256] = {0}, os_esc[256] = {0};
        size_t cp = 0, op = 0;
        if (!iso_json_esc(chip_esc, sizeof chip_esc, &cp, chip, strlen(chip))) return 0;
        if (!iso_json_esc(os_esc, sizeof os_esc, &op, os_str, strlen(os_str))) return 0;
        int wrote = snprintf((char *)dst, cap,
            "{\"chip\":\"%s\",\"memory_gb\":%.2f,\"cores\":%ld,\"os\":\"%s\",\"hardware_encoders\":[],\"software_renderer\":%s}",
            chip_esc, mem_gb, cores, os_esc, linux_software_renderer() ? "true" : "false");
        return (wrote > 0 && (size_t)wrote < cap) ? (uint64_t)wrote : 0;
    }
    return 0;
}

// Spawn coredumpctl with a hard monotonic deadline and bounded stdout read.
// Returns >= 0 (bytes written to dst) on success or oversize, -1 on failure,
// -2 on timeout. All output parsing and filtering live in Blood.
int64_t iso_coredumpctl_run(
    uint32_t mode, uint64_t since, uint64_t until, uint64_t pid_arg, uint64_t uid_arg,
    const uint8_t *exe, size_t exe_len, uint32_t timeout_ms,
    uint8_t *dst, size_t cap, uint64_t *out_uid
) {
    if (out_uid) *out_uid = (uint64_t)getuid();
    if (!dst || cap == 0 || timeout_ms == 0) return -1;
    char since_buf[48], until_buf[48], pid_buf[48], uid_buf[48];
    char exe_buf[PATH_MAX + 32];
    char *argv[12];
    argv[0] = "coredumpctl";
    if (mode == 0) {
        argv[1] = "list";
        argv[2] = "--no-pager";
        argv[3] = "--json=short";
        argv[4] = NULL;
    } else if (mode == 1) {
        argv[1] = "--version";
        argv[2] = NULL;
    } else if (mode == 2) {
        if (!exe || exe_len == 0 || exe_len >= PATH_MAX || memchr(exe, '\0', exe_len)) return -1;
        snprintf(since_buf, sizeof since_buf, "--since=@%llu", (unsigned long long)since);
        snprintf(until_buf, sizeof until_buf, "--until=@%llu", (unsigned long long)until);
        snprintf(pid_buf, sizeof pid_buf, "COREDUMP_PID=%llu", (unsigned long long)pid_arg);
        snprintf(uid_buf, sizeof uid_buf, "COREDUMP_UID=%llu", (unsigned long long)uid_arg);
        memcpy(exe_buf, "COREDUMP_EXE=", 13);
        memcpy(exe_buf + 13, exe, exe_len);
        exe_buf[13 + exe_len] = '\0';
        argv[1] = "info";
        argv[2] = "--no-pager";
        argv[3] = "-1";
        argv[4] = since_buf;
        argv[5] = until_buf;
        argv[6] = pid_buf;
        argv[7] = uid_buf;
        argv[8] = exe_buf;
        argv[9] = NULL;
    } else {
        return -1;
    }
    int pfd[2];
    if (pipe2(pfd, O_CLOEXEC) != 0) return -1;
    (void)fcntl(pfd[0], F_SETFL, O_NONBLOCK);
    posix_spawn_file_actions_t fa;
    if (posix_spawn_file_actions_init(&fa) != 0) {
        close(pfd[0]);
        close(pfd[1]);
        return -1;
    }
    int err = posix_spawn_file_actions_addopen(&fa, STDIN_FILENO, "/dev/null", O_RDONLY, 0);
    if (!err) err = posix_spawn_file_actions_adddup2(&fa, pfd[1], STDOUT_FILENO);
    if (!err) err = posix_spawn_file_actions_addopen(&fa, STDERR_FILENO, "/dev/null", O_WRONLY, 0);
    if (!err) err = posix_spawn_file_actions_addclose(&fa, pfd[0]);
    if (!err) err = posix_spawn_file_actions_addclose(&fa, pfd[1]);
    pid_t child = -1;
    extern char **environ;
    if (!err) err = posix_spawnp(&child, "coredumpctl", &fa, NULL, argv, environ);
    posix_spawn_file_actions_destroy(&fa);
    close(pfd[1]);
    if (err != 0 || child <= 0) {
        close(pfd[0]);
        return -1;
    }
    uint64_t deadline = iso_mono_ms() + (uint64_t)timeout_ms;
    size_t got = 0;
    bool timed_out = false;
    bool full = false;
    for (;;) {
        uint64_t now = iso_mono_ms();
        if (now >= deadline) { timed_out = true; break; }
        uint64_t rem = deadline - now;
        int wait_ms = rem > 200 ? 200 : (int)rem;
        struct pollfd fds;
        fds.fd = pfd[0];
        fds.events = POLLIN;
        fds.revents = 0;
        int pr = poll(&fds, 1, wait_ms);
        if (pr < 0) {
            if (errno == EINTR) continue;
            break;
        }
        if (pr == 0) continue;
        bool eof = false;
        while (got < cap) {
            ssize_t r = read(pfd[0], dst + got, cap - got);
            if (r > 0) { got += (size_t)r; continue; }
            if (r == 0) { eof = true; break; }
            if (errno == EINTR) continue;
            if (errno == EAGAIN || errno == EWOULDBLOCK) break;
            eof = true;
            break;
        }
        if (got >= cap) { full = true; break; }
        if (eof) break;
    }
    close(pfd[0]);
    if (timed_out || full) {
        kill(child, SIGKILL);
        int st = 0;
        while (waitpid(child, &st, 0) < 0 && errno == EINTR) {}
        return timed_out ? -2 : (int64_t)got;
    }
    int st = 0;
    for (;;) {
        pid_t w = waitpid(child, &st, WNOHANG);
        if (w == child) break;
        if (w < 0 && errno != EINTR) return -1;
        if (iso_mono_ms() >= deadline) {
            kill(child, SIGKILL);
            while (waitpid(child, &st, 0) < 0 && errno == EINTR) {}
            return -2;
        }
        struct timespec sl = { 0, 5000000L };
        nanosleep(&sl, NULL);
    }
    if (WIFEXITED(st) && WEXITSTATUS(st) == 0) return (int64_t)got;
    return -1;
}

static atomic_int emergency_wd_state = 0; /* 0 = idle, 1 = armed, 2 = disarmed */

static void *emergency_wd_main(void *arg) {
    uint32_t ms = (uint32_t)(uintptr_t)arg;
    struct timespec start;
    clock_gettime(CLOCK_MONOTONIC, &start);
    uint64_t end_ns = (uint64_t)start.tv_sec * 1000000000ull + (uint64_t)start.tv_nsec + (uint64_t)ms * 1000000ull;
    for (;;) {
        if (atomic_load_explicit(&emergency_wd_state, memory_order_acquire) != 1) return NULL;
        struct timespec now;
        clock_gettime(CLOCK_MONOTONIC, &now);
        uint64_t now_ns = (uint64_t)now.tv_sec * 1000000000ull + (uint64_t)now.tv_nsec;
        if (now_ns >= end_ns) break;
        uint64_t rem = end_ns - now_ns;
        if (rem > 100000000ull) rem = 100000000ull;
        struct timespec step = { 0, (long)rem };
        (void)nanosleep(&step, NULL);
    }
    if (atomic_load_explicit(&emergency_wd_state, memory_order_acquire) == 1) {
        static const char msg[] = "isocastd: emergency finalization timed out; durable fragments retained\n";
        ssize_t ignored = write(STDERR_FILENO, msg, sizeof msg - 1);
        (void)ignored;
        _exit(70);
    }
    return NULL;
}

void iso_emergency_watchdog(uint32_t ms) {
    if (ms == 0) {
        atomic_store_explicit(&emergency_wd_state, 2, memory_order_release);
        return;
    }
    int expected = 0;
    if (!atomic_compare_exchange_strong_explicit(&emergency_wd_state, &expected, 1,
                                                 memory_order_acq_rel, memory_order_acquire)) return;
    pthread_attr_t attr;
    if (pthread_attr_init(&attr) != 0) return;
    (void)pthread_attr_setdetachstate(&attr, PTHREAD_CREATE_DETACHED);
    pthread_t th;
    (void)pthread_create(&th, &attr, emergency_wd_main, (void *)(uintptr_t)ms);
    (void)pthread_attr_destroy(&attr);
}
