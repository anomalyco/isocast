#define _GNU_SOURCE
#define VK_NO_PROTOTYPES
#include <vulkan/vulkan.h>
#include <dlfcn.h>
#include <pthread.h>
#include <dirent.h>
#include <errno.h>
#include <fcntl.h>
#include <limits.h>
#include <poll.h>
#include <signal.h>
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
#include <time.h>
#include <unistd.h>
#include <sys/file.h>
#include <sys/resource.h>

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

uint64_t iso_os_info(const uint8_t *name, size_t n, uint8_t *dst, size_t cap) {
    if (!name || !n || !dst || !cap) return 0;
    if (n == 19 && memcmp(name, "native_relay_status", 19) == 0) {
        return (uint64_t)iso_relay_health_json((char *)dst, cap);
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
