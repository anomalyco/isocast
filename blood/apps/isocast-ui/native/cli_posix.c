// Nonblocking stdin/stdout/stderr child runner for the bundled isocast CLI.
// Shared by macOS and Linux. Strips local-engine selectors and sets
// ISOCAST_NO_AUTOSTART=1 so remote operations can never launch isocastd.
#if !defined(__APPLE__) && !defined(_GNU_SOURCE)
#define _GNU_SOURCE
#endif
#include <errno.h>
#include <fcntl.h>
#include <pthread.h>
#include <signal.h>
#include <stdbool.h>
#include <stdint.h>
#include <stdlib.h>
#include <string.h>
#include <sys/socket.h>
#include <sys/types.h>
#include <sys/wait.h>
#include <time.h>
#include <unistd.h>

#if defined(__APPLE__)
#include <crt_externs.h>
#include <spawn.h>
#else
#include <sys/resource.h>
#include <sys/syscall.h>
extern char **environ;
#endif

#define ISH_CLI_MAX 16u
#define ISH_CLI_ARGS_MAX 32u

typedef struct {
    int32_t handle;
    pid_t pid;
    int in_wr;
    int out_rd;
    int err_rd;
    bool active;
    bool stopping;
    bool exited;
    int32_t exit_code;
} IshCli;

static pthread_mutex_t g_cli_lock = PTHREAD_MUTEX_INITIALIZER;
static IshCli g_cli[ISH_CLI_MAX];
static uint32_t g_cli_gen = 1u;

static int32_t cli_status_code(int st) {
    if (WIFEXITED(st)) return (int32_t)(WEXITSTATUS(st) & 0xff);
    if (WIFSIGNALED(st)) return (int32_t)(128 + (WTERMSIG(st) & 0x7f));
    return 1;
}

static IshCli *cli_find_locked(int32_t handle) {
    if (handle <= 0) return NULL;
    uint32_t idx = (uint32_t)(handle - 1) & 0x3fu;
    if (idx >= ISH_CLI_MAX) return NULL;
    IshCli *c = &g_cli[idx];
    if (!c->active || c->handle != handle) return NULL;
    return c;
}

static void cli_free_vec(char **v) {
    if (!v) return;
    for (size_t i = 0; v[i]; i++) free(v[i]);
    free(v);
}

static char **cli_build_env(void) {
#if defined(__APPLE__)
    char **src = *_NSGetEnviron();
#else
    char **src = environ;
#endif
    size_t count = 0;
    if (src) while (src[count]) count++;
    char **envp = calloc(count + 2u, sizeof *envp);
    if (!envp) return NULL;
    size_t out = 0;
    for (size_t i = 0; i < count; i++) {
        const char *e = src[i];
        if (!strncmp(e, "ISOCAST_ENGINE=", 15)) continue;
        if (!strncmp(e, "ISOCAST_SOCKET=", 15)) continue;
        if (!strncmp(e, "ISOCAST_DAEMON=", 15)) continue;
        if (!strncmp(e, "ISOCAST_PROJECTOR_ID=", 21)) continue;
        if (!strncmp(e, "ISOCAST_NO_AUTOSTART=", 21)) continue;
        if (!strncmp(e, "ISOCAST_", 8)) {
            const char *eq = strchr(e, '=');
            if (eq && eq[1] == '\0') continue;
        }
        envp[out] = strdup(e);
        if (!envp[out]) { cli_free_vec(envp); return NULL; }
        out++;
    }
    envp[out] = strdup("ISOCAST_NO_AUTOSTART=1");
    if (!envp[out]) { cli_free_vec(envp); return NULL; }
    out++;
    envp[out] = NULL;
    return envp;
}

#if defined(__APPLE__)
static bool cli_set_cloexec(int fd) {
    int f = fcntl(fd, F_GETFD);
    return f >= 0 && fcntl(fd, F_SETFD, f | FD_CLOEXEC) == 0;
}
#endif

static bool cli_set_nonblock(int fd) {
    int f = fcntl(fd, F_GETFL);
    return f >= 0 && fcntl(fd, F_SETFL, f | O_NONBLOCK) == 0;
}

static bool cli_make_pipe(int p[2]) {
#if defined(__APPLE__)
    if (pipe(p) != 0) return false;
    if (!cli_set_cloexec(p[0]) || !cli_set_cloexec(p[1])) {
        close(p[0]); close(p[1]);
        return false;
    }
    return true;
#else
    return pipe2(p, O_CLOEXEC) == 0;
#endif
}

static bool cli_make_stdin(int p[2]) {
    // Use a Unix stream pair so send(..., MSG_NOSIGNAL) (Linux) or
    // F_SETNOSIGPIPE (macOS) never raises SIGPIPE if the child exits early.
#if defined(__APPLE__)
    if (socketpair(AF_UNIX, SOCK_STREAM, 0, p) != 0) return false;
    if (!cli_set_cloexec(p[0]) || !cli_set_cloexec(p[1])) {
        close(p[0]); close(p[1]);
        return false;
    }
    if (fcntl(p[1], F_SETNOSIGPIPE, 1) != 0) {
        close(p[0]); close(p[1]);
        return false;
    }
    return true;
#else
    return socketpair(AF_UNIX, SOCK_STREAM | SOCK_CLOEXEC, 0, p) == 0;
#endif
}

// Move a child-side descriptor to >= 3 so dup2 onto 0/1/2 can never clobber a
// sibling pipe end or become a no-op that leaves FD_CLOEXEC set.
static bool cli_above_stdio(int *fd) {
    if (!fd || *fd < 0) return false;
    if (*fd >= 3) return true;
    int hi = fcntl(*fd, F_DUPFD_CLOEXEC, 3);
    if (hi < 3) return false;
    close(*fd);
    *fd = hi;
    return true;
}

static void cli_reap_locked(IshCli *c) {
    if (!c || c->exited || c->pid <= 0) return;
    int st = 0;
    pid_t r;
    do { r = waitpid(c->pid, &st, WNOHANG); } while (r < 0 && errno == EINTR);
    if (r == c->pid) {
        c->exited = true;
        c->exit_code = cli_status_code(st);
        c->pid = 0;
    } else if (r < 0 && errno == ECHILD) {
        c->exited = true;
        c->exit_code = 1;
        c->pid = 0;
    }
}

typedef struct { int32_t handle; pid_t pid; } CliStopArg;

static void *cli_stop_worker(void *arg) {
    CliStopArg *sa = (CliStopArg *)arg;
    int32_t handle = sa->handle;
    pid_t pid = sa->pid;
    free(sa);
    struct timespec ts = { .tv_sec = 0, .tv_nsec = 20000000 };
    for (int step = 0; step < 50; step++) {
        pthread_mutex_lock(&g_cli_lock);
        IshCli *c = cli_find_locked(handle);
        if (c && c->pid == pid) cli_reap_locked(c);
        bool done = (!c || c->exited || c->pid != pid);
        if (c && c->stopping && c->exited) c->active = false;
        pthread_mutex_unlock(&g_cli_lock);
        if (done) return NULL;
        nanosleep(&ts, NULL);
    }
    pthread_mutex_lock(&g_cli_lock);
    IshCli *c = cli_find_locked(handle);
    if (c && !c->exited && c->pid == pid) {
        (void)kill(pid, SIGKILL);
        int st = 0;
        pid_t r;
        do { r = waitpid(pid, &st, 0); } while (r < 0 && errno == EINTR);
        c->exited = true;
        c->exit_code = (r == pid) ? cli_status_code(st) : 1;
        c->pid = 0;
        if (c->stopping) c->active = false;
    }
    pthread_mutex_unlock(&g_cli_lock);
    return NULL;
}

int32_t ish_cli_spawn(
    const uint8_t *exe, size_t exe_len,
    const uint8_t *args_nul, size_t args_len)
{
    if (!exe || exe_len == 0 || memchr(exe, 0, exe_len)) return 0;
    char *exe_s = malloc(exe_len + 1u);
    if (!exe_s) return 0;
    memcpy(exe_s, exe, exe_len);
    exe_s[exe_len] = '\0';

    char *argv_buf[ISH_CLI_ARGS_MAX + 2u];
    size_t argc = 0;
    argv_buf[argc++] = exe_s;
    if (args_nul && args_len > 0) {
        size_t pos = 0;
        while (pos < args_len) {
            if (argc > ISH_CLI_ARGS_MAX) {
                for (size_t j = 0; j < argc; j++) free(argv_buf[j]);
                return 0;
            }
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

    char **envp = cli_build_env();
    if (!envp) {
        for (size_t j = 0; j < argc; j++) free(argv_buf[j]);
        return 0;
    }

    int in_p[2] = { -1, -1 };
    int out_p[2] = { -1, -1 };
    int err_p[2] = { -1, -1 };
    if (!cli_make_stdin(in_p) || !cli_make_pipe(out_p) || !cli_make_pipe(err_p)) {
        if (in_p[0] >= 0) { close(in_p[0]); close(in_p[1]); }
        if (out_p[0] >= 0) { close(out_p[0]); close(out_p[1]); }
        if (err_p[0] >= 0) { close(err_p[0]); close(err_p[1]); }
        cli_free_vec(envp);
        for (size_t j = 0; j < argc; j++) free(argv_buf[j]);
        return 0;
    }
    if (!cli_above_stdio(&in_p[0]) || !cli_above_stdio(&out_p[1]) || !cli_above_stdio(&err_p[1]) ||
        !cli_set_nonblock(in_p[1]) || !cli_set_nonblock(out_p[0]) || !cli_set_nonblock(err_p[0])) {
        close(in_p[0]); close(in_p[1]);
        close(out_p[0]); close(out_p[1]);
        close(err_p[0]); close(err_p[1]);
        cli_free_vec(envp);
        for (size_t j = 0; j < argc; j++) free(argv_buf[j]);
        return 0;
    }

    pid_t pid = -1;
#if defined(__APPLE__)
    posix_spawnattr_t attr;
    posix_spawn_file_actions_t files;
    bool have_attr = (posix_spawnattr_init(&attr) == 0);
    bool ok = have_attr;
    bool have_files = false;
    if (ok) {
        have_files = (posix_spawn_file_actions_init(&files) == 0);
        ok = have_files;
    }
    if (ok) {
        sigset_t none, all;
        sigemptyset(&none);
        sigfillset(&all);
        ok = (posix_spawnattr_setsigmask(&attr, &none) == 0) &&
             (posix_spawnattr_setsigdefault(&attr, &all) == 0) &&
             (posix_spawnattr_setflags(&attr, POSIX_SPAWN_CLOEXEC_DEFAULT | POSIX_SPAWN_SETSIGMASK | POSIX_SPAWN_SETSIGDEF) == 0) &&
             (posix_spawn_file_actions_adddup2(&files, in_p[0], 0) == 0) &&
             (posix_spawn_file_actions_adddup2(&files, out_p[1], 1) == 0) &&
             (posix_spawn_file_actions_adddup2(&files, err_p[1], 2) == 0) &&
             (posix_spawn(&pid, exe_s, &files, &attr, argv_buf, envp) == 0);
    }
    if (have_files) posix_spawn_file_actions_destroy(&files);
    if (have_attr) posix_spawnattr_destroy(&attr);
    if (!ok) pid = -1;
#else
    // Query the descriptor limit in the parent so the child only invokes
    // async-signal-safe syscalls between fork and execve.
    int max_fd = 65536;
    struct rlimit rl;
    if (getrlimit(RLIMIT_NOFILE, &rl) == 0 && rl.rlim_cur != RLIM_INFINITY) {
        max_fd = (rl.rlim_cur > 1048576u) ? 1048576 : (int)rl.rlim_cur;
    } else {
        long sc = sysconf(_SC_OPEN_MAX);
        if (sc > 0) max_fd = (sc > 1048576L) ? 1048576 : (int)sc;
    }
    pid = fork();
    if (pid == 0) {
        // in_p[0], out_p[1], err_p[1] are all >= 3, so dup2 clears FD_CLOEXEC
        // and cannot overwrite another child-side descriptor.
        if (dup2(in_p[0], 0) < 0) _exit(127);
        if (dup2(out_p[1], 1) < 0) _exit(127);
        if (dup2(err_p[1], 2) < 0) _exit(127);
        bool closed_all = false;
#if defined(SYS_close_range)
        if (syscall(SYS_close_range, 3u, ~0u, 0u) == 0) closed_all = true;
#endif
        if (!closed_all) {
            for (int fd = 3; fd < max_fd; fd++) close(fd);
        }
        sigset_t none;
        sigemptyset(&none);
        sigprocmask(SIG_SETMASK, &none, NULL);
        struct sigaction sa;
        memset(&sa, 0, sizeof sa);
        sa.sa_handler = SIG_DFL;
        sigemptyset(&sa.sa_mask);
        (void)sigaction(SIGTERM, &sa, NULL);
        (void)sigaction(SIGINT, &sa, NULL);
        (void)sigaction(SIGPIPE, &sa, NULL);
        execve(exe_s, argv_buf, envp);
        _exit(127);
    }
#endif

    close(in_p[0]);
    close(out_p[1]);
    close(err_p[1]);
    cli_free_vec(envp);
    for (size_t j = 0; j < argc; j++) free(argv_buf[j]);

    if (pid <= 0) {
        close(in_p[1]); close(out_p[0]); close(err_p[0]);
        return 0;
    }

    int32_t handle = 0;
    pthread_mutex_lock(&g_cli_lock);
    for (uint32_t i = 0; i < ISH_CLI_MAX; i++) {
        if (!g_cli[i].active) {
            uint32_t gen = g_cli_gen++;
            if (gen == 0 || gen >= 0x1000000u) { gen = 1u; g_cli_gen = 2u; }
            handle = (int32_t)((gen << 6) | i) + 1;
            g_cli[i] = (IshCli){
                .handle = handle,
                .pid = pid,
                .in_wr = in_p[1],
                .out_rd = out_p[0],
                .err_rd = err_p[0],
                .active = true,
                .stopping = false,
                .exited = false,
                .exit_code = 0,
            };
            break;
        }
    }
    pthread_mutex_unlock(&g_cli_lock);
    if (handle == 0) {
        close(in_p[1]); close(out_p[0]); close(err_p[0]);
        (void)kill(pid, SIGKILL);
        int st = 0;
        while (waitpid(pid, &st, 0) < 0 && errno == EINTR) {}
        return 0;
    }
    return handle;
}

int32_t ish_cli_fd(int32_t handle) {
    int32_t fd = -1;
    pthread_mutex_lock(&g_cli_lock);
    IshCli *c = cli_find_locked(handle);
    if (c && !c->stopping) fd = c->out_rd;
    pthread_mutex_unlock(&g_cli_lock);
    return fd;
}

int32_t ish_cli_write(int32_t handle, const uint8_t *data, size_t len) {
    if (handle <= 0 || (!data && len > 0)) return -1;
    if (len == 0) return 0;
    size_t want = len > 65536u ? 65536u : len;
    pthread_mutex_lock(&g_cli_lock);
    IshCli *c = cli_find_locked(handle);
    int fd = (c && !c->stopping) ? c->in_wr : -1;
    int32_t res = -1;
    if (fd >= 0) {
        for (;;) {
#if defined(__APPLE__)
            ssize_t n = send(fd, data, want, MSG_DONTWAIT);
#else
            ssize_t n = send(fd, data, want, MSG_NOSIGNAL | MSG_DONTWAIT);
#endif
            if (n >= 0) { res = (int32_t)n; break; }
            if (errno == EINTR) continue;
            res = (errno == EAGAIN || errno == EWOULDBLOCK) ? -2 : -1;
            break;
        }
    }
    pthread_mutex_unlock(&g_cli_lock);
    return res;
}

void ish_cli_close_in(int32_t handle) {
    int fd = -1;
    pthread_mutex_lock(&g_cli_lock);
    IshCli *c = cli_find_locked(handle);
    if (c && c->in_wr >= 0) { fd = c->in_wr; c->in_wr = -1; }
    pthread_mutex_unlock(&g_cli_lock);
    if (fd >= 0) close(fd);
}

int32_t ish_cli_read(int32_t handle, uint32_t which, uint8_t *buf, size_t cap) {
    if (handle <= 0 || !buf || cap == 0 || which > 1u) return -1;
    size_t want = cap > 65536u ? 65536u : cap;
    pthread_mutex_lock(&g_cli_lock);
    IshCli *c = cli_find_locked(handle);
    int fd = (c && !c->stopping) ? (which == 0u ? c->out_rd : c->err_rd) : -1;
    int32_t res = -1;
    if (fd >= 0) {
        for (;;) {
            ssize_t n = read(fd, buf, want);
            if (n >= 0) { res = (int32_t)n; break; }
            if (errno == EINTR) continue;
            res = (errno == EAGAIN || errno == EWOULDBLOCK) ? -2 : -1;
            break;
        }
    }
    pthread_mutex_unlock(&g_cli_lock);
    return res;
}

int32_t ish_cli_poll(int32_t handle) {
    int32_t res = -2;
    pthread_mutex_lock(&g_cli_lock);
    IshCli *c = cli_find_locked(handle);
    if (c && !c->stopping) {
        cli_reap_locked(c);
        res = c->exited ? c->exit_code : -1;
    }
    pthread_mutex_unlock(&g_cli_lock);
    return res;
}

void ish_cli_stop(int32_t handle) {
    if (handle <= 0) return;
    int fds[3] = { -1, -1, -1 };
    pid_t pid = 0;
    bool need_wait = false;
    pthread_mutex_lock(&g_cli_lock);
    IshCli *c = cli_find_locked(handle);
    if (c && !c->stopping) {
        fds[0] = c->in_wr; c->in_wr = -1;
        fds[1] = c->out_rd; c->out_rd = -1;
        fds[2] = c->err_rd; c->err_rd = -1;
        c->stopping = true;
        cli_reap_locked(c);
        if (c->exited) {
            c->active = false;
        } else {
            pid = c->pid;
            (void)kill(pid, SIGTERM);
            need_wait = true;
        }
    }
    pthread_mutex_unlock(&g_cli_lock);
    for (int i = 0; i < 3; i++) if (fds[i] >= 0) close(fds[i]);
    if (!need_wait || pid <= 0) return;

    CliStopArg *sa = malloc(sizeof *sa);
    if (sa) {
        sa->handle = handle;
        sa->pid = pid;
        pthread_t th;
        pthread_attr_t attr;
        pthread_attr_init(&attr);
        pthread_attr_setdetachstate(&attr, PTHREAD_CREATE_DETACHED);
        if (pthread_create(&th, &attr, cli_stop_worker, sa) == 0) {
            pthread_attr_destroy(&attr);
            return;
        }
        pthread_attr_destroy(&attr);
        free(sa);
    }
    pthread_mutex_lock(&g_cli_lock);
    c = cli_find_locked(handle);
    if (c && !c->exited && c->pid == pid) {
        (void)kill(pid, SIGKILL);
        int st = 0;
        while (waitpid(pid, &st, 0) < 0 && errno == EINTR) {}
        c->exited = true;
        c->pid = 0;
        c->active = false;
    }
    pthread_mutex_unlock(&g_cli_lock);
}

void ish_cli_stop_all(void) {
    int fds[ISH_CLI_MAX * 3u];
    size_t nfds = 0;
    pthread_mutex_lock(&g_cli_lock);
    for (uint32_t i = 0; i < ISH_CLI_MAX; i++) {
        IshCli *c = &g_cli[i];
        if (!c->active) continue;
        c->stopping = true;
        if (c->in_wr >= 0) { fds[nfds++] = c->in_wr; c->in_wr = -1; }
        if (c->out_rd >= 0) { fds[nfds++] = c->out_rd; c->out_rd = -1; }
        if (c->err_rd >= 0) { fds[nfds++] = c->err_rd; c->err_rd = -1; }
        cli_reap_locked(c);
        if (c->exited) c->active = false;
        else if (c->pid > 0) (void)kill(c->pid, SIGTERM);
    }
    pthread_mutex_unlock(&g_cli_lock);
    for (size_t i = 0; i < nfds; i++) close(fds[i]);

    struct timespec ts = { .tv_sec = 0, .tv_nsec = 20000000 };
    for (int step = 0; step < 50; step++) {
        bool any = false;
        pthread_mutex_lock(&g_cli_lock);
        for (uint32_t i = 0; i < ISH_CLI_MAX; i++) {
            IshCli *c = &g_cli[i];
            if (!c->active) continue;
            cli_reap_locked(c);
            if (c->exited) c->active = false;
            else any = true;
        }
        pthread_mutex_unlock(&g_cli_lock);
        if (!any) return;
        nanosleep(&ts, NULL);
    }
    pthread_mutex_lock(&g_cli_lock);
    for (uint32_t i = 0; i < ISH_CLI_MAX; i++) {
        IshCli *c = &g_cli[i];
        if (!c->active) continue;
        if (!c->exited && c->pid > 0) {
            (void)kill(c->pid, SIGKILL);
            int st = 0;
            while (waitpid(c->pid, &st, 0) < 0 && errno == EINTR) {}
        }
        c->exited = true;
        c->pid = 0;
        c->active = false;
    }
    pthread_mutex_unlock(&g_cli_lock);
}
