// Linux process lifetime, Unix byte streams and module entry points.
// Blood owns the greetings, framing and DSP thread.
#include "bridge.h"
#include <dlfcn.h>
#include <errno.h>
#include <fcntl.h>
#include <limits.h>
#include <signal.h>
#include <stdio.h>
#include <stdlib.h>
#include <strings.h>
#include <sys/eventfd.h>
#include <sys/prctl.h>
#include <sys/socket.h>
#include <sys/stat.h>
#include <sys/time.h>
#include <sys/un.h>
#include <time.h>
#include <unistd.h>

static int control = -1, audio = -1, wake = -1;
static pthread_t owner;
static _Atomic bool orphaned;

uint64_t monotonic_ns(void) {
    struct timespec t;
    clock_gettime(CLOCK_MONOTONIC, &t);
    return (uint64_t)t.tv_sec * 1000000000 + t.tv_nsec;
}

bool main_thread(void) { return pthread_equal(owner, pthread_self()); }
void wake_main(void) {
    // Keep this nonblocking descriptor alive through exit: callbacks may
    // outlive the component. A saturated counter is already readable.
    while (eventfd_write(wake, 1) && errno == EINTR) {}
}

int32_t v3_stdin(uint8_t *data, size_t n) {
    // The main thread reads the init line before starting the watchdog.
    // A parent lost before prctl leaves EOF on this same pipe.
    static bool armed;
    if (!armed) {
        prctl(PR_SET_PDEATHSIG, SIGKILL, 0, 0, 0);
        armed = true;
    }
    ssize_t count;
    do { count = read(STDIN_FILENO, data, n); } while (count < 0 && errno == EINTR);
    return (int32_t)count;
}

static void *watch_parent(void *arg) {
    (void)arg;
    pthread_setname_np(pthread_self(), "vst3-watchdog");
    uint8_t discard[1024];
    while (v3_stdin(discard, sizeof discard) > 0) {}
    orphaned = true;
    wake_main();
    // Even a blocked entry point, process call or destructor must terminate.
    struct timespec grace = { .tv_sec = 2 };
    while (nanosleep(&grace, &grace) && errno == EINTR) {}
    _exit(0);
}

bool v3_watch(void) {
    signal(SIGPIPE, SIG_IGN);
    owner = pthread_self();
    wake = eventfd(0, EFD_CLOEXEC | EFD_NONBLOCK);
    pthread_t thread;
    if (wake < 0 || pthread_create(&thread, NULL, watch_parent, NULL)) return false;
    pthread_detach(thread);
    return true;
}

bool v3_pump(uint32_t ms) {
    return !orphaned && poll_editor(control, wake, ms) && !orphaned;
}

static bool send_bytes(int fd, const uint8_t *data, size_t n) {
    while (n) {
        ssize_t count = send(fd, data, n, MSG_NOSIGNAL);
        if (count < 0 && errno == EINTR) continue;
        if (count <= 0) return false;
        data += count;
        n -= count;
    }
    return true;
}

bool v3_connect(uint8_t role, const uint8_t *path, size_t n, const uint8_t *hello, size_t len) {
    struct sockaddr_un addr = { .sun_family = AF_UNIX };
    if (!n || n >= sizeof addr.sun_path || memchr(path, 0, n)) return false;
    memcpy(addr.sun_path, path, n);
    uint64_t deadline = monotonic_ns() + 10 * UINT64_C(1000000000);
    int fd;
    for (;;) {
        fd = socket(AF_UNIX, SOCK_STREAM | SOCK_CLOEXEC | SOCK_NONBLOCK, 0);
        if (fd < 0) return false;
        if (!connect(fd, (struct sockaddr *)&addr, sizeof addr)) break;
        int err = errno;
        close(fd);
        // Linux reports a full Unix-domain listen queue as EAGAIN.
        if ((err != ENOENT && err != ECONNREFUSED && err != EAGAIN && err != EINTR) ||
            monotonic_ns() >= deadline) return false;
        struct timespec pause = { .tv_nsec = 5000000 };
        nanosleep(&pause, NULL);
    }
    struct timeval timeout = { .tv_sec = 10 };
    if (fcntl(fd, F_SETFL, 0) || setsockopt(fd, SOL_SOCKET, SO_SNDTIMEO, &timeout, sizeof timeout) ||
        !send_bytes(fd, hello, len)) goto fail;
    timeout.tv_sec = 0;
    if (setsockopt(fd, SOL_SOCKET, SO_SNDTIMEO, &timeout, sizeof timeout)) goto fail;
    if (role == 1) control = fd;
    else audio = fd;
    return true;
fail:
    close(fd);
    return false;
}

int32_t v3_read(uint8_t *data, size_t n) {
    ssize_t count;
    do { count = recv(control, data, n, MSG_DONTWAIT); } while (count < 0 && errno == EINTR);
    if (count < 0 && (errno == EWOULDBLOCK || errno == EAGAIN)) return 0;
    return count > 0 ? (int32_t)count : -1;
}
bool v3_write(const uint8_t *data, size_t n) { return send_bytes(control, data, n); }
bool v3_audio_write(const uint8_t *data, size_t n) { return send_bytes(audio, data, n); }
bool v3_audio_read(uint8_t *data, size_t n) {
    while (n) {
        ssize_t count = recv(audio, data, n, 0);
        if (count < 0 && errno == EINTR) continue;
        if (count <= 0) return false;
        data += count;
        n -= count;
    }
    return true;
}
void v3_stop(void) { if (audio >= 0) shutdown(audio, SHUT_RDWR); }
void v3_close(void) {
    if (audio >= 0) close(audio);
    if (control >= 0) close(control);
    shutdown_plugin();
}

#if defined(__x86_64__)
#define ARCH "x86_64"
#elif defined(__aarch64__)
#define ARCH "aarch64"
#else
#error Unsupported VST3 Linux architecture
#endif

static bool (*leave)(void);
void *module_open(const uint8_t *data, size_t n) {
    char path[PATH_MAX], root[PATH_MAX], binary[PATH_MAX];
    struct stat st;
    if (!n || n >= sizeof path || memchr(data, 0, n)) {
        problem("invalid VST3 bundle path");
        return NULL;
    }
    memcpy(path, data, n);
    path[n] = 0;
    if (!realpath(path, root) || stat(root, &st)) {
        problem("VST3 bundle %s: %s", path, strerror(errno));
        return NULL;
    }
    const char *stem = strrchr(root, '/') + 1, *ext = strrchr(stem, '.');
    if (!ext || ext == stem || strcasecmp(ext, ".vst3")) { problem("expected a .vst3 bundle"); return NULL; }
    const char *image = root;
    if (S_ISDIR(st.st_mode)) {
        int count = snprintf(path, sizeof path, "%s/Contents/" ARCH "-linux/%.*s.so", root, (int)(ext - stem), stem);
        if (count < 0 || (size_t)count >= sizeof path) { problem("invalid VST3 executable path"); return NULL; }
        if (!realpath(path, binary) || stat(binary, &st)) {
            problem("VST3 executable %s: %s", path, strerror(errno));
            return NULL;
        }
        size_t len = strlen(root);
        if (strncmp(binary, root, len) || binary[len] != '/') {
            problem("VST3 executable escapes its bundle: %s", binary);
            return NULL;
        }
        image = binary;
    }
    if (!S_ISREG(st.st_mode)) { problem("VST3 executable %s is not a file", image); return NULL; }

    // A flat .vst3 or a bundle image stays mapped for thread-local destructors.
    void *handle = dlopen(image, RTLD_LAZY | RTLD_LOCAL);
    if (!handle) { problem("loading %s: %s", image, dlerror()); return NULL; }
    void *(*factory)(void) = dlsym(handle, "GetPluginFactory");
    if (!factory) { problem("missing VST3 GetPluginFactory export"); return NULL; }
    bool (*enter)(void *) = dlsym(handle, "ModuleEntry");
    if (enter && !enter(handle)) { problem("VST3 ModuleEntry failed"); return NULL; }
    leave = dlsym(handle, "ModuleExit");
    void *result = factory();
    if (!result) problem("GetPluginFactory returned null");
    return result;
}

void module_close(void) {
    if (leave) leave();
}
