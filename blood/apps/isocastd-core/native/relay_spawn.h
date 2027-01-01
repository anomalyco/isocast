// Shared POSIX native stderr relay launcher and supervisor for macOS and Linux.
// Always launches `self --native-log-relay` (unless ISOCAST_LOG_RELAY overrides
// it), ignoring any sibling binary that requires an fd-3 seed socket. Ignores
// SIGPIPE before redirecting STDERR_FILENO, keeps a copy of original stderr for
// fatal errors, and supervises the relay on a dedicated thread so unexpected
// exits immediately silence stderr, record last_warning, and restart with the
// next generation number.
#ifndef ISOCAST_RELAY_SPAWN_H
#define ISOCAST_RELAY_SPAWN_H

#include <dirent.h>
#include <errno.h>
#include <fcntl.h>
#include <limits.h>
#include <pthread.h>
#include <signal.h>
#include <spawn.h>
#include <stdbool.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/resource.h>
#include <sys/stat.h>
#include <sys/wait.h>
#include <time.h>
#include <unistd.h>

extern char **environ;

static pthread_mutex_t iso_relay_mu = PTHREAD_MUTEX_INITIALIZER;
static pid_t iso_relay_pid = 0;
static bool iso_relay_running = false;
static bool iso_relay_configured = false;
static bool iso_relay_stopping = false;
static uint64_t iso_relay_gen = 0;
static uint64_t iso_relay_exits = 0;
static uint64_t iso_relay_restarts = 0;
static int iso_orig_stderr = -1;
static char iso_relay_launch[128] = {0};
static char iso_relay_folder[PATH_MAX] = {0};
static char iso_relay_exe_path[PATH_MAX] = {0};
static char iso_relay_warning[256] = {0};

static int iso_dup_ge4(int fd) {
    if (fd < 0) return -1;
    if (fd >= 4) return fd;
    int next = fcntl(fd, F_DUPFD_CLOEXEC, 4);
    close(fd);
    return next;
}

static void iso_silence_stderr(void) {
    int null_fd = open("/dev/null", O_WRONLY | O_CLOEXEC);
    if (null_fd >= 0) {
        (void)dup2(null_fd, STDERR_FILENO);
        close(null_fd);
    }
}

static bool iso_json_esc(char *dst, size_t cap, size_t *pos, const char *src, size_t n) {
    for (size_t i = 0; i < n; ++i) {
        unsigned char c = (unsigned char)src[i];
        const char *rep = NULL;
        char esc[8];
        if (c == '"') rep = "\\\"";
        else if (c == '\\') rep = "\\\\";
        else if (c == '\b') rep = "\\b";
        else if (c == '\f') rep = "\\f";
        else if (c == '\n') rep = "\\n";
        else if (c == '\r') rep = "\\r";
        else if (c == '\t') rep = "\\t";
        else if (c < 0x20) {
            snprintf(esc, sizeof esc, "\\u%04x", (unsigned)c);
            rep = esc;
        }
        if (rep) {
            size_t rlen = strlen(rep);
            if (*pos + rlen >= cap) return false;
            memcpy(dst + *pos, rep, rlen);
            *pos += rlen;
        } else {
            if (*pos + 1 >= cap) return false;
            dst[(*pos)++] = (char)c;
        }
    }
    dst[*pos] = '\0';
    return true;
}

// Always launch the daemon's own `--native-log-relay` mode unless explicitly
// overridden via ISOCAST_LOG_RELAY (ignoring any sibling `isocast-log-relay`
// binary, which requires a seed datagram socket on fd 3).
static bool iso_resolve_relay_exe(const char *self_exe, char *out, size_t cap) {
    const char *override = getenv("ISOCAST_LOG_RELAY");
    const char *pick = (override && override[0] && strcmp(override, "self") != 0) ? override : self_exe;
    size_t len = strlen(pick);
    if (!len || len >= cap) return false;
    memcpy(out, pick, len + 1);
    return true;
}

// Caller holds iso_relay_mu.
static bool iso_relay_spawn_gen_locked(uint64_t generation) {
    char relay_exe[PATH_MAX];
    if (!iso_resolve_relay_exe(iso_relay_exe_path, relay_exe, sizeof relay_exe)) return false;

    char ctx[PATH_MAX * 2 + 512];
    size_t pos = 0;
    const char *p0 = "ISOCAST_NATIVE_RELAY={\"folder\":\"";
    size_t p0len = strlen(p0);
    if (p0len >= sizeof ctx) return false;
    memcpy(ctx, p0, p0len);
    pos = p0len;
    if (!iso_json_esc(ctx, sizeof ctx, &pos, iso_relay_folder, strlen(iso_relay_folder))) return false;
    int tail = snprintf(
        ctx + pos, sizeof ctx - pos,
        "\",\"launch\":\"%s\",\"process\":\"isocastd\",\"pid\":%ld,\"generation\":%llu,\"boot_pending\":false}",
        iso_relay_launch, (long)getpid(), (unsigned long long)generation
    );
    if (tail <= 0 || pos + (size_t)tail >= sizeof ctx) return false;

    int pfd[2];
#ifdef __linux__
    if (pipe2(pfd, O_CLOEXEC) != 0) return false;
#else
    if (pipe(pfd) != 0) return false;
    (void)fcntl(pfd[0], F_SETFD, FD_CLOEXEC);
    (void)fcntl(pfd[1], F_SETFD, FD_CLOEXEC);
#endif
    int pipe_r = iso_dup_ge4(pfd[0]);
    int pipe_w = iso_dup_ge4(pfd[1]);
    int devnull = iso_dup_ge4(open("/dev/null", O_WRONLY | O_CLOEXEC));
    if (pipe_r < 0 || pipe_w < 0 || devnull < 0) {
        if (pipe_r >= 0) close(pipe_r);
        if (pipe_w >= 0) close(pipe_w);
        if (devnull >= 0) close(devnull);
        return false;
    }

    size_t env_count = 0;
    if (environ) {
        while (environ[env_count]) ++env_count;
    }
    char **envp = (char **)calloc(env_count + 2, sizeof(char *));
    if (!envp) {
        close(pipe_r);
        close(pipe_w);
        close(devnull);
        return false;
    }
    size_t out_env = 0;
    for (size_t i = 0; i < env_count; ++i) {
        if (strncmp(environ[i], "ISOCAST_NATIVE_RELAY=", 21) == 0) continue;
        envp[out_env++] = environ[i];
    }
    envp[out_env++] = ctx;
    envp[out_env] = NULL;

    char arg_flag[] = "--native-log-relay";
    char *argv[3] = { relay_exe, arg_flag, NULL };

    posix_spawn_file_actions_t actions;
    posix_spawnattr_t attr;
    if (posix_spawn_file_actions_init(&actions) != 0) {
        free(envp);
        close(pipe_r);
        close(pipe_w);
        close(devnull);
        return false;
    }
    if (posix_spawnattr_init(&attr) != 0) {
        posix_spawn_file_actions_destroy(&actions);
        free(envp);
        close(pipe_r);
        close(pipe_w);
        close(devnull);
        return false;
    }

    sigset_t all_sigs, no_sigs;
    sigfillset(&all_sigs);
    sigemptyset(&no_sigs);
    short flags = POSIX_SPAWN_SETPGROUP | POSIX_SPAWN_SETSIGDEF | POSIX_SPAWN_SETSIGMASK;
#ifdef __APPLE__
    flags |= POSIX_SPAWN_CLOEXEC_DEFAULT;
#endif

    pid_t pid = 0;
    int rc = posix_spawn_file_actions_adddup2(&actions, pipe_r, STDIN_FILENO)
          || posix_spawn_file_actions_adddup2(&actions, devnull, STDOUT_FILENO)
          || posix_spawn_file_actions_adddup2(&actions, devnull, STDERR_FILENO)
          || posix_spawnattr_setflags(&attr, flags)
          || posix_spawnattr_setpgroup(&attr, 0)
          || posix_spawnattr_setsigdefault(&attr, &all_sigs)
          || posix_spawnattr_setsigmask(&attr, &no_sigs)
          || posix_spawn(&pid, relay_exe, &actions, &attr, argv, envp);

    posix_spawnattr_destroy(&attr);
    posix_spawn_file_actions_destroy(&actions);
    free(envp);
    close(pipe_r);
    close(devnull);

    if (rc != 0 || pid <= 0) {
        close(pipe_w);
        return false;
    }

    int fl = fcntl(pipe_w, F_GETFL, 0);
    if (fl >= 0) (void)fcntl(pipe_w, F_SETFL, fl | O_NONBLOCK);
    if (dup2(pipe_w, STDERR_FILENO) < 0) {
        close(pipe_w);
        kill(pid, SIGKILL);
        int st = 0;
        while (waitpid(pid, &st, 0) < 0 && errno == EINTR) {}
        return false;
    }
    close(pipe_w);
    iso_relay_pid = pid;
    iso_relay_running = true;
    return true;
}

static void *iso_relay_supervisor_main(void *unused) {
    (void)unused;
    for (;;) {
        pthread_mutex_lock(&iso_relay_mu);
        pid_t pid = iso_relay_pid;
        bool stopping = iso_relay_stopping;
        pthread_mutex_unlock(&iso_relay_mu);
        if (stopping || pid <= 0) return NULL;

        int st = 0;
        while (waitpid(pid, &st, 0) < 0 && errno == EINTR) {}

        pthread_mutex_lock(&iso_relay_mu);
        if (iso_relay_stopping) {
            iso_relay_running = false;
            iso_relay_pid = 0;
            pthread_mutex_unlock(&iso_relay_mu);
            return NULL;
        }
        iso_relay_running = false;
        iso_relay_pid = 0;
        iso_relay_exits += 1;
        iso_silence_stderr();
        snprintf(iso_relay_warning, sizeof iso_relay_warning,
                 "native stderr relay exited unexpectedly; restarting; native output during the gap is unavailable");
        pthread_mutex_unlock(&iso_relay_mu);

        for (;;) {
            // Bound respawn storms while staying responsive to clean shutdown.
            for (int step = 0; step < 20; ++step) {
                struct timespec ts = { 0, 50000000L };
                (void)nanosleep(&ts, NULL);
                pthread_mutex_lock(&iso_relay_mu);
                bool quit = iso_relay_stopping;
                pthread_mutex_unlock(&iso_relay_mu);
                if (quit) return NULL;
            }
            pthread_mutex_lock(&iso_relay_mu);
            if (iso_relay_stopping) {
                pthread_mutex_unlock(&iso_relay_mu);
                return NULL;
            }
            iso_relay_gen += 1;
            bool ok = iso_relay_spawn_gen_locked(iso_relay_gen);
            if (ok) {
                iso_relay_restarts += 1;
                snprintf(iso_relay_warning, sizeof iso_relay_warning,
                         "native stderr relay restarted (generation %llu)",
                         (unsigned long long)iso_relay_gen);
            } else {
                snprintf(iso_relay_warning, sizeof iso_relay_warning,
                         "native stderr relay unavailable; retrying");
            }
            pthread_mutex_unlock(&iso_relay_mu);
            if (ok) break;
        }
    }
}

bool iso_relay_start(const char *folder, size_t folder_len, const char *exe, size_t exe_len) {
    if (!folder || !folder_len || folder_len >= PATH_MAX || memchr(folder, 0, folder_len)) return false;
    if (!exe || !exe_len || exe_len >= PATH_MAX || memchr(exe, 0, exe_len)) return false;

    pthread_mutex_lock(&iso_relay_mu);
    if (iso_relay_configured) {
        bool running = iso_relay_running;
        pthread_mutex_unlock(&iso_relay_mu);
        return running;
    }

    // Never allow a dead relay pipe to terminate the daemon via SIGPIPE.
    signal(SIGPIPE, SIG_IGN);
    if (iso_orig_stderr < 0) {
        int dup_fd = dup(STDERR_FILENO);
        if (dup_fd >= 0) {
            (void)fcntl(dup_fd, F_SETFD, FD_CLOEXEC);
            iso_orig_stderr = iso_dup_ge4(dup_fd);
        }
    }

    memcpy(iso_relay_folder, folder, folder_len);
    iso_relay_folder[folder_len] = '\0';
    memcpy(iso_relay_exe_path, exe, exe_len);
    iso_relay_exe_path[exe_len] = '\0';

    struct timespec now;
    if (clock_gettime(CLOCK_REALTIME, &now) != 0) {
        now.tv_sec = time(NULL);
        now.tv_nsec = 0;
    }
    struct tm utc;
    if (!gmtime_r(&now.tv_sec, &utc)) {
        pthread_mutex_unlock(&iso_relay_mu);
        return false;
    }
    int lwritten = snprintf(
        iso_relay_launch, sizeof iso_relay_launch,
        "%04d%02d%02dT%02d%02d%02d.%09ldZ-%ld-isocastd",
        utc.tm_year + 1900, utc.tm_mon + 1, utc.tm_mday,
        utc.tm_hour, utc.tm_min, utc.tm_sec,
        (long)now.tv_nsec, (long)getpid()
    );
    if (lwritten <= 0 || (size_t)lwritten >= sizeof iso_relay_launch) {
        pthread_mutex_unlock(&iso_relay_mu);
        return false;
    }

    iso_relay_stopping = false;
    iso_relay_gen = 0;
    if (!iso_relay_spawn_gen_locked(0)) {
        pthread_mutex_unlock(&iso_relay_mu);
        return false;
    }
    iso_relay_configured = true;
    pthread_t th;
    if (pthread_create(&th, NULL, iso_relay_supervisor_main, NULL) == 0) {
        (void)pthread_detach(th);
    }
    pthread_mutex_unlock(&iso_relay_mu);
    return true;
}

void iso_relay_stop(void) {
    pthread_mutex_lock(&iso_relay_mu);
    iso_relay_stopping = true;
    if (iso_relay_configured) {
        if (iso_orig_stderr >= 0) {
            (void)dup2(iso_orig_stderr, STDERR_FILENO);
        } else {
            iso_silence_stderr();
        }
        iso_relay_running = false;
    }
    pthread_mutex_unlock(&iso_relay_mu);
}

void iso_relay_write_orig(const char *msg, size_t len) {
    if (!msg || !len) return;
    pthread_mutex_lock(&iso_relay_mu);
    int fd = iso_orig_stderr >= 0 ? iso_orig_stderr : STDERR_FILENO;
    pthread_mutex_unlock(&iso_relay_mu);

    size_t off = 0;
    while (off < len) {
        ssize_t w = write(fd, msg + off, len - off);
        if (w < 0) {
            if (errno == EINTR) continue;
            break;
        }
        off += (size_t)w;
    }
    if (msg[len - 1] != '\n') {
        const char nl = '\n';
        ssize_t r;
        do { r = write(fd, &nl, 1); } while (r < 0 && errno == EINTR);
    }
}

size_t iso_relay_health_json(char *dst, size_t cap) {
    if (!dst || cap == 0) return 0;

    pthread_mutex_lock(&iso_relay_mu);
    bool running = iso_relay_running;
    pid_t pid = iso_relay_pid;
    uint64_t exits = iso_relay_exits;
    uint64_t restarts = iso_relay_restarts;
    char launch_copy[128];
    memcpy(launch_copy, iso_relay_launch, sizeof launch_copy);
    char warn_copy[256];
    memcpy(warn_copy, iso_relay_warning, sizeof warn_copy);
    pthread_mutex_unlock(&iso_relay_mu);

    char pid_buf[32];
    if (running && pid > 0) {
        snprintf(pid_buf, sizeof pid_buf, "%ld", (long)pid);
    } else {
        strcpy(pid_buf, "null");
    }
    char launch_buf[160];
    if (launch_copy[0]) {
        snprintf(launch_buf, sizeof launch_buf, "\"%s\"", launch_copy);
    } else {
        strcpy(launch_buf, "null");
    }
    char warn_buf[540];
    if (warn_copy[0]) {
        char wesc[512] = {0};
        size_t wp = 0;
        if (iso_json_esc(wesc, sizeof wesc, &wp, warn_copy, strlen(warn_copy))) {
            snprintf(warn_buf, sizeof warn_buf, "\"%s\"", wesc);
        } else {
            strcpy(warn_buf, "null");
        }
    } else {
        strcpy(warn_buf, "null");
    }
    char of_buf[160] = "null";
    struct rlimit rl;
    if (getrlimit(RLIMIT_NOFILE, &rl) == 0) {
        uint64_t open_n = 0;
        const char *fd_dir =
#ifdef __APPLE__
            "/dev/fd";
#else
            "/proc/self/fd";
#endif
        DIR *d = opendir(fd_dir);
        if (d) {
            struct dirent *ent;
            while ((ent = readdir(d)) != NULL) {
                if (ent->d_name[0] != '.') open_n += 1;
            }
            closedir(d);
            if (open_n > 0) open_n -= 1;
        }
        snprintf(of_buf, sizeof of_buf,
            "{\"open\":%llu,\"limit\":%llu,\"hard_limit\":%llu}",
            (unsigned long long)open_n,
            (unsigned long long)rl.rlim_cur,
            (unsigned long long)rl.rlim_max);
    }
    int n = snprintf(
        dst, cap,
        "{\"pid\":%s,\"launch\":%s,\"unexpected_exits\":%llu,\"restarts\":%llu,"
        "\"last_warning\":%s,\"open_files\":%s}",
        pid_buf, launch_buf,
        (unsigned long long)exits,
        (unsigned long long)restarts,
        warn_buf,
        of_buf
    );
    if (n <= 0 || (size_t)n >= cap) return 0;
    return (size_t)n;
}

#endif