#ifdef __APPLE__
#define _DARWIN_C_SOURCE
#endif
#ifdef __linux__
#define _GNU_SOURCE
#else
#define _POSIX_C_SOURCE 200809L
#endif
#include <errno.h>
#include <fcntl.h>
#include <limits.h>
#include <stddef.h>
#include <stdint.h>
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

int32_t rc_key_read(const char *src, size_t n, uint8_t *out, size_t cap) {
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
int32_t rc_key_create(const char *src, size_t n, const uint8_t *data, size_t len) {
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
