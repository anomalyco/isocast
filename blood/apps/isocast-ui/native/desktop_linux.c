#define _GNU_SOURCE
#include <dirent.h>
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
        char dlock[PATH_MAX + 16];
        snprintf(dlock, sizeof dlock, "%s.lock", stem);
        double lwait = desk_clock() + 10.0;
        while (!engine_answers(sock_path) && desk_clock() < lwait) {
            int lfd = open(dlock, O_RDONLY | O_NONBLOCK | O_NOFOLLOW | O_CLOEXEC);
            if (lfd < 0) break;
            bool held = (flock(lfd, LOCK_SH | LOCK_NB) != 0 && errno == EWOULDBLOCK);
            close(lfd);
            if (!held) break;
            usleep(25000);
        }
    }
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

static size_t json_escape_str(const char *src, char *dst, size_t cap) {
    size_t w = 0;
    for (const unsigned char *p = (const unsigned char *)src; *p && w + 2 < cap; ++p) {
        if (*p == '"' || *p == '\\') {
            if (w + 3 >= cap) break;
            dst[w++] = '\\';
            dst[w++] = (char)*p;
        } else if (*p >= 0x20 && *p < 0x7f) {
            dst[w++] = (char)*p;
        }
    }
    dst[w] = '\0';
    return w;
}

static void *engine_identity_worker(void *arg) {
    (void)arg;
    char program[PATH_MAX];
    if (!engine_find(program, sizeof program)) {
        desk_say("identity {\"error\":\"missing\"}");
        return NULL;
    }
    char resolved[PATH_MAX];
    const char *canon = realpath(program, resolved) ? resolved : program;
    int pfd[2];
    if (pipe2(pfd, O_CLOEXEC) != 0) {
        desk_say("identity {\"error\":\"failed\"}");
        return NULL;
    }
    char bad_sock[PATH_MAX + sizeof "ISOCAST_SOCKET=/none"];
    snprintf(bad_sock, sizeof bad_sock, "ISOCAST_SOCKET=%s/none", program);
    char *argv[] = { program, "--build-identity", NULL };
    char **envp = engine_env(bad_sock);
    if (!envp) { close(pfd[0]); close(pfd[1]); desk_say("identity {\"error\":\"failed\"}"); return NULL; }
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
    if (pid < 0) { close(pfd[0]); desk_say("identity {\"error\":\"failed\"}"); return NULL; }
    char buf[4096];
    size_t used = 0;
    bool timed_out = false;
    double end = desk_clock() + 5.0;
    while (used + 1 < sizeof buf) {
        double left = end - desk_clock();
        if (left <= 0.0) { kill(pid, SIGKILL); timed_out = true; break; }
        struct pollfd p = { .fd = pfd[0], .events = POLLIN, .revents = 0 };
        int rc = poll(&p, 1, (int)(left * 1000.0) + 1);
        if (rc < 0 && errno == EINTR) continue;
        if (rc <= 0) { kill(pid, SIGKILL); timed_out = true; break; }
        ssize_t n = read(pfd[0], buf + used, sizeof buf - 1 - used);
        if (n > 0) { used += (size_t)n; continue; }
        if (n < 0 && errno == EINTR) continue;
        break;
    }
    close(pfd[0]);
    int status = 0;
    while (waitpid(pid, &status, 0) < 0 && errno == EINTR) {}
    if (timed_out) {
        desk_say("identity {\"error\":\"timeout\"}");
        return NULL;
    }
    if (!WIFEXITED(status) || WEXITSTATUS(status) != 0) {
        desk_say("identity {\"error\":\"failed\"}");
        return NULL;
    }
    buf[used] = '\0';
    char *s = buf;
    while (*s == ' ' || *s == '\t' || *s == '\r' || *s == '\n') ++s;
    size_t slen = strlen(s);
    while (slen > 0 && (s[slen - 1] == '\n' || s[slen - 1] == '\r' || s[slen - 1] == ' ')) s[--slen] = '\0';
    if (*s != '{' || slen < 2 || s[slen - 1] != '}' || strchr(s, '\n') || strchr(s, '\r')) {
        desk_say("identity {\"error\":\"invalid\"}");
        return NULL;
    }
    char esc_path[PATH_MAX * 2];
    json_escape_str(canon, esc_path, sizeof esc_path);
    char line[PATH_MAX * 2 + 4200];
    snprintf(line, sizeof line, "identity {\"build\":%s,\"path\":\"%s\",\"bundle_build\":\"\"}", s, esc_path);
    desk_say(line);
    return NULL;
}

// --- Exports for isocast_ui.MacDesktop (Linux native implementation). ---

void ish_linux_desk_open(void);
void ish_linux_desk_shutdown(void);
void ish_linux_tray_open(void);
void ish_linux_tray_shutdown(void);

// Used by tray_linux.c and desk_portal_linux.c worker threads to send short
// wake lines, retrying briefly on EAGAIN without allowing another writer to
// interleave mid-line.
bool ish_linux_tray_say(const char *text) {
    if (!text) return false;
    size_t len = strlen(text);
    char buf[128];
    if (len + 1u > sizeof buf) { desk_say(text); return true; }
    for (size_t i = 0; i < len; ++i) {
        buf[i] = (text[i] == '\n' || text[i] == '\r') ? ' ' : text[i];
    }
    buf[len] = '\n';
    size_t total = len + 1u;
    size_t at = 0;
    bool locked = false;
    for (int tries = 0; tries < 100 && at < total; ++tries) {
        bool again = false;
        if (!locked) { pthread_mutex_lock(&g_out_lock); locked = true; }
        while (g_out >= 0 && at < total) {
            ssize_t n = send(g_out, buf + at, total - at, MSG_NOSIGNAL | MSG_DONTWAIT);
            if (n > 0) { at += (size_t)n; continue; }
            if (n < 0 && errno == EINTR) continue;
            if (n < 0 && (errno == EAGAIN || errno == EWOULDBLOCK)) { again = true; break; }
            if (n < 0 && errno == ENOTSOCK) {
                n = write(g_out, buf + at, total - at);
                if (n > 0) { at += (size_t)n; continue; }
                if (n < 0 && errno == EINTR) continue;
                if (n < 0 && (errno == EAGAIN || errno == EWOULDBLOCK)) { again = true; break; }
            }
            break;
        }
        bool closed = (g_out < 0);
        if (closed || !again || at >= total) break;
        // Stop early when nothing was written so callers can retry later; once
        // a partial line is written, keep the lock and retry longer to finish it.
        if (at == 0) {
            pthread_mutex_unlock(&g_out_lock);
            locked = false;
            if (tries >= 19) break;
        }
        struct timespec ts = { .tv_sec = 0, .tv_nsec = 10000000L };
        nanosleep(&ts, NULL);
    }
    if (locked) pthread_mutex_unlock(&g_out_lock);
    return at == total;
}

void ish_linux_desk_say(const char *text) {
    (void)ish_linux_tray_say(text);
}

void ish_desktop_open(int32_t fd) {
    pthread_mutex_lock(&g_out_lock);
    g_out = fd;
    pthread_mutex_unlock(&g_out_lock);
    ish_linux_desk_open();
    ish_linux_tray_open();
}

void ish_proc_stop_all(void);

void ish_desktop_close(void) {
    pthread_mutex_lock(&g_out_lock);
    g_out = -1;
    pthread_mutex_unlock(&g_out_lock);
    ish_linux_tray_shutdown();
    ish_linux_desk_shutdown();
    ish_proc_stop_all();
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

// pkg/ui's PointerCursor has no diagonal resize shapes (NWSE/NESW), its Linux
// shell folds numpad keysyms onto standard keys, and it exports no wl_surface,
// wl_pointer, wl_keyboard or xcb_connection_t handle. Both remain no-ops until
// pkg/ui adds those hooks.
void ish_desktop_slant(uint32_t way) { (void)way; }
void ish_desktop_listen(uint32_t on) { (void)on; }

// Opens an existing directory (or a file's parent directory, never executing a
// file) with xdg-open when ui.desktop's Linux stub returns Unsupported.
// Returns 1 if xdg-open was found and spawned, 0 otherwise.
uint32_t ish_linux_open_dir(const uint8_t *path, size_t len) {
    if (!path || len == 0 || len >= PATH_MAX || path[0] != '/' || memchr(path, 0, len)) return 0u;
    char dir[PATH_MAX];
    memcpy(dir, path, len);
    dir[len] = '\0';
    struct stat st;
    if (stat(dir, &st) != 0) return 0u;
    if (!S_ISDIR(st.st_mode)) {
        char *slash = strrchr(dir, '/');
        if (!slash) return 0u;
        if (slash == dir) dir[1] = '\0';
        else *slash = '\0';
        if (stat(dir, &st) != 0 || !S_ISDIR(st.st_mode)) return 0u;
    }
    const char *env_path = getenv("PATH");
    if (!env_path || !env_path[0]) env_path = "/usr/local/bin:/usr/bin:/bin";
    char exe[PATH_MAX];
    bool found = false;
    const char *cur = env_path;
    while (*cur) {
        const char *colon = strchr(cur, ':');
        size_t seg = colon ? (size_t)(colon - cur) : strlen(cur);
        if (seg > 0 && seg + 10u < sizeof exe && cur[0] == '/') {
            memcpy(exe, cur, seg);
            memcpy(exe + seg, "/xdg-open", 10u);
            if (access(exe, X_OK) == 0 && stat(exe, &st) == 0 && S_ISREG(st.st_mode)) {
                found = true;
                break;
            }
        }
        if (!colon) break;
        cur = colon + 1;
    }
    if (!found) return 0u;
    // Double-fork so the launcher is reparented and never leaves a zombie.
    pid_t pid = fork();
    if (pid < 0) return 0u;
    if (pid == 0) {
        (void)setsid();
        pid_t grand = fork();
        if (grand != 0) _exit(grand < 0 ? 127 : 0);
        signal(SIGPIPE, SIG_DFL);
        signal(SIGINT, SIG_DFL);
        signal(SIGTERM, SIG_DFL);
        int devnull = open("/dev/null", O_RDWR);
        if (devnull >= 0) {
            dup2(devnull, STDIN_FILENO);
            dup2(devnull, STDOUT_FILENO);
            dup2(devnull, STDERR_FILENO);
            if (devnull > STDERR_FILENO) close(devnull);
        }
        // Close inherited descriptors >= 3 that lacked O_CLOEXEC (ASCII parse, no libc strtol).
        DIR *dfd = opendir("/proc/self/fd");
        if (dfd) {
            int dir_fd = dirfd(dfd);
            struct dirent *de;
            while ((de = readdir(dfd)) != NULL) {
                const char *s = de->d_name;
                if (!s[0]) continue;
                int fd = 0;
                bool digits = true;
                for (const char *q = s; *q; ++q) {
                    if (*q < '0' || *q > '9' || fd > (INT_MAX - 9) / 10) { digits = false; break; }
                    fd = fd * 10 + (*q - '0');
                }
                if (digits && fd >= 3 && fd != dir_fd) close(fd);
            }
            closedir(dfd);
        } else {
            long max_fd = sysconf(_SC_OPEN_MAX);
            if (max_fd < 0 || max_fd > 4096) max_fd = 4096;
            for (int fd = 3; fd < (int)max_fd; ++fd) close(fd);
        }
        sigset_t none;
        sigemptyset(&none);
        sigprocmask(SIG_SETMASK, &none, NULL);
        char *argv[] = { exe, dir, NULL };
        execve(exe, argv, environ);
        _exit(127);
    }
    int status = 0;
    while (waitpid(pid, &status, 0) < 0 && errno == EINTR) {}
    return (WIFEXITED(status) && WEXITSTATUS(status) == 0) ? 1u : 0u;
}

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
// --- Projector child process primitives (portable ABI with macOS & Windows). ---

enum { ISH_PROC_MAX = 32 };

typedef struct {
    int32_t handle;
    pid_t pid;
    int stdin_fd;
    bool active;
    bool exited;
    bool stopping;
    int32_t exit_code;
} IshProc;

static IshProc g_procs[ISH_PROC_MAX];
static uint32_t g_proc_gen = 1;
static pthread_mutex_t g_proc_lock = PTHREAD_MUTEX_INITIALIZER;

static IshProc *proc_find_locked(int32_t handle) {
    if (handle <= 0) return NULL;
    uint32_t idx = (uint32_t)((handle - 1) & 63);
    if (idx >= ISH_PROC_MAX) return NULL;
    IshProc *p = &g_procs[idx];
    return (p->active && p->handle == handle) ? p : NULL;
}

uint32_t ish_proc_executable(const uint8_t *path, size_t len) {
    if (!path || len == 0 || len >= PATH_MAX || memchr(path, 0, len)) return 0u;
    char buf[PATH_MAX];
    memcpy(buf, path, len);
    buf[len] = '\0';
    return exe_runs(buf) ? 1u : 0u;
}

typedef struct {
    int32_t handle;
    pid_t pid;
} ProcWaitArg;

static void *proc_reap_worker(void *arg) {
    ProcWaitArg *wa = (ProcWaitArg *)arg;
    int32_t handle = wa->handle;
    pid_t pid = wa->pid;
    free(wa);
    int st = 0;
    while (waitpid(pid, &st, 0) < 0 && errno == EINTR) {}
    int32_t code = WIFEXITED(st) ? (int32_t)WEXITSTATUS(st)
                 : (WIFSIGNALED(st) ? (int32_t)(128 + WTERMSIG(st)) : 1);
    bool notify = false;
    int fd_to_close = -1;
    pthread_mutex_lock(&g_proc_lock);
    IshProc *p = proc_find_locked(handle);
    if (p) {
        fd_to_close = p->stdin_fd;
        p->stdin_fd = -1;
        p->exited = true;
        p->exit_code = code;
        if (p->stopping) p->active = false;
        else notify = true;
    }
    pthread_mutex_unlock(&g_proc_lock);
    if (fd_to_close >= 0) close(fd_to_close);
    if (notify) {
        char line[64];
        snprintf(line, sizeof line, "projector-exit %d %d", handle, code);
        desk_say(line);
    }
    return NULL;
}

static void *proc_stop_worker(void *arg) {
    ProcWaitArg *wa = (ProcWaitArg *)arg;
    int32_t handle = wa->handle;
    pid_t pid = wa->pid;
    free(wa);
    struct timespec ts = { .tv_sec = 0, .tv_nsec = 25000000 };
    for (int step = 0; step < 80; step++) {
        bool gone = false;
        pthread_mutex_lock(&g_proc_lock);
        IshProc *q = proc_find_locked(handle);
        gone = (!q || q->exited);
        pthread_mutex_unlock(&g_proc_lock);
        if (gone) return NULL;
        nanosleep(&ts, NULL);
    }
    bool kill_now = false;
    pthread_mutex_lock(&g_proc_lock);
    IshProc *q = proc_find_locked(handle);
    kill_now = (q && !q->exited && q->pid == pid);
    pthread_mutex_unlock(&g_proc_lock);
    if (kill_now) kill(pid, SIGKILL);
    return NULL;
}

static char *dup_kv(const char *k, const uint8_t *v, size_t vlen) {
    size_t klen = strlen(k);
    char *out = malloc(klen + 1u + vlen + 1u);
    if (!out) return NULL;
    memcpy(out, k, klen);
    out[klen] = '=';
    if (vlen > 0) memcpy(out + klen + 1u, v, vlen);
    out[klen + 1u + vlen] = '\0';
    return out;
}

static void proc_free_vec(char **v) {
    if (!v) return;
    for (size_t i = 0; v[i]; i++) free(v[i]);
    free(v);
}

static char **proc_build_env(
    const uint8_t *id, size_t id_len,
    const uint8_t *sock, size_t sock_len,
    const uint8_t *prefs, size_t prefs_len)
{
    size_t count = 0;
    if (environ) while (environ[count]) count++;
    char **envp = calloc(count + 4u, sizeof *envp);
    if (!envp) return NULL;
    size_t out = 0;
    for (size_t i = 0; i < count; i++) {
        const char *e = environ[i];
        if (!strncmp(e, "ISOCAST_ENGINE=", 15)) continue;
        if (!strncmp(e, "ISOCAST_PROJECTOR_ID=", 21)) continue;
        if (sock_len > 0 && !strncmp(e, "ISOCAST_SOCKET=", 15)) continue;
        if (prefs_len > 0 && !strncmp(e, "ISOCAST_UI_PREFS=", 17)) continue;
        if (!strncmp(e, "ISOCAST_", 8)) {
            const char *eq = strchr(e, '=');
            if (eq && eq[1] == '\0') continue;
        }
        envp[out] = strdup(e);
        if (!envp[out]) { proc_free_vec(envp); return NULL; }
        out++;
    }
    if (id_len > 0) {
        envp[out] = dup_kv("ISOCAST_PROJECTOR_ID", id, id_len);
        if (!envp[out]) { proc_free_vec(envp); return NULL; }
        out++;
    }
    if (sock_len > 0) {
        envp[out] = dup_kv("ISOCAST_SOCKET", sock, sock_len);
        if (!envp[out]) { proc_free_vec(envp); return NULL; }
        out++;
    }
    if (prefs_len > 0) {
        envp[out] = dup_kv("ISOCAST_UI_PREFS", prefs, prefs_len);
        if (!envp[out]) { proc_free_vec(envp); return NULL; }
        out++;
    }
    envp[out] = NULL;
    return envp;
}

int32_t ish_proc_spawn(
    const uint8_t *exe, size_t exe_len,
    const uint8_t *args_nul, size_t args_len,
    const uint8_t *id, size_t id_len,
    const uint8_t *socket, size_t socket_len,
    const uint8_t *prefs, size_t prefs_len)
{
    if (!exe || exe_len == 0 || memchr(exe, 0, exe_len)) return 0;
    if ((id_len > 0 && (!id || memchr(id, 0, id_len))) ||
        (socket_len > 0 && (!socket || memchr(socket, 0, socket_len))) ||
        (prefs_len > 0 && (!prefs || memchr(prefs, 0, prefs_len)))) return 0;

    char *exe_s = malloc(exe_len + 1u);
    if (!exe_s) return 0;
    memcpy(exe_s, exe, exe_len);
    exe_s[exe_len] = '\0';

    char *argv_buf[20];
    size_t argc = 0;
    argv_buf[argc++] = exe_s;
    if (args_nul && args_len > 0) {
        size_t pos = 0;
        while (pos < args_len && argc < 19) {
            size_t end = pos;
            while (end < args_len && args_nul[end] != 0) end++;
            size_t part = end - pos;
            char *arg = malloc(part + 1u);
            if (!arg) {
                for (size_t j = 0; j < argc; j++) free(argv_buf[j]);
                return 0;
            }
            if (part > 0) memcpy(arg, args_nul + pos, part);
            arg[part] = '\0';
            argv_buf[argc++] = arg;
            pos = (end < args_len) ? (end + 1u) : args_len;
        }
    }
    argv_buf[argc] = NULL;

    char **envp = proc_build_env(id, id_len, socket, socket_len, prefs, prefs_len);
    if (!envp) {
        for (size_t j = 0; j < argc; j++) free(argv_buf[j]);
        return 0;
    }

    int sv[2] = { -1, -1 };
    if (socketpair(AF_UNIX, SOCK_STREAM | SOCK_CLOEXEC, 0, sv) != 0) {
        proc_free_vec(envp);
        for (size_t j = 0; j < argc; j++) free(argv_buf[j]);
        return 0;
    }
    fcntl(sv[1], F_SETFL, fcntl(sv[1], F_GETFL) | O_NONBLOCK);

    pid_t pid = fork();
    if (pid < 0) {
        close(sv[0]); close(sv[1]);
        proc_free_vec(envp);
        for (size_t j = 0; j < argc; j++) free(argv_buf[j]);
        return 0;
    }
    if (pid == 0) {
        close(sv[1]);
        if (dup2(sv[0], 0) < 0) _exit(127);
        if (sv[0] > 2) close(sv[0]);
        int devnull = open("/dev/null", O_WRONLY);
        if (devnull >= 0) {
            dup2(devnull, 1);
            if (devnull > 2) close(devnull);
        }
        // Close any inherited descriptors >= 3 that lacked O_CLOEXEC.
        DIR *dfd = opendir("/proc/self/fd");
        if (dfd) {
            int dir_fd = dirfd(dfd);
            struct dirent *de;
            while ((de = readdir(dfd)) != NULL) {
                char *end = NULL;
                long fd = strtol(de->d_name, &end, 10);
                if (end && *end == '\0' && fd >= 3 && fd != dir_fd) close((int)fd);
            }
            closedir(dfd);
        } else {
            long max_fd = sysconf(_SC_OPEN_MAX);
            if (max_fd < 0 || max_fd > 4096) max_fd = 4096;
            for (int fd = 3; fd < (int)max_fd; fd++) close(fd);
        }
        sigset_t none;
        sigemptyset(&none);
        sigprocmask(SIG_SETMASK, &none, NULL);
        execve(exe_s, argv_buf, envp);
        _exit(127);
    }

    close(sv[0]);
    proc_free_vec(envp);
    for (size_t j = 0; j < argc; j++) free(argv_buf[j]);

    int32_t handle = 0;
    pthread_mutex_lock(&g_proc_lock);
    for (uint32_t i = 0; i < ISH_PROC_MAX; i++) {
        if (!g_procs[i].active) {
            uint32_t gen = g_proc_gen++;
            if (gen == 0 || gen >= 0x1000000u) { gen = 1; g_proc_gen = 2; }
            handle = (int32_t)((gen << 6) | i) + 1;
            g_procs[i] = (IshProc){
                .handle = handle,
                .pid = pid,
                .stdin_fd = sv[1],
                .active = true,
                .exited = false,
                .stopping = false,
                .exit_code = 0,
            };
            break;
        }
    }
    pthread_mutex_unlock(&g_proc_lock);
    if (handle == 0) {
        close(sv[1]);
        kill(pid, SIGKILL);
        int st = 0;
        while (waitpid(pid, &st, 0) < 0 && errno == EINTR) {}
        return 0;
    }

    ProcWaitArg *wa = malloc(sizeof *wa);
    if (wa) {
        wa->handle = handle;
        wa->pid = pid;
        pthread_t th;
        pthread_attr_t attr;
        pthread_attr_init(&attr);
        pthread_attr_setdetachstate(&attr, PTHREAD_CREATE_DETACHED);
        if (pthread_create(&th, &attr, proc_reap_worker, wa) != 0) free(wa);
        pthread_attr_destroy(&attr);
    }
    return handle;
}

uint32_t ish_proc_write(int32_t handle, const uint8_t *data, size_t len) {
    if (handle <= 0 || (!data && len > 0)) return 0u;
    if (len == 0) return 1u;
    pthread_mutex_lock(&g_proc_lock);
    IshProc *p = proc_find_locked(handle);
    int fd = (p && !p->exited && !p->stopping) ? p->stdin_fd : -1;
    size_t at = 0;
    bool ok = (fd >= 0);
    while (ok && at < len) {
        ssize_t n = send(fd, data + at, len - at, MSG_NOSIGNAL | MSG_DONTWAIT);
        if (n > 0) at += (size_t)n;
        else if (n < 0 && errno == EINTR) continue;
        else ok = false;
    }
    pthread_mutex_unlock(&g_proc_lock);
    return ok ? 1u : 0u;
}

int32_t ish_proc_poll_exit(int32_t handle) {
    if (handle <= 0) return -1;
    int32_t result = -1;
    pthread_mutex_lock(&g_proc_lock);
    IshProc *p = proc_find_locked(handle);
    if (p && p->exited) {
        result = p->exit_code;
        p->active = false;
    }
    pthread_mutex_unlock(&g_proc_lock);
    return result;
}

void ish_proc_stop(int32_t handle) {
    if (handle <= 0) return;
    int fd = -1;
    pid_t pid = 0;
    bool already_exited = false;
    pthread_mutex_lock(&g_proc_lock);
    IshProc *p = proc_find_locked(handle);
    if (p) {
        fd = p->stdin_fd;
        p->stdin_fd = -1;
        p->stopping = true;
        pid = p->pid;
        already_exited = p->exited;
        if (already_exited) p->active = false;
    }
    pthread_mutex_unlock(&g_proc_lock);
    if (fd >= 0) close(fd);
    if (pid > 0 && !already_exited) {
        ProcWaitArg *wa = malloc(sizeof *wa);
        if (wa) {
            wa->handle = handle;
            wa->pid = pid;
            pthread_t th;
            pthread_attr_t attr;
            pthread_attr_init(&attr);
            pthread_attr_setdetachstate(&attr, PTHREAD_CREATE_DETACHED);
            if (pthread_create(&th, &attr, proc_stop_worker, wa) != 0) free(wa);
            pthread_attr_destroy(&attr);
        }
    }
}

void ish_proc_stop_all(void) {
    int fds[ISH_PROC_MAX];
    size_t nfds = 0;
    pthread_mutex_lock(&g_proc_lock);
    for (uint32_t i = 0; i < ISH_PROC_MAX; i++) {
        if (!g_procs[i].active) continue;
        g_procs[i].stopping = true;
        if (g_procs[i].stdin_fd >= 0) {
            fds[nfds++] = g_procs[i].stdin_fd;
            g_procs[i].stdin_fd = -1;
        }
        if (g_procs[i].exited) g_procs[i].active = false;
    }
    pthread_mutex_unlock(&g_proc_lock);
    for (size_t i = 0; i < nfds; i++) close(fds[i]);

    struct timespec ts = { .tv_sec = 0, .tv_nsec = 25000000 };
    for (int step = 0; step < 80; step++) {
        bool any = false;
        pthread_mutex_lock(&g_proc_lock);
        for (uint32_t i = 0; i < ISH_PROC_MAX; i++) {
            if (g_procs[i].active && !g_procs[i].exited) { any = true; break; }
        }
        pthread_mutex_unlock(&g_proc_lock);
        if (!any) return;
        nanosleep(&ts, NULL);
    }

    pthread_mutex_lock(&g_proc_lock);
    for (uint32_t i = 0; i < ISH_PROC_MAX; i++) {
        if (g_procs[i].active && !g_procs[i].exited && g_procs[i].pid > 0) {
            kill(g_procs[i].pid, SIGKILL);
        }
    }
    pthread_mutex_unlock(&g_proc_lock);
}

int32_t ish_desktop_tz_offset(int64_t unix_sec) {
    time_t t = (time_t)unix_sec;
    struct tm lt;
    if (!localtime_r(&t, &lt)) return 0;
    return (int32_t)lt.tm_gmtoff;
}
