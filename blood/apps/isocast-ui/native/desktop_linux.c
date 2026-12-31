#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <limits.h>
#include <poll.h>
#include <pthread.h>
#include <signal.h>
#include <stdatomic.h>
#include <stdbool.h>
#include <stddef.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/file.h>
#include <sys/socket.h>
#include <sys/stat.h>
#include <sys/un.h>
#include <sys/wait.h>
#include <time.h>
#include <unistd.h>

// Linux desktop bridge for isocast-ui: XDG resource/font discovery, detached
// isocastd-blood auto-launch serialized by isocastd.launch.lock, build identity
// probing, and non-blocking event delivery on the app's desktop socketpair.
extern char **environ;

static int g_out = -1;
static pthread_mutex_t g_out_lock = PTHREAD_MUTEX_INITIALIZER;
static _Atomic uint32_t g_starting = 0;
static _Atomic uint32_t g_look = 0;
static _Atomic uint32_t g_layout = 0;

static double desk_clock(void) {
    struct timespec ts;
    if (clock_gettime(CLOCK_MONOTONIC, &ts) != 0) return 0.0;
    return (double)ts.tv_sec + (double)ts.tv_nsec * 1e-9;
}

static void desk_say(const char *text) {
    if (!text) return;
    size_t len = strlen(text);
    char *buf = malloc(len + 2u);
    if (!buf) return;
    for (size_t i = 0; i < len; ++i) {
        buf[i] = (text[i] == '\n' || text[i] == '\r') ? ' ' : text[i];
    }
    buf[len] = '\n';
    size_t total = len + 1u;
    pthread_mutex_lock(&g_out_lock);
    size_t at = 0;
    while (g_out >= 0 && at < total) {
        ssize_t n = send(g_out, buf + at, total - at, MSG_NOSIGNAL | MSG_DONTWAIT);
        if (n > 0) { at += (size_t)n; continue; }
        if (n < 0 && errno == EINTR) continue;
        if (n < 0 && errno == ENOTSOCK) {
            n = write(g_out, buf + at, total - at);
            if (n > 0) { at += (size_t)n; continue; }
            if (n < 0 && errno == EINTR) continue;
        }
        break;
    }
    pthread_mutex_unlock(&g_out_lock);
    free(buf);
}

static bool desk_exe_folder(char *out, size_t cap) {
    char raw[PATH_MAX], resolved[PATH_MAX];
    ssize_t n = readlink("/proc/self/exe", raw, sizeof raw - 1);
    if (n <= 0 || (size_t)n >= sizeof raw - 1) return false;
    raw[n] = '\0';
    const char *src = realpath(raw, resolved) ? resolved : raw;
    const char *slash = strrchr(src, '/');
    if (!slash) return false;
    size_t len = (slash == src) ? 1u : (size_t)(slash - src);
    if (len >= cap) return false;
    memcpy(out, src, len);
    out[len] = '\0';
    return true;
}

static bool file_exists(const char *path) {
    struct stat st;
    return path && path[0] && stat(path, &st) == 0 && S_ISREG(st.st_mode);
}

static bool exe_runs(const char *path) {
    return file_exists(path) && access(path, X_OK) == 0;
}

static bool engine_find(char *out, size_t cap) {
    const char *chosen = getenv("ISOCAST_DAEMON");
    if (chosen && *chosen) {
        if (*chosen != '/' || strlen(chosen) >= cap || !exe_runs(chosen)) return false;
        strcpy(out, chosen);
        return true;
    }
    char dir[PATH_MAX];
    if (desk_exe_folder(dir, sizeof dir)) {
        static const char *const rels[] = {
            "isocastd-blood",
            "isocastd",
            "../libexec/isocast/isocastd-blood",
            "../libexec/isocast/isocastd",
        };
        for (size_t i = 0; i < sizeof rels / sizeof *rels; ++i) {
            char cand[PATH_MAX];
            int w = snprintf(cand, sizeof cand, "%s/%s", dir, rels[i]);
            if (w > 0 && (size_t)w < sizeof cand && exe_runs(cand)) {
                if ((size_t)w < cap) { strcpy(out, cand); return true; }
            }
        }
    }
    const char *path_env = getenv("PATH");
    if (path_env && path_env[0]) {
        static const char *const names[] = { "isocastd-blood", "isocastd" };
        for (size_t ni = 0; ni < 2; ++ni) {
            const char *p = path_env;
            while (*p) {
                const char *colon = strchr(p, ':');
                size_t seg = colon ? (size_t)(colon - p) : strlen(p);
                if (*p == '/' && seg + strlen(names[ni]) + 2 < PATH_MAX) {
                    char cand[PATH_MAX];
                    memcpy(cand, p, seg);
                    cand[seg] = '/';
                    strcpy(cand + seg + 1, names[ni]);
                    if (exe_runs(cand)) {
                        if (strlen(cand) < cap) { strcpy(out, cand); return true; }
                    }
                }
                if (!colon) break;
                p = colon + 1;
            }
        }
    }
    return false;
}

static bool engine_answers(const char *path) {
    struct sockaddr_un addr;
    memset(&addr, 0, sizeof addr);
    if (!path || !path[0] || strlen(path) >= sizeof addr.sun_path) return false;
    addr.sun_family = AF_UNIX;
    strcpy(addr.sun_path, path);
    int fd = socket(AF_UNIX, SOCK_STREAM | SOCK_CLOEXEC | SOCK_NONBLOCK, 0);
    if (fd < 0) return false;
    bool ok = connect(fd, (const struct sockaddr *)&addr, sizeof addr) == 0;
    close(fd);
    return ok;
}

static bool mkdir_p(const char *dir, mode_t mode) {
    char tmp[PATH_MAX];
    size_t len = strlen(dir);
    if (!len || len >= sizeof tmp) return false;
    memcpy(tmp, dir, len + 1);
    for (size_t i = 1; i < len; ++i) {
        if (tmp[i] == '/') {
            tmp[i] = '\0';
            if (mkdir(tmp, mode) != 0 && errno != EEXIST) return false;
            tmp[i] = '/';
        }
    }
    return mkdir(tmp, mode) == 0 || errno == EEXIST;
}

static void *reap_thread(void *arg) {
    pid_t pid = (pid_t)(intptr_t)arg;
    int status = 0;
    while (waitpid(pid, &status, 0) < 0 && errno == EINTR) {}
    return NULL;
}

static void engine_reap_async(pid_t pid) {
    if (waitpid(pid, NULL, WNOHANG) == pid) return;
    pthread_t th;
    pthread_attr_t attr;
    pthread_attr_init(&attr);
    pthread_attr_setdetachstate(&attr, PTHREAD_CREATE_DETACHED);
    if (pthread_create(&th, &attr, reap_thread, (void *)(intptr_t)pid) != 0) {
        (void)waitpid(pid, NULL, WNOHANG);
    }
    pthread_attr_destroy(&attr);
}

// Build the child environment in the parent. Never modify the window's
// environment or take libc allocation locks in a forked worker.
static char **engine_env(char *probe_socket) {
    size_t count = 0;
    while (environ && environ[count]) ++count;
    char **envp = calloc(count + 2, sizeof *envp);
    if (!envp) return NULL;
    size_t n = 0;
    for (size_t i = 0; i < count; ++i) {
        char *var = environ[i];
        if (strncmp(var, "ISOCAST_", 8) == 0) {
            const char *eq = strchr(var, '=');
            if (eq && !eq[1]) continue;
            if (probe_socket && (!strncmp(var, "ISOCAST_SOCKET=", sizeof "ISOCAST_SOCKET=" - 1) ||
                                 !strncmp(var, "ISOCAST_BOOTSTRAP_LOG=", sizeof "ISOCAST_BOOTSTRAP_LOG=" - 1))) continue;
        }
        envp[n++] = var;
    }
    if (probe_socket) envp[n++] = probe_socket;
    return envp;
}

static pid_t engine_spawn(const char *program, const char *log_path) {
    char *argv[] = { (char *)program, NULL };
    char **envp = engine_env(NULL);
    if (!envp) return 0;
    pid_t pid = fork();
    if (pid == 0) {
        (void)setsid();
        signal(SIGPIPE, SIG_DFL);
        signal(SIGINT, SIG_DFL);
        signal(SIGTERM, SIG_DFL);
        int devnull = open("/dev/null", O_RDONLY);
        if (devnull >= 0) {
            if (devnull != STDIN_FILENO) { dup2(devnull, STDIN_FILENO); close(devnull); }
        }
        int logfd = open(log_path, O_WRONLY | O_CREAT | O_APPEND | O_NOFOLLOW, 0600);
        if (logfd >= 0) {
            dup2(logfd, STDOUT_FILENO);
            dup2(logfd, STDERR_FILENO);
            if (logfd > STDERR_FILENO) close(logfd);
        }
        execve(program, argv, envp);
        _exit(127);
    }
    free(envp);
    return pid < 0 ? 0 : pid;
}

static const char *engine_run_once(const char *program, const char *log_path,
                                   const char *sock_path, bool *gone) {
    *gone = false;
    pid_t child = engine_spawn(program, log_path);
    if (child <= 0) return "Can't start engine";
    double end = desk_clock() + 20.0;
    useconds_t nap = 10000;
    while (!engine_answers(sock_path)) {
        if (waitpid(child, NULL, WNOHANG) == child) {
            *gone = true;
            return engine_answers(sock_path) ? NULL : "It stopped as it was starting";
        }
        if (desk_clock() > end) break;
        usleep(nap);
        nap = nap * 2 > 100000 ? 100000 : nap * 2;
    }
    engine_reap_async(child);
    return engine_answers(sock_path) ? NULL : "It isn't answering";
}

static void engine_start_sync(const char *sock_path, char *err_out, size_t err_cap) {
    err_out[0] = '\0';
    if (strlen(sock_path) >= sizeof(((struct sockaddr_un *)0)->sun_path)) {
        snprintf(err_out, err_cap, "The path of its socket is too long");
        return;
    }
    if (engine_answers(sock_path)) return;
    char program[PATH_MAX];
    if (!engine_find(program, sizeof program)) {
        const char *chosen = getenv("ISOCAST_DAEMON");
        snprintf(err_out, err_cap, "%s", chosen && *chosen
                 ? "ISOCAST_DAEMON must be an absolute path to an executable"
                 : "This copy of Isocast has no engine in it");
        return;
    }
    char dir[PATH_MAX], stem[PATH_MAX], log_path[PATH_MAX + 16], lock_path[PATH_MAX + 32];
    const char *slash = strrchr(sock_path, '/');
    if (slash) {
        size_t dlen = (slash == sock_path) ? 1u : (size_t)(slash - sock_path);
        if (dlen >= sizeof dir) { snprintf(err_out, err_cap, "Socket path too long"); return; }
        memcpy(dir, sock_path, dlen);
        dir[dlen] = '\0';
        if (!mkdir_p(dir, 0700)) {
            snprintf(err_out, err_cap, "Can't create %s: %s", dir, strerror(errno));
            return;
        }
    }
    const char *dot = strrchr(sock_path, '.');
    size_t slen = (dot && (!slash || dot > slash)) ? (size_t)(dot - sock_path) : strlen(sock_path);
    if (slen >= sizeof stem) { snprintf(err_out, err_cap, "Socket path too long"); return; }
    memcpy(stem, sock_path, slen);
    stem[slen] = '\0';
    snprintf(log_path, sizeof log_path, "%s.log", stem);
    snprintf(lock_path, sizeof lock_path, "%s.launch.lock", stem);

    int guard = open(lock_path, O_RDWR | O_CREAT | O_CLOEXEC | O_NOFOLLOW, 0600);
    if (guard < 0) {
        snprintf(err_out, err_cap, "Can't open %s: %s", lock_path, strerror(errno));
        return;
    }
    double end = desk_clock() + 35.0;
    while (flock(guard, LOCK_EX | LOCK_NB) != 0) {
        bool held = (errno == EWOULDBLOCK || errno == EINTR);
        bool up = engine_answers(sock_path);
        if (up || !held || desk_clock() > end) {
            close(guard);
            if (!up) snprintf(err_out, err_cap, "Another app is still starting it");
            return;
        }
        usleep(25000);
    }
    const char *why = NULL;
    if (!engine_answers(sock_path)) {
        bool gone = false;
        why = engine_run_once(program, log_path, sock_path, &gone);
        if (gone && why) {
            usleep(300000);
            why = engine_run_once(program, log_path, sock_path, &gone);
        }
    }
    close(guard);
    if (why) snprintf(err_out, err_cap, "%s. Its log is %s", why, log_path);
}

static void *engine_start_worker(void *arg) {
    char *sock_path = (char *)arg;
    char err[PATH_MAX + 128];
    engine_start_sync(sock_path, err, sizeof err);
    if (err[0]) {
        char msg[PATH_MAX + 160];
        snprintf(msg, sizeof msg, "engine down %s", err);
        desk_say(msg);
    } else {
        desk_say("engine up");
    }
    atomic_store(&g_starting, 0);
    free(sock_path);
    return NULL;
}

static void *engine_identity_worker(void *arg) {
    (void)arg;
    char program[PATH_MAX];
    if (!engine_find(program, sizeof program)) return NULL;
    int pfd[2];
    if (pipe2(pfd, O_CLOEXEC) != 0) return NULL;
    char bad_sock[PATH_MAX + sizeof "ISOCAST_SOCKET=/none"];
    snprintf(bad_sock, sizeof bad_sock, "ISOCAST_SOCKET=%s/none", program);
    char *argv[] = { program, "--build-identity", NULL };
    char **envp = engine_env(bad_sock);
    if (!envp) { close(pfd[0]); close(pfd[1]); return NULL; }
    pid_t pid = fork();
    if (pid == 0) {
        int devnull = open("/dev/null", O_RDWR);
        if (devnull >= 0) {
            dup2(devnull, STDIN_FILENO);
            dup2(devnull, STDERR_FILENO);
            if (devnull > STDERR_FILENO) close(devnull);
        }
        dup2(pfd[1], STDOUT_FILENO);
        close(pfd[0]);
        close(pfd[1]);
        execve(program, argv, envp);
        _exit(127);
    }
    free(envp);
    close(pfd[1]);
    if (pid < 0) { close(pfd[0]); return NULL; }
    char buf[4096];
    size_t used = 0;
    double end = desk_clock() + 5.0;
    while (used + 1 < sizeof buf) {
        double left = end - desk_clock();
        if (left <= 0.0) { kill(pid, SIGKILL); break; }
        struct pollfd p = { .fd = pfd[0], .events = POLLIN, .revents = 0 };
        int rc = poll(&p, 1, (int)(left * 1000.0) + 1);
        if (rc < 0 && errno == EINTR) continue;
        if (rc <= 0) { kill(pid, SIGKILL); break; }
        ssize_t n = read(pfd[0], buf + used, sizeof buf - 1 - used);
        if (n > 0) { used += (size_t)n; continue; }
        if (n < 0 && errno == EINTR) continue;
        break;
    }
    close(pfd[0]);
    int status = 0;
    while (waitpid(pid, &status, 0) < 0 && errno == EINTR) {}
    buf[used] = '\0';
    // Trim leading whitespace and confirm JSON object
    char *s = buf;
    while (*s == ' ' || *s == '\t' || *s == '\r' || *s == '\n') ++s;
    if (*s == '{') {
        size_t slen = strlen(s);
        while (slen > 0 && (s[slen - 1] == '\n' || s[slen - 1] == '\r' || s[slen - 1] == ' ')) s[--slen] = '\0';
        char line[4128];
        snprintf(line, sizeof line, "identity %s", s);
        desk_say(line);
    }
    return NULL;
}

// --- Exports for isocast_ui.MacDesktop (Linux native implementation). ---

void ish_desktop_open(int32_t fd) {
    pthread_mutex_lock(&g_out_lock);
    g_out = fd;
    pthread_mutex_unlock(&g_out_lock);
}

void ish_desktop_close(void) {
    pthread_mutex_lock(&g_out_lock);
    g_out = -1;
    pthread_mutex_unlock(&g_out_lock);
}

uint32_t ish_desktop_folder(uint32_t which, uint8_t *out, size_t cap) {
    char dir[PATH_MAX];
    if (!desk_exe_folder(dir, sizeof dir)) return 0;
    char result[PATH_MAX];
    if (which == 1u) {
        snprintf(result, sizeof result, "%s", dir);
    } else {
        // which == 0: resources folder containing `fonts/MonaSans-Regular.ttf`.
        static const char *const rels[] = {
            "../share/isocast",
            ".",
            "../../../../assets",
            "../../../assets",
            "../../assets",
        };
        bool found = false;
        for (size_t i = 0; i < sizeof rels / sizeof *rels; ++i) {
            char cand[PATH_MAX], probe[PATH_MAX + 64];
            int w = snprintf(cand, sizeof cand, "%s/%s", dir, rels[i]);
            if (w <= 0 || (size_t)w >= sizeof cand) continue;
            snprintf(probe, sizeof probe, "%s/fonts/MonaSans-Regular.ttf", cand);
            if (file_exists(probe)) {
                char real[PATH_MAX];
                snprintf(result, sizeof result, "%s", realpath(cand, real) ? real : cand);
                found = true;
                break;
            }
        }
        if (!found) snprintf(result, sizeof result, "%s/../share/isocast", dir);
    }
    size_t n = strlen(result);
    if (n > cap) return 0;
    if (n > 0) memcpy(out, result, n);
    return (uint32_t)n;
}

void ish_desktop_menus(const uint8_t *words, size_t len) {
    (void)words;
    (void)len;
}

// No updater is loaded on this host.
uint32_t ish_desktop_updates(uint32_t now) { (void)now; return 0; }

void ish_desktop_look(uint32_t flags, uint32_t layout) {
    atomic_store(&g_look, flags);
    atomic_store(&g_layout, layout);
}

void ish_engine_start(const uint8_t *socket, size_t len) {
    if (!socket || len == 0 || len >= PATH_MAX || memchr(socket, 0, len)) return;
    if (atomic_exchange(&g_starting, 1) != 0) return;
    char *copy = malloc(len + 1u);
    if (!copy) { atomic_store(&g_starting, 0); return; }
    memcpy(copy, socket, len);
    copy[len] = '\0';
    desk_say("engine starting");
    pthread_t th;
    pthread_attr_t attr;
    pthread_attr_init(&attr);
    pthread_attr_setdetachstate(&attr, PTHREAD_CREATE_DETACHED);
    if (pthread_create(&th, &attr, engine_start_worker, copy) != 0) {
        atomic_store(&g_starting, 0);
        free(copy);
    }
    pthread_attr_destroy(&attr);
}

void ish_engine_identity(void) {
    pthread_t th;
    pthread_attr_t attr;
    pthread_attr_init(&attr);
    pthread_attr_setdetachstate(&attr, PTHREAD_CREATE_DETACHED);
    (void)pthread_create(&th, &attr, engine_identity_worker, NULL);
    pthread_attr_destroy(&attr);
}
