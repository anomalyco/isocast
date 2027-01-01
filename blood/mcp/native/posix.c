#if defined(__APPLE__)
#define _DARWIN_C_SOURCE
#else
#define _POSIX_C_SOURCE 200809L
#endif
#include <errno.h>
#include <poll.h>
#include <stdint.h>
#include <stddef.h>

#if defined(__APPLE__)
#include <libproc.h>
#include <sys/resource.h>
#elif defined(__linux__)
#include <fcntl.h>
#include <stdio.h>
#include <unistd.h>
#endif

/* Non-blocking readiness check on stdin (fd 0) for MCP cancellation / EOF
 * detection while `run` is active. Works on pipes, sockets, ttys, and files. */
int32_t mcp_stdin_poll(void) {
    struct pollfd pfd;
    pfd.fd = 0;
    pfd.events = POLLIN;
    pfd.revents = 0;
    for (;;) {
        int rc = poll(&pfd, 1, 0);
        if (rc < 0) {
            if (errno == EINTR) continue;
            return -1;
        }
        if (rc == 0) return 0;
        if (pfd.revents & (POLLIN | POLLHUP | POLLERR | POLLNVAL)) return 1;
        return 0;
    }
}

/* Returns 1 when stdout (fd 1) has been closed by the reader (broken pipe /
 * client exit), 0 while writable or when stdout is a regular file. */
int32_t mcp_stdout_broken(void) {
    struct pollfd pfd;
    pfd.fd = 1;
    pfd.events = POLLOUT;
    pfd.revents = 0;
    for (;;) {
        int rc = poll(&pfd, 1, 0);
        if (rc < 0) {
            if (errno == EINTR) continue;
            return 0;
        }
        if (rc == 0) return 0;
        /* Do not treat POLLNVAL as broken: macOS poll(2) reports it for /dev/null. */
        if (pfd.revents & (POLLHUP | POLLERR)) return 1;
        return 0;
    }
}

#if defined(__linux__)
static int parse_status_kib(const char *p, const char *end, uint64_t *out_kib) {
    while (p < end && (*p == ' ' || *p == '\t')) p++;
    uint64_t kib = 0;
    int any = 0;
    while (p < end && *p >= '0' && *p <= '9') {
        any = 1;
        if (kib > (UINT64_MAX - 9) / 10) {
            *out_kib = UINT64_MAX;
            return 1;
        }
        kib = kib * 10 + (uint64_t)(*p - '0');
        p++;
    }
    if (!any) return 0;
    *out_kib = kib;
    return 1;
}
#endif

/* Resident + swapped memory footprint of child `pid`, in bytes.
 * Returns 0 if `pid` has exited or cannot be queried (caller fails closed if
 * the child is still alive across consecutive polls). */
uint64_t mcp_proc_rss_bytes(uint32_t pid) {
    if (pid == 0) return 0;
#if defined(__APPLE__)
    struct rusage_info_v2 ri;
    if (proc_pid_rusage((int)pid, RUSAGE_INFO_V2, (rusage_info_t *)&ri) != 0) {
        return 0;
    }
    return ri.ri_phys_footprint > ri.ri_resident_size
               ? (uint64_t)ri.ri_phys_footprint
               : (uint64_t)ri.ri_resident_size;
#elif defined(__linux__)
    char path[64];
    int n = snprintf(path, sizeof(path), "/proc/%u/status", (unsigned)pid);
    if (n <= 0 || (size_t)n >= sizeof(path)) return 0;
    int fd = open(path, O_RDONLY | O_CLOEXEC);
    if (fd < 0) return 0;
    char buf[8192];
    size_t used = 0;
    while (used < sizeof(buf) - 1) {
        ssize_t r = read(fd, buf + used, sizeof(buf) - 1 - used);
        if (r < 0) {
            if (errno == EINTR) continue;
            break;
        }
        if (r == 0) break;
        used += (size_t)r;
    }
    close(fd);
    buf[used] = '\0';
    int have_rss = 0;
    uint64_t rss_kib = 0;
    uint64_t swap_kib = 0;
    const char *p = buf;
    const char *end = buf + used;
    while (p < end) {
        if (end - p >= 6 &&
            p[0] == 'V' && p[1] == 'm' && p[2] == 'R' &&
            p[3] == 'S' && p[4] == 'S' && p[5] == ':') {
            if (parse_status_kib(p + 6, end, &rss_kib)) have_rss = 1;
        } else if (end - p >= 7 &&
            p[0] == 'V' && p[1] == 'm' && p[2] == 'S' &&
            p[3] == 'w' && p[4] == 'a' && p[5] == 'p' && p[6] == ':') {
            (void)parse_status_kib(p + 7, end, &swap_kib);
        }
        while (p < end && *p != '\n') p++;
        if (p < end) p++;
    }
    if (!have_rss) return 0;
    uint64_t total_kib = (rss_kib > UINT64_MAX - swap_kib) ? UINT64_MAX : (rss_kib + swap_kib);
    if (total_kib > UINT64_MAX / 1024) return UINT64_MAX;
    return total_kib * 1024ULL;
#else
    (void)pid;
    return 0;
#endif
}