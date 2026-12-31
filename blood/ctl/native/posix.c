#ifdef __APPLE__
#define _DARWIN_C_SOURCE
#endif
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

#include <errno.h>
#include <fcntl.h>
#include <limits.h>
#include <string.h>
#include <sys/stat.h>
#include <unistd.h>

static int copy_path(char *path, const char *src, size_t n) {
    if (!n || n >= PATH_MAX || memchr(src, 0, n)) return -1;
    memcpy(path, src, n);
    path[n] = 0;
    return 0;
}

/* Only ENOENT means "no identity". Check the opened inode, including when
 * the caller selected a custom path in a shared directory. */
static int private_key_fd(int fd) {
    struct stat st;
    return !fstat(fd, &st) && S_ISREG(st.st_mode) && st.st_uid == geteuid() &&
           st.st_nlink == 1 && (st.st_mode & 07777) == 0600;
}

int32_t ctl_key_read(const char *src, size_t n, uint8_t *out, size_t cap) {
    char path[PATH_MAX];
    if (copy_path(path, src, n)) return -1;
    int fd = open(path, O_RDONLY | O_CLOEXEC | O_NOFOLLOW | O_NONBLOCK);
    if (fd < 0) return errno == ENOENT ? 0 : -1;
    int32_t result = -1;
    if (private_key_fd(fd)) {
        size_t used = 0;
        while (used < cap) {
            ssize_t got = read(fd, out + used, cap - used);
            if (got < 0 && errno == EINTR) continue;
            if (got <= 0) {
                if (!got && used && used <= INT32_MAX) result = (int32_t)used;
                break;
            }
            used += (size_t)got;
        }
    }
    close(fd);
    return result;
}

/* Never replace an old key, even after an interrupted first write. */
int32_t ctl_key_create(const char *src, size_t n, const uint8_t *data, size_t len) {
    char path[PATH_MAX];
    if (copy_path(path, src, n)) return -1;
    int fd = open(path, O_WRONLY | O_CREAT | O_EXCL | O_NOFOLLOW | O_CLOEXEC, 0600);
    if (fd < 0) return -1;
    int ok = private_key_fd(fd);
    while (ok && len) {
        ssize_t written = write(fd, data, len);
        if (written < 0 && errno == EINTR) continue;
        if (written <= 0) { ok = 0; break; }
        data += written;
        len -= (size_t)written;
    }
    if (ok) ok = !fsync(fd);
    return close(fd) == 0 && ok ? 0 : -1;
}

#ifdef __APPLE__
/* Blood 0.0.28's directory iterator imports a private Darwin symbol.
 * Use public libSystem directory APIs on macOS, including tree cleanup. */
#include <dirent.h>
#include <removefile.h>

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
