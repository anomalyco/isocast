#define _POSIX_C_SOURCE 200809L
#include <signal.h>
#include <stddef.h>
#include <stdint.h>

static volatile sig_atomic_t interrupted;

static void request_stop(int sig) {
    (void)sig;
    interrupted = 1;
}

/* The foreground command owns the remainder of this process's lifetime. */
int32_t ctl_record_signals(void) {
    struct sigaction action = {0};
    action.sa_handler = request_stop;
    action.sa_flags = SA_RESTART;
    sigemptyset(&action.sa_mask);
    return sigaction(SIGINT, &action, NULL) || sigaction(SIGTERM, &action, NULL);
}

int32_t ctl_record_interrupted(void) {
    return interrupted != 0;
}

#ifdef __APPLE__
/* Blood 0.0.28's directory iterator imports a private Darwin symbol.
 * Use public libSystem directory APIs on macOS, including tree cleanup. */
#include <dirent.h>
#include <errno.h>
#include <limits.h>
#include <removefile.h>
#include <string.h>

static int copy_path(char *path, const char *src, size_t n) {
    if (!n || n >= PATH_MAX || memchr(src, 0, n)) return -1;
    memcpy(path, src, n);
    path[n] = 0;
    return 0;
}

int64_t ctl_log_names(const char *src, size_t n, uint8_t *out, size_t cap) {
    char path[PATH_MAX];
    if (copy_path(path, src, n)) return -1;
    DIR *dir = opendir(path);
    if (!dir) return errno == ENOENT ? 0 : -1;
    size_t used = 0;
    int64_t result;
    for (;;) {
        errno = 0;
        struct dirent *e = readdir(dir);
        if (!e) { result = errno ? -1 : (int64_t)used; break; }
        const char *ext = strrchr(e->d_name, '.');
        if (!ext || (strcmp(ext, ".run") && strcmp(ext, ".jsonl"))) continue;
        size_t bytes = strlen(e->d_name) + 1;
        if (bytes > cap - used) { result = -2; break; }
        memcpy(out + used, e->d_name, bytes);
        used += bytes;
    }
    closedir(dir);
    return result;
}

int32_t ctl_remove_workspace(const char *src, size_t n) {
    char path[PATH_MAX];
    if (copy_path(path, src, n)) return -1;
    return removefile(path, NULL, REMOVEFILE_RECURSIVE);
}
#endif
