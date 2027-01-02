#define _GNU_SOURCE
#include "../../../pkg/frame/dmabuf/include/blood_dmabuf.h"
#include "../../isocastd-core/native/still.h"
#include <dlfcn.h>
#include <errno.h>
#include <fcntl.h>
#include <limits.h>
#include <poll.h>
#include <pthread.h>
#include <signal.h>
#include <stdbool.h>
#include <stddef.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <strings.h>
#include <sys/stat.h>
#include <sys/mman.h>
#include <sys/socket.h>
#include <sys/uio.h>
#include <sys/wait.h>
#include <sys/resource.h>
#include <sys/prctl.h>
#include <sys/syscall.h>
#include <time.h>
#include <unistd.h>

// Local file clip decoder via sibling isocast-media helper speaking media-v3.
// Media thread owns every clip; no plugin code runs in the daemon process.
enum {
    MEDIA_MAX_CLIPS = 16,
    MEDIA_MAX_SIDE = 8192,
    MEDIA_MAX_TEXT = 65536,
    MEDIA_MAX_AUDIO = 16 * 1024 * 1024,
    MEDIA_CACHE_SAMPLES = 65536,
    MEDIA_INIT_MS = 60000,
    MEDIA_OPEN_MS = 7500,
    MEDIA_SAMPLE_MS = 10000,
    MEDIA_VIDEO_MIN_STEP = 200,
    MEDIA_VIDEO_EXCESS_STEPS = 16,
    MEDIA_VIDEO_EXCESS_BYTES = 32 * 1024 * 1024,
    MEDIA_VIDEO_EXCESS_US = 8000,
    MEDIA_AUDIO_WIN_US = 30000,
    MEDIA_AUDIO_WIN_MAX_US = 12000,
    MEDIA_AUDIO_WIN_MAX_STEPS = 64,
    MEDIA_AUDIO_WIN_MAX_BYTES = 4 * 1024 * 1024,
};

typedef struct {
    pid_t pid;
    int fd;
    bool ended;
    bool poisoned;
    bool timed_out;
    int64_t last;
} Helper;

typedef struct {
    bool inited;
    bool open;
    char path[PATH_MAX];
    size_t path_len;
    double speed;
    bool loop;
    bool still;
    bool has_video;
    bool has_audio;
    int clip_fd;
    int64_t length_samples; // at 48000 Hz
    Helper video;
    Helper audio;
    // Buffered lookahead video frame (pts in 48 kHz samples)
    bool has_vnext;
    int64_t vnext_pos;
    uint32_t vnext_w;
    uint32_t vnext_h;
    uint8_t *vnext_buf;
    size_t vnext_cap;
    // Non-blocking incremental video read state
    int vread_stage;
    uint8_t vread_hdr[8];
    uint8_t vread_meta[16];
    size_t vread_pos;
    size_t vread_need;
    uint32_t vread_pkt_len;
    uint32_t vread_w;
    uint32_t vread_h;
    uint64_t vread_ns;
    uint64_t vread_sent_ms;
    // Current published video frame
    bool has_vcur;
    uint32_t vcur_w;
    uint32_t vcur_h;
    int memfd;
    uint8_t *map;
    size_t map_size;
    uint64_t bound_token;
    // Audio lookahead + mono 48 kHz unwrapped ring buffer
    float *cache;
    int64_t cache_from;
    int64_t cache_end;
    int64_t audio_epoch;
    int64_t audio_max;
    float *anext_buf;
    size_t anext_len; // mono samples
    size_t anext_cap;
    int64_t anext_from;
    bool has_anext;
    uint64_t audio_win_start;
    uint64_t audio_win_us;
    unsigned audio_win_steps;
    size_t audio_win_bytes;
} Clip;

static _Thread_local Clip clips[MEDIA_MAX_CLIPS];

static uint64_t now_us(void) {
    struct timespec ts;
    if (clock_gettime(CLOCK_MONOTONIC, &ts) != 0) return 0;
    return (uint64_t)ts.tv_sec * 1000000u + (uint64_t)ts.tv_nsec / 1000u;
}

static uint64_t now_ms(void) {
    return now_us() / 1000u;
}

static uint32_t get_u32_le(const uint8_t *p) {
    return (uint32_t)p[0] | ((uint32_t)p[1] << 8) | ((uint32_t)p[2] << 16) | ((uint32_t)p[3] << 24);
}

static uint64_t get_u64_le(const uint8_t *p) {
    return (uint64_t)get_u32_le(p) | ((uint64_t)get_u32_le(p + 4) << 32);
}

static void put_u32_le(uint8_t *p, uint32_t v) {
    p[0] = (uint8_t)(v & 0xffu);
    p[1] = (uint8_t)((v >> 8) & 0xffu);
    p[2] = (uint8_t)((v >> 16) & 0xffu);
    p[3] = (uint8_t)((v >> 24) & 0xffu);
}

static bool find_helper_exe(char *out, size_t cap) {
    const char *env = getenv("ISOCAST_MEDIA_BIN");
    if (!env || !env[0]) env = getenv("ISOCAST_MEDIA_HELPER");
    if (env && env[0]) {
        if (strlen(env) >= cap || access(env, X_OK) != 0) return false;
        strcpy(out, env);
        return true;
    }
    char self[PATH_MAX];
    ssize_t n = readlink("/proc/self/exe", self, sizeof self - 1);
    if (n <= 0 || (size_t)n >= sizeof self - 1) return false;
    self[n] = '\0';
    char *slash = strrchr(self, '/');
    if (!slash) return false;
    *slash = '\0';
    int wrote = snprintf(out, cap, "%s/isocast-media", self);
    return wrote > 0 && (size_t)wrote < cap && access(out, X_OK) == 0;
}

static void helper_stop(Helper *h) {
    if (h->fd >= 0) {
        shutdown(h->fd, SHUT_RDWR);
        close(h->fd);
        h->fd = -1;
    }
    if (h->pid > 0) {
        kill(h->pid, SIGKILL);
        int status = 0;
        while (waitpid(h->pid, &status, 0) < 0 && errno == EINTR) {}
        h->pid = 0;
    }
    h->ended = false;
    h->poisoned = false;
    h->timed_out = false;
    h->last = -1;
}

static bool io_all(Helper *h, bool writing, uint8_t *buf, size_t len, uint64_t deadline) {
    if (h->poisoned || h->fd < 0) return false;
    size_t pos = 0;
    while (pos < len) {
        uint64_t now = now_ms();
        if (now >= deadline) { h->timed_out = true; h->poisoned = true; return false; }
        int wait_ms = (int)(deadline - now > 500u ? 500u : deadline - now);
        struct pollfd p = { .fd = h->fd, .events = writing ? POLLOUT : POLLIN, .revents = 0 };
        int pr = poll(&p, 1, wait_ms);
        if (pr < 0) {
            if (errno == EINTR) continue;
            h->poisoned = true;
            return false;
        }
        if (pr == 0) continue;
        ssize_t n = writing
            ? send(h->fd, buf + pos, len - pos, MSG_NOSIGNAL | MSG_DONTWAIT)
            : recv(h->fd, buf + pos, len - pos, MSG_DONTWAIT);
        if (n > 0) { pos += (size_t)n; continue; }
        if (n < 0 && (errno == EINTR || errno == EAGAIN || errno == EWOULDBLOCK)) continue;
        h->poisoned = true;
        return false;
    }
    return true;
}

static bool send_record(Helper *h, const char tag[4], const uint8_t *body, size_t len, uint64_t deadline) {
    if (len > UINT32_MAX) return false;
    uint8_t hdr[8];
    memcpy(hdr, tag, 4);
    put_u32_le(hdr + 4, (uint32_t)len);
    if (!io_all(h, true, hdr, 8, deadline)) return false;
    if (len > 0 && !io_all(h, true, (uint8_t *)body, len, deadline)) return false;
    return true;
}

static bool send_record_with_fd(Helper *h, const char tag[4], const uint8_t *body, size_t len,
                                int send_fd, uint64_t deadline) {
    if (h->poisoned || h->fd < 0 || send_fd < 0 || len > UINT32_MAX) return false;
    uint8_t hdr[8];
    memcpy(hdr, tag, 4);
    put_u32_le(hdr + 4, (uint32_t)len);
    size_t sent = 0;
    while (sent == 0) {
        uint64_t now = now_ms();
        if (now >= deadline) { h->timed_out = true; h->poisoned = true; return false; }
        int wait_ms = (int)(deadline - now > 500u ? 500u : deadline - now);
        struct pollfd p = { .fd = h->fd, .events = POLLOUT, .revents = 0 };
        int pr = poll(&p, 1, wait_ms);
        if (pr < 0) {
            if (errno == EINTR) continue;
            h->poisoned = true;
            return false;
        }
        if (pr == 0) continue;
        struct iovec iov = { .iov_base = hdr, .iov_len = sizeof hdr };
        union {
            char buf[CMSG_SPACE(sizeof(int))];
            struct cmsghdr align;
        } ctrl;
        memset(&ctrl, 0, sizeof ctrl);
        struct msghdr msg;
        memset(&msg, 0, sizeof msg);
        msg.msg_iov = &iov;
        msg.msg_iovlen = 1;
        msg.msg_control = ctrl.buf;
        msg.msg_controllen = sizeof ctrl.buf;
        struct cmsghdr *cmsg = CMSG_FIRSTHDR(&msg);
        cmsg->cmsg_level = SOL_SOCKET;
        cmsg->cmsg_type = SCM_RIGHTS;
        cmsg->cmsg_len = CMSG_LEN(sizeof(int));
        memcpy(CMSG_DATA(cmsg), &send_fd, sizeof(int));
        ssize_t n = sendmsg(h->fd, &msg, MSG_NOSIGNAL | MSG_DONTWAIT);
        if (n > 0) { sent = (size_t)n; break; }
        if (n < 0 && (errno == EINTR || errno == EAGAIN || errno == EWOULDBLOCK)) continue;
        h->poisoned = true;
        return false;
    }
    if (sent < sizeof hdr && !io_all(h, true, hdr + sent, sizeof hdr - sent, deadline)) return false;
    if (len > 0 && !io_all(h, true, (uint8_t *)body, len, deadline)) return false;
    return true;
}

// Walk every component from root without following symlinks and verify a regular file.
static int open_regular_nofollow(const char *path, size_t len) {
    if (!path || len <= 1 || len >= PATH_MAX || path[0] != '/' || path[len - 1] == '/') return -1;
    if (memchr(path, 0, len) != NULL) return -1;
    int dir = open("/", O_PATH | O_DIRECTORY | O_CLOEXEC);
    if (dir < 0) return -1;
    const char *p = path + 1;
    const char *end = path + len;
    while (p < end) {
        const char *slash = memchr(p, '/', (size_t)(end - p));
        size_t seg = slash ? (size_t)(slash - p) : (size_t)(end - p);
        if (seg == 0 || seg > NAME_MAX) { close(dir); return -1; }
        char comp[NAME_MAX + 1];
        memcpy(comp, p, seg);
        comp[seg] = '\0';
        if (strcmp(comp, ".") == 0 || strcmp(comp, "..") == 0) { close(dir); return -1; }
        bool more = (slash != NULL);
        int flags = (more ? (O_PATH | O_DIRECTORY) : (O_RDONLY | O_NONBLOCK)) | O_NOFOLLOW | O_CLOEXEC;
        int next = openat(dir, comp, flags);
        close(dir);
        if (next < 0) return -1;
        dir = next;
        p = more ? (slash + 1) : end;
    }
    struct stat st;
    if (fstat(dir, &st) != 0 || !S_ISREG(st.st_mode)) {
        close(dir);
        return -1;
    }
    int fl = fcntl(dir, F_GETFL);
    if (fl >= 0) (void)fcntl(dir, F_SETFL, fl & ~O_NONBLOCK);
    return dir;
}

static bool skip_bytes(Helper *h, size_t len, uint64_t deadline) {
    uint8_t tmp[1024];
    while (len > 0) {
        size_t chunk = len > sizeof tmp ? sizeof tmp : len;
        if (!io_all(h, false, tmp, chunk, deadline)) return false;
        len -= chunk;
    }
    return true;
}

static bool read_tag_len(Helper *h, char tag[4], uint32_t *len, uint64_t deadline) {
    uint8_t hdr[8];
    if (!io_all(h, false, hdr, 8, deadline)) return false;
    memcpy(tag, hdr, 4);
    *len = get_u32_le(hdr + 4);
    if (memcmp(tag, "FAIL", 4) == 0) {
        if (*len > 0 && *len <= MEDIA_MAX_TEXT) (void)skip_bytes(h, *len, deadline);
        h->poisoned = true;
        return false;
    }
    return true;
}

static bool helper_start(Helper *h, const char *op, const char *path, size_t path_len, int clip_fd) {
    helper_stop(h);
    char exe[PATH_MAX];
    if (!find_helper_exe(exe, sizeof exe) || path_len == 0 || path_len > 4096 || clip_fd < 0) return false;
    int sv[2];
    if (socketpair(AF_UNIX, SOCK_STREAM | SOCK_CLOEXEC, 0, sv) != 0) return false;
    char pid_str[32];
    snprintf(pid_str, sizeof pid_str, "%ld", (long)getpid());
    pid_t pid = fork();
    if (pid < 0) {
        close(sv[0]);
        close(sv[1]);
        return false;
    }
    if (pid == 0) {
        signal(SIGPIPE, SIG_DFL);
        if (dup2(sv[1], STDIN_FILENO) < 0 || dup2(sv[1], STDOUT_FILENO) < 0) _exit(127);
        close(sv[0]);
        close(sv[1]);
        char *argv[] = { exe, "media-v3", (char *)op, pid_str, NULL };
        execv(exe, argv);
        _exit(127);
    }
    close(sv[1]);
    h->pid = pid;
    h->fd = sv[0];
    h->ended = false;
    h->poisoned = false;
    h->last = -1;

    char tag[4];
    uint32_t len = 0;
    uint64_t init_deadline = now_ms() + MEDIA_INIT_MS;
    if (!read_tag_len(h, tag, &len, init_deadline) || memcmp(tag, "INIT", 4) != 0 || len != 0) {
        helper_stop(h);
        return false;
    }
    uint64_t open_deadline = now_ms() + MEDIA_OPEN_MS;
    if (!send_record_with_fd(h, "PATH", (const uint8_t *)path, path_len, clip_fd, open_deadline)) {
        helper_stop(h);
        return false;
    }
    return true;
}

static bool parse_u64_dec(const char **ps, uint64_t *out) {
    const char *s = *ps;
    while (*s == ' ' || *s == '\t') ++s;
    if (*s < '0' || *s > '9') return false;
    uint64_t v = 0;
    while (*s >= '0' && *s <= '9') {
        if (v > (UINT64_MAX - 9u) / 10u) return false;
        v = v * 10u + (uint64_t)(*s - '0');
        ++s;
    }
    *ps = s;
    *out = v;
    return true;
}

// Parse JSON tuple: [null | [w, h], true|false, duration_ns]
static bool parse_info_json(const char *s, bool *has_video, bool *has_audio, uint64_t *dur_ns) {
    while (*s == ' ' || *s == '\t' || *s == '\r' || *s == '\n') ++s;
    if (*s != '[') return false;
    ++s;
    while (*s == ' ' || *s == '\t') ++s;
    if (strncmp(s, "null", 4) == 0) {
        *has_video = false;
        s += 4;
    } else if (*s == '[') {
        ++s;
        uint64_t w = 0, h = 0;
        if (!parse_u64_dec(&s, &w) || w == 0 || w > MEDIA_MAX_SIDE) return false;
        while (*s == ' ' || *s == '\t') ++s;
        if (*s != ',') return false;
        ++s;
        if (!parse_u64_dec(&s, &h) || h == 0 || h > MEDIA_MAX_SIDE) return false;
        while (*s == ' ' || *s == '\t') ++s;
        if (*s != ']') return false;
        ++s;
        *has_video = true;
    } else {
        return false;
    }
    while (*s == ' ' || *s == '\t') ++s;
    if (*s != ',') return false;
    ++s;
    while (*s == ' ' || *s == '\t') ++s;
    if (strncmp(s, "true", 4) == 0) { *has_audio = true; s += 4; }
    else if (strncmp(s, "false", 5) == 0) { *has_audio = false; s += 5; }
    else return false;
    while (*s == ' ' || *s == '\t') ++s;
    if (*s != ',') return false;
    ++s;
    uint64_t ns = 0;
    if (!parse_u64_dec(&s, &ns) || ns == 0) return false;
    *dur_ns = ns;
    return true;
}

static bool video_step(Clip *c, uint64_t deadline, size_t *bytes_out) {
    if (bytes_out) *bytes_out = 0;
    if (c->video.ended) { c->has_vnext = false; return true; }
    if (!send_record(&c->video, "NEXT", NULL, 0, deadline)) return false;
    char tag[4];
    uint32_t len = 0;
    if (!read_tag_len(&c->video, tag, &len, deadline)) return false;
    if (memcmp(tag, "END!", 4) == 0 && len == 0) {
        c->video.ended = true;
        c->has_vnext = false;
        return true;
    }
    if (memcmp(tag, "VBGR", 4) != 0 || len < 20) {
        c->video.poisoned = true;
        return false;
    }
    uint8_t meta[16];
    if (!io_all(&c->video, false, meta, 16, deadline)) return false;
    uint64_t ns = get_u64_le(meta);
    uint32_t w = get_u32_le(meta + 8);
    uint32_t h = get_u32_le(meta + 12);
    size_t payload = (size_t)len - 16u;
    if (w == 0 || w > MEDIA_MAX_SIDE || h == 0 || h > MEDIA_MAX_SIDE ||
        payload != (size_t)w * (size_t)h * 4u) {
        c->video.poisoned = true;
        return false;
    }
    if (payload > c->vnext_cap) {
        uint8_t *nb = realloc(c->vnext_buf, payload);
        if (!nb) return false;
        c->vnext_buf = nb;
        c->vnext_cap = payload;
    }
    if (!io_all(&c->video, false, c->vnext_buf, payload, deadline)) return false;
    c->vnext_pos = (int64_t)(((__uint128_t)ns * 48000u + 500000000u) / 1000000000u);
    c->vnext_w = w;
    c->vnext_h = h;
    c->has_vnext = true;
    if (bytes_out) *bytes_out = payload;
    return true;
}

static bool video_request_next(Clip *c) {
    if (c->video.ended || c->vread_stage != 0) return true;
    uint8_t hdr[8] = { 'N', 'E', 'X', 'T', 0, 0, 0, 0 };
    if (!io_all(&c->video, true, hdr, 8, now_ms() + 10u)) {
        helper_stop(&c->video);
        return false;
    }
    c->vread_stage = 1;
    c->vread_pos = 0;
    c->vread_need = 8;
    c->vread_sent_ms = now_ms();
    return true;
}

// Non-blocking (bounded by wait_ms) incremental VBGR/END! reader so a frozen
// (SIGSTOP) media helper never blocks the compositor clock. Returns 1 when
// complete (has_vnext or video.ended updated), 0 when still waiting within
// timeout, or -1 on EOF/protocol error/timeout.
static int video_poll(Clip *c, int wait_ms, size_t *bytes_out) {
    if (bytes_out) *bytes_out = 0;
    uint64_t budget_end = now_ms() + 14u;
    int idle_wait = wait_ms;
    while (c->vread_stage != 0) {
        uint8_t *dst = NULL;
        if (c->vread_stage == 1) dst = c->vread_hdr + c->vread_pos;
        else if (c->vread_stage == 2) dst = c->vread_meta + c->vread_pos;
        else dst = c->vnext_buf + c->vread_pos;
        size_t rem = c->vread_need - c->vread_pos;
        ssize_t n = recv(c->video.fd, dst, rem, MSG_DONTWAIT);
        if (n > 0) {
            c->vread_pos += (size_t)n;
            uint64_t now = now_ms();
            c->vread_sent_ms = now;
            if (now < budget_end) idle_wait = (int)(budget_end - now);
            if (c->vread_pos < c->vread_need) continue;
            if (c->vread_stage == 1) {
                uint32_t len = get_u32_le(c->vread_hdr + 4);
                if (memcmp(c->vread_hdr, "END!", 4) == 0 && len == 0) {
                    c->video.ended = true;
                    c->has_vnext = false;
                    c->vread_stage = 0;
                    return 1;
                }
                if (memcmp(c->vread_hdr, "VBGR", 4) != 0 || len < 20) {
                    c->video.poisoned = true;
                    c->vread_stage = 0;
                    helper_stop(&c->video);
                    return -1;
                }
                c->vread_pkt_len = len;
                c->vread_stage = 2;
                c->vread_pos = 0;
                c->vread_need = 16;
            } else if (c->vread_stage == 2) {
                c->vread_ns = get_u64_le(c->vread_meta);
                uint32_t w = get_u32_le(c->vread_meta + 8);
                uint32_t h = get_u32_le(c->vread_meta + 12);
                size_t payload = (size_t)c->vread_pkt_len - 16u;
                if (w == 0 || w > MEDIA_MAX_SIDE || h == 0 || h > MEDIA_MAX_SIDE ||
                    payload != (size_t)w * (size_t)h * 4u) {
                    c->video.poisoned = true;
                    c->vread_stage = 0;
                    helper_stop(&c->video);
                    return -1;
                }
                if (payload > c->vnext_cap) {
                    uint8_t *nb = realloc(c->vnext_buf, payload);
                    if (!nb) {
                        c->video.poisoned = true;
                        c->vread_stage = 0;
                        helper_stop(&c->video);
                        return -1;
                    }
                    c->vnext_buf = nb;
                    c->vnext_cap = payload;
                }
                c->vread_w = w;
                c->vread_h = h;
                c->vread_stage = 3;
                c->vread_pos = 0;
                c->vread_need = payload;
            } else {
                c->vnext_pos = (int64_t)(((__uint128_t)c->vread_ns * 48000u + 500000000u) / 1000000000u);
                c->vnext_w = c->vread_w;
                c->vnext_h = c->vread_h;
                c->has_vnext = true;
                if (bytes_out) *bytes_out = c->vread_need;
                c->vread_stage = 0;
                return 1;
            }
            continue;
        }
        if (n < 0 && errno == EINTR) continue;
        if (n < 0 && (errno == EAGAIN || errno == EWOULDBLOCK)) {
            if (idle_wait > 0) {
                struct pollfd p = { .fd = c->video.fd, .events = POLLIN, .revents = 0 };
                int pr = poll(&p, 1, idle_wait);
                idle_wait = 0;
                if (pr > 0) continue;
            }
            if (now_ms() - c->vread_sent_ms >= 3000u) {
                c->vread_stage = 0;
                helper_stop(&c->video);
                c->video.timed_out = true;
                c->video.poisoned = true;
                return -1;
            }
            return 0;
        }
        c->vread_stage = 0;
        helper_stop(&c->video);
        c->video.poisoned = true;
        return -1;
    }
    return 1;
}

static bool video_restart(Clip *c) {
    c->vread_stage = 0;
    if (!helper_start(&c->video, "video", c->path, c->path_len, c->clip_fd)) return false;
    char tag[4];
    uint32_t len = 0;
    uint64_t deadline = now_ms() + MEDIA_OPEN_MS;
    if (!read_tag_len(&c->video, tag, &len, deadline) ||
        memcmp(tag, "REDY", 4) != 0 || len != 0) {
        helper_stop(&c->video);
        return false;
    }
    c->has_vnext = false;
    c->video.last = -1;
    return video_step(c, now_ms() + MEDIA_SAMPLE_MS, NULL);
}

static bool audio_step(Clip *c, uint64_t deadline, size_t *bytes_out) {
    if (bytes_out) *bytes_out = 0;
    if (c->audio.ended) { c->has_anext = false; return true; }
    if (!send_record(&c->audio, "NEXT", NULL, 0, deadline)) return false;
    char tag[4];
    uint32_t len = 0;
    if (!read_tag_len(&c->audio, tag, &len, deadline)) return false;
    if (memcmp(tag, "END!", 4) == 0 && len == 0) {
        c->audio.ended = true;
        c->has_anext = false;
        return true;
    }
    if (memcmp(tag, "AF32", 4) != 0 || len < 16 || len - 8u > MEDIA_MAX_AUDIO || (len & 7u) != 0) {
        c->audio.poisoned = true;
        return false;
    }
    uint8_t pts_bytes[8];
    if (!io_all(&c->audio, false, pts_bytes, 8, deadline)) return false;
    uint64_t ns = get_u64_le(pts_bytes);
    size_t payload = (size_t)len - 8u;
    size_t frames = payload / 8u; // stereo f32 pairs -> mono samples
    uint8_t *raw = malloc(payload);
    if (!raw) return false;
    if (!io_all(&c->audio, false, raw, payload, deadline)) {
        free(raw);
        return false;
    }
    if (frames > c->anext_cap) {
        float *nb = realloc(c->anext_buf, frames * sizeof(float));
        if (!nb) { free(raw); return false; }
        c->anext_buf = nb;
        c->anext_cap = frames;
    }
    for (size_t i = 0; i < frames; ++i) {
        float l, r;
        memcpy(&l, raw + i * 8u, 4);
        memcpy(&r, raw + i * 8u + 4u, 4);
        c->anext_buf[i] = 0.5f * (l + r);
    }
    free(raw);
    c->anext_from = (int64_t)(((__uint128_t)ns * 48000u + 500000000u) / 1000000000u);
    c->anext_len = frames;
    c->has_anext = true;
    if (bytes_out) *bytes_out = payload;
    return true;
}

static bool audio_restart(Clip *c, bool keep_cache) {
    if (!helper_start(&c->audio, "audio", c->path, c->path_len, c->clip_fd)) return false;
    char tag[4];
    uint32_t len = 0;
    uint64_t deadline = now_ms() + MEDIA_OPEN_MS;
    if (!read_tag_len(&c->audio, tag, &len, deadline) ||
        memcmp(tag, "REDY", 4) != 0 || len != 0) {
        helper_stop(&c->audio);
        return false;
    }
    c->has_anext = false;
    if (!keep_cache) {
        c->cache_from = 0;
        c->cache_end = 0;
    }
    c->audio.last = -1;
    return audio_step(c, now_ms() + MEDIA_SAMPLE_MS, NULL);
}

static void drop_memfd(Clip *c) {
    if (c->bound_token) {
        (void)blood_dmabuf_unbind(c->bound_token);
        c->bound_token = 0;
    }
    if (c->map) {
        munmap(c->map, c->map_size);
        c->map = NULL;
        c->map_size = 0;
    }
    if (c->memfd >= 0) {
        close(c->memfd);
        c->memfd = -1;
    }
}

static bool ensure_memfd(Clip *c, uint32_t w, uint32_t h) {
    size_t bytes = (size_t)w * (size_t)h * 4u;
    if (c->memfd >= 0 && c->map && c->map_size == bytes) return true;
    drop_memfd(c);
    int fd = memfd_create("isocast-clip", MFD_CLOEXEC | MFD_ALLOW_SEALING);
    if (fd < 0) return false;
    int rc;
    do { rc = ftruncate(fd, (off_t)bytes); } while (rc < 0 && errno == EINTR);
    int seals = F_SEAL_SHRINK | F_SEAL_GROW | (c->still ? 0 : F_SEAL_SEAL);
    if (rc < 0 || fcntl(fd, F_ADD_SEALS, seals) < 0) {
        close(fd);
        return false;
    }
    void *m = mmap(NULL, bytes, PROT_READ | PROT_WRITE, MAP_SHARED, fd, 0);
    if (m == MAP_FAILED) {
        close(fd);
        return false;
    }
    c->memfd = fd;
    c->map = m;
    c->map_size = bytes;
    return true;
}

static void clip_clear(Clip *c) {
    if (c->inited) {
        helper_stop(&c->video);
        helper_stop(&c->audio);
        drop_memfd(c);
        if (c->clip_fd >= 0) close(c->clip_fd);
        free(c->vnext_buf);
        free(c->anext_buf);
        free(c->cache);
    }
    memset(c, 0, sizeof *c);
    c->clip_fd = -1;
    c->video.fd = -1;
    c->audio.fd = -1;
    c->memfd = -1;
    c->audio_max = -1;
    c->inited = true;
}

void iso_clips_close(void) {
    for (unsigned i = 0; i < MEDIA_MAX_CLIPS; ++i) {
        if (clips[i].inited && (clips[i].open || clips[i].clip_fd >= 0 || clips[i].video.pid > 0 || clips[i].audio.pid > 0 || clips[i].memfd >= 0)) {
            clip_clear(&clips[i]);
        }
    }
    (void)blood_dmabuf_free_bank(19000);
}

// Still images use only in-memory decoder APIs. The shared header gate runs
// before either library can size its output, even for an invalid PNG stream.
typedef struct { const uint8_t *p; size_t left; } PngInput;

static int png_read(void *opaque, unsigned char *dst, unsigned count) {
    PngInput *in = opaque;
    if (count > in->left) return 10; // CAIRO_STATUS_READ_ERROR
    memcpy(dst, in->p, count);
    in->p += count;
    in->left -= count;
    return 0;
}

static bool decode_png(Clip *c, const uint8_t *bytes, size_t n, uint32_t w, uint32_t h) {
    void *lib = dlopen("libcairo.so.2", RTLD_NOW | RTLD_LOCAL);
    if (!lib) return false;
    void *(*create)(int (*)(void *, unsigned char *, unsigned), void *) =
        dlsym(lib, "cairo_image_surface_create_from_png_stream");
    int (*status)(void *) = dlsym(lib, "cairo_surface_status");
    int (*width)(void *) = dlsym(lib, "cairo_image_surface_get_width");
    int (*height)(void *) = dlsym(lib, "cairo_image_surface_get_height");
    int (*format)(void *) = dlsym(lib, "cairo_image_surface_get_format");
    int (*stride)(void *) = dlsym(lib, "cairo_image_surface_get_stride");
    uint8_t *(*data)(void *) = dlsym(lib, "cairo_image_surface_get_data");
    void (*flush)(void *) = dlsym(lib, "cairo_surface_flush");
    void (*destroy)(void *) = dlsym(lib, "cairo_surface_destroy");
    void *surface = NULL;
    bool ok = false;
    PngInput in = {bytes, n};
    if (!create || !status || !width || !height || !format || !stride || !data || !flush || !destroy) goto done;
    surface = create(png_read, &in);
    if (!surface || status(surface) || width(surface) != (int)w || height(surface) != (int)h) goto done;
    flush(surface);
    int fmt = format(surface), pitch = stride(surface);
    const uint8_t *src = data(surface);
    // Cairo ARGB32 (0) and RGB24 (1) are BGRA and BGRX on little endian.
    if (!src || (fmt != 0 && fmt != 1) || pitch < (int)w * 4 || !ensure_memfd(c, w, h)) goto done;
    for (uint32_t y = 0; y < h; ++y) {
        uint8_t *row = c->map + (size_t)y * w * 4;
        memcpy(row, src + (size_t)y * pitch, (size_t)w * 4);
        if (fmt == 0) still_straight(row, w);
        else for (uint32_t x = 0; x < w; ++x) row[4*x+3] = 255;
    }
    ok = true;
done:
    if (surface) destroy(surface);
    dlclose(lib);
    return ok;
}

static bool decode_jpeg(Clip *c, const uint8_t *bytes, size_t n, uint32_t w, uint32_t h) {
    // GObject retains registered types for the lifetime of the process.
    void *lib = dlopen("libgdk_pixbuf-2.0.so.0", RTLD_NOW | RTLD_LOCAL | RTLD_NODELETE);
    if (!lib) return false;
    void *(*create)(const char *, void **) = dlsym(lib, "gdk_pixbuf_loader_new_with_type");
    int (*push)(void *, const uint8_t *, size_t, void **) = dlsym(lib, "gdk_pixbuf_loader_write");
    int (*finish)(void *, void **) = dlsym(lib, "gdk_pixbuf_loader_close");
    void *(*image)(void *) = dlsym(lib, "gdk_pixbuf_loader_get_pixbuf");
    int (*width)(void *) = dlsym(lib, "gdk_pixbuf_get_width");
    int (*height)(void *) = dlsym(lib, "gdk_pixbuf_get_height");
    int (*channels)(void *) = dlsym(lib, "gdk_pixbuf_get_n_channels");
    int (*stride)(void *) = dlsym(lib, "gdk_pixbuf_get_rowstride");
    uint8_t *(*data)(void *) = dlsym(lib, "gdk_pixbuf_get_pixels");
    void (*unref)(void *) = dlsym(lib, "g_object_unref");
    void *loader = NULL;
    bool ok = false;
    if (!create || !push || !finish || !image || !width || !height || !channels || !stride || !data || !unref) goto done;
    loader = create("jpeg", NULL);
    if (!loader) goto done;
    int wrote = push(loader, bytes, n, NULL);
    if (!finish(loader, NULL) || !wrote) goto done;
    void *pix = image(loader);
    if (!pix || width(pix) != (int)w || height(pix) != (int)h || channels(pix) != 3) goto done;
    int pitch = stride(pix);
    const uint8_t *src = data(pix);
    if (!src || pitch < (int)w * 3 || !ensure_memfd(c, w, h)) goto done;
    for (uint32_t y = 0; y < h; ++y) {
        const uint8_t *p = src + (size_t)y * pitch;
        uint8_t *row = c->map + (size_t)y * w * 4;
        for (uint32_t x = 0; x < w; ++x, p += 3, row += 4) {
            row[0] = p[2]; row[1] = p[1]; row[2] = p[0]; row[3] = 255;
        }
    }
    ok = true;
done:
    if (loader) unref(loader);
    dlclose(lib);
    return ok;
}

static bool open_still(Clip *c, bool png) {
    // Pin each parent in turn. Never resolve a symlink or reopen by name.
    int fd = open("/", O_PATH | O_DIRECTORY | O_CLOEXEC);
    char *rest = c->path + 1;
    while (fd >= 0 && rest) {
        char *part = strsep(&rest, "/");
        if (!*part) continue;
        if (!strcmp(part, "..")) { close(fd); return false; }
        int mode = rest ? O_PATH | O_DIRECTORY : O_RDONLY | O_NONBLOCK;
        int next = openat(fd, part, mode | O_NOFOLLOW | O_CLOEXEC);
        close(fd);
        fd = next;
    }
    if (fd < 0) return false;
    struct stat st;
    if (fstat(fd, &st) || !S_ISREG(st.st_mode) || st.st_size <= 0 || st.st_size > STILL_MAX_BYTES) {
        close(fd);
        return false;
    }
    size_t n = (size_t)st.st_size, off = 0;
    uint8_t *bytes = malloc(n);
    while (bytes && off < n) {
        ssize_t got = read(fd, bytes + off, n - off);
        if (got < 0 && errno == EINTR) continue;
        if (got <= 0) break;
        off += (size_t)got;
    }
    close(fd);
    uint32_t w, h;
    bool ok = off == n && still_dimensions(bytes, n, png, &w, &h) &&
        (png ? decode_png(c, bytes, n, w, h) : decode_jpeg(c, bytes, n, w, h));
    free(bytes);
    // F_SEAL_WRITE requires the last writable shared mapping to be gone.
    if (!ok || munmap(c->map, c->map_size)) return false;
    c->map = NULL;
    c->map_size = 0;
    if (fcntl(c->memfd, F_ADD_SEALS, F_SEAL_WRITE | F_SEAL_SEAL) < 0) return false;
    c->vcur_w = w;
    c->vcur_h = h;
    c->open = c->has_video = c->has_vcur = true;
    return true;
}

bool iso_clip_open(uint32_t i, const uint8_t *path, size_t n, double speed, bool loop, bool audio) {
    if (i >= MEDIA_MAX_CLIPS) return false;
    if (n == 0) { clip_clear(&clips[i]); return false; }
    if (!path || n >= PATH_MAX ||
        memchr(path, 0, n) || path[0] != '/' || !(speed > 0.0 && speed <= 8.0)) {
        return false;
    }
    Clip *c = &clips[i];
    clip_clear(c);
    memcpy(c->path, path, n);
    c->path[n] = '\0';
    c->path_len = n;
    c->speed = speed;
    c->loop = loop;

    const char *ext = strrchr(c->path, '.');
    if (ext && (!strcasecmp(ext, ".png") || !strcasecmp(ext, ".jpg") || !strcasecmp(ext, ".jpeg"))) {
        c->still = true;
        if (!audio && open_still(c, !strcasecmp(ext, ".png"))) return true;
        clip_clear(c);
        return false;
    }

    // Pin one regular descriptor without following symlinks and share it with each helper.
    c->clip_fd = open_regular_nofollow(c->path, c->path_len);
    if (c->clip_fd < 0) {
        clip_clear(c);
        return false;
    }

    // Query info via short-lived helper.
    Helper info = { .pid = 0, .fd = -1, .last = -1 };
    if (!helper_start(&info, "info", c->path, c->path_len, c->clip_fd)) {
        clip_clear(c);
        return false;
    }
    char tag[4];
    uint32_t len = 0;
    uint64_t deadline = now_ms() + MEDIA_OPEN_MS;
    if (!read_tag_len(&info, tag, &len, deadline) || memcmp(tag, "INFO", 4) != 0 ||
        len == 0 || len > MEDIA_MAX_TEXT) {
        helper_stop(&info);
        clip_clear(c);
        return false;
    }
    char *json = malloc((size_t)len + 1u);
    if (!json) { helper_stop(&info); clip_clear(c); return false; }
    bool got = io_all(&info, false, (uint8_t *)json, len, deadline);
    helper_stop(&info);
    if (!got) { free(json); clip_clear(c); return false; }
    json[len] = '\0';
    bool has_v = false, has_a = false;
    uint64_t dur_ns = 0;
    bool parsed = parse_info_json(json, &has_v, &has_a, &dur_ns);
    free(json);
    if (!parsed) { clip_clear(c); return false; }

    c->length_samples = (int64_t)(((__uint128_t)dur_ns * 48000u + 500000000u) / 1000000000u);
    if (c->length_samples <= 0) { clip_clear(c); return false; }
    c->has_video = has_v;
    c->has_audio = audio;

    if (has_v) {
        if (!video_restart(c)) { clip_clear(c); return false; }
    } else if (!audio) {
        clip_clear(c);
        return false;
    }
    if (audio) {
        c->cache = calloc(MEDIA_CACHE_SAMPLES, sizeof(float));
        if (!c->cache || !has_a || !audio_restart(c, false)) { clip_clear(c); return false; }
    }
    c->open = true;
    return true;
}

static bool bind_frame(Clip *c, uint64_t token, uint32_t *w, uint32_t *h) {
    if (!c->has_vcur || c->memfd < 0) return false;
    if (c->bound_token) {
        (void)blood_dmabuf_unbind(c->bound_token);
        c->bound_token = 0;
    }
    BloodDmaImport im;
    memset(&im, 0, sizeof im);
    im.width = c->vcur_w;
    im.height = c->vcur_h;
    im.fourcc = BLOOD_DRM_AR24;
    im.count = 1;
    im.sync_fd = -1;
    im.planes[0].fd = c->memfd;
    im.planes[0].offset = 0;
    im.planes[0].stride = c->vcur_w * 4u;
    if (blood_dmabuf_import_dmabuf(token, &im) != 0) return false;
    c->bound_token = token;
    *w = c->vcur_w;
    *h = c->vcur_h;
    return true;
}

bool iso_clip_frame(uint32_t i, uint64_t token, uint64_t slot, uint32_t fps, uint32_t *w, uint32_t *h) {
    if (i >= MEDIA_MAX_CLIPS || !clips[i].open || !clips[i].has_video || !fps || !w || !h) return false;
    Clip *c = &clips[i];
    if (c->still) return bind_frame(c, token, w, h);
    int64_t due = (int64_t)(((double)slot + 0.5) * 48000.0 * c->speed / (double)fps);
    if (c->loop) due %= c->length_samples;
    if (due < c->video.last && !video_restart(c)) {
        *w = c->video.timed_out ? 1u : 2u;
        return false;
    }
    c->video.last = due;

    if (c->vread_stage != 0) {
        int pr = video_poll(c, 3, NULL);
        if (pr < 0) {
            *w = c->video.timed_out ? 1u : 2u;
            return false;
        }
    }
    // Let ordinary advancing catch-up run via the non-blocking reader; cap only
    // non-advancing or overly dense pictures and hold the current picture when hit.
    unsigned excess_steps = 0;
    size_t excess_bytes = 0;
    uint64_t excess_us = 0;
    bool has_max_pts = false;
    int64_t max_pts = 0;

    while (c->has_vnext && (c->vnext_pos <= due || !c->has_vcur)) {
        bool advancing = !has_max_pts || c->vnext_pos >= max_pts + MEDIA_VIDEO_MIN_STEP;
        if (!advancing && c->has_vcur &&
            (excess_steps >= MEDIA_VIDEO_EXCESS_STEPS ||
             excess_bytes >= MEDIA_VIDEO_EXCESS_BYTES ||
             excess_us >= MEDIA_VIDEO_EXCESS_US)) {
            break;
        }
        if (!ensure_memfd(c, c->vnext_w, c->vnext_h)) { *w = 2u; return false; }
        memcpy(c->map, c->vnext_buf, (size_t)c->vnext_w * (size_t)c->vnext_h * 4u);
        c->vcur_w = c->vnext_w;
        c->vcur_h = c->vnext_h;
        c->has_vcur = true;
        int64_t accepted_pts = c->vnext_pos;
        c->has_vnext = false;
        if (!c->video.ended) {
            uint64_t t0 = now_us();
            if (!video_request_next(c)) {
                *w = c->video.timed_out ? 1u : 2u;
                return false;
            }
            size_t step_bytes = 0;
            int pr = video_poll(c, 2, &step_bytes);
            if (pr < 0) {
                *w = c->video.timed_out ? 1u : 2u;
                return false;
            }
            uint64_t t1 = now_us();
            if (advancing) {
                max_pts = accepted_pts;
                has_max_pts = true;
            } else {
                excess_steps++;
                excess_bytes += step_bytes;
                if (t1 > t0) excess_us += t1 - t0;
            }
            if (pr == 0) break;
        }
    }
    if (!bind_frame(c, token, w, h)) { *w = 2u; return false; }
    return true;
}

static void cache_zero_range(Clip *c, int64_t from, int64_t to) {
    if (!c->cache || to <= from) return;
    int64_t start = from;
    if (to - start > MEDIA_CACHE_SAMPLES) start = to - MEDIA_CACHE_SAMPLES;
    for (int64_t p = start; p < to; ++p) {
        c->cache[(uint64_t)p % MEDIA_CACHE_SAMPLES] = 0.0f;
    }
    if (c->cache_end <= c->cache_from || start > c->cache_end) {
        c->cache_from = start;
        c->cache_end = to;
    } else {
        if (to > c->cache_end) c->cache_end = to;
        if (c->cache_end - c->cache_from > MEDIA_CACHE_SAMPLES) {
            c->cache_from = c->cache_end - MEDIA_CACHE_SAMPLES;
        }
    }
}

static void cache_append_pcm(Clip *c, int64_t u_base, const float *src, int64_t count) {
    if (!c->cache || !src || count <= 0) return;
    int64_t u_end = u_base + count;
    if (c->cache_end > c->cache_from && u_base > c->cache_end) {
        if (u_base - c->cache_end <= MEDIA_CACHE_SAMPLES / 2) {
            cache_zero_range(c, c->cache_end, u_base);
        } else {
            c->cache_from = u_base;
            c->cache_end = u_base;
        }
    }
    int64_t start = u_base;
    if (u_end - start > MEDIA_CACHE_SAMPLES) start = u_end - MEDIA_CACHE_SAMPLES;
    for (int64_t p = start; p < u_end; ++p) {
        c->cache[(uint64_t)p % MEDIA_CACHE_SAMPLES] = src[p - u_base];
    }
    if (c->cache_end <= c->cache_from) {
        c->cache_from = start;
        c->cache_end = u_end;
    } else {
        if (start < c->cache_from) c->cache_from = start;
        if (u_end > c->cache_end) c->cache_end = u_end;
        if (c->cache_end - c->cache_from > MEDIA_CACHE_SAMPLES) {
            c->cache_from = c->cache_end - MEDIA_CACHE_SAMPLES;
        }
    }
}

bool iso_clip_pcm(uint32_t i, uint64_t start, float *dst, size_t n) {
    if (i >= MEDIA_MAX_CLIPS || !clips[i].open || !clips[i].has_audio || !clips[i].cache || !dst) return false;
    Clip *c = &clips[i];
    // Charge the discard budget only for packets wholly before the requested sample.
    uint64_t call_start_us = now_us();
    if (c->audio_win_start == 0 || call_start_us < c->audio_win_start ||
        call_start_us - c->audio_win_start >= MEDIA_AUDIO_WIN_US) {
        c->audio_win_start = call_start_us;
        c->audio_win_us = 0;
        c->audio_win_steps = 0;
        c->audio_win_bytes = 0;
    }
    uint64_t hard_deadline = (call_start_us / 1000u) + MEDIA_SAMPLE_MS;
    bool discard_exhausted = (c->audio_win_steps >= MEDIA_AUDIO_WIN_MAX_STEPS ||
                              c->audio_win_bytes >= MEDIA_AUDIO_WIN_MAX_BYTES ||
                              c->audio_win_us >= MEDIA_AUDIO_WIN_MAX_US);
    for (size_t j = 0; j < n; ++j) {
        int64_t raw_pos = (int64_t)(((double)(start + j)) * c->speed);
        if (!c->loop && raw_pos >= c->length_samples) {
            dst[j] = 0.0f;
            continue;
        }
        if (raw_pos >= c->cache_from && raw_pos < c->cache_end) {
            dst[j] = c->cache[(uint64_t)raw_pos % MEDIA_CACHE_SAMPLES];
            continue;
        }
        // Keep trailing outputs (stream, archive, monitor, Cover) from restarting the decoder.
        if (c->audio_max >= 0 && raw_pos < c->audio_max) {
            if (c->audio_max - raw_pos <= MEDIA_CACHE_SAMPLES) {
                dst[j] = 0.0f;
                continue;
            }
            // Genuine backward reset (such as restart_on_activate).
            int64_t target_epoch = c->loop ? (raw_pos / c->length_samples) : 0;
            c->cache_from = raw_pos;
            c->cache_end = raw_pos;
            c->audio_epoch = target_epoch;
            c->audio_max = raw_pos;
            if (!audio_restart(c, false)) return false;
        }
        if (raw_pos > c->audio_max) c->audio_max = raw_pos;

        int64_t target_epoch = c->loop ? (raw_pos / c->length_samples) : 0;

        if (target_epoch > c->audio_epoch) {
            if (c->cache_end > c->cache_from && target_epoch == c->audio_epoch + 1) {
                int64_t boundary = target_epoch * c->length_samples;
                if (boundary > c->cache_end && boundary - c->cache_end <= MEDIA_CACHE_SAMPLES / 2) {
                    cache_zero_range(c, c->cache_end, boundary);
                }
            }
            c->audio_epoch = target_epoch;
            if (!audio_restart(c, true)) return false;
        }

        while (c->has_anext) {
            int64_t u_base = c->audio_epoch * c->length_samples + c->anext_from;
            int64_t u_end = u_base + (int64_t)c->anext_len;
            if (c->loop) {
                int64_t epoch_end = (c->audio_epoch + 1) * c->length_samples;
                if (u_base >= epoch_end) {
                    c->has_anext = false;
                    break;
                }
                if (u_end > epoch_end) u_end = epoch_end;
            }
            if (raw_pos >= u_end) {
                if (u_end > c->cache_end && raw_pos - u_end < MEDIA_CACHE_SAMPLES) {
                    int64_t slice_from = (c->cache_end > u_base && c->cache_end < u_end) ? c->cache_end : u_base;
                    if (u_end - slice_from > MEDIA_CACHE_SAMPLES / 2) slice_from = u_end - MEDIA_CACHE_SAMPLES / 2;
                    cache_append_pcm(c, slice_from, c->anext_buf + (size_t)(slice_from - u_base), u_end - slice_from);
                }
                if (discard_exhausted ||
                    c->audio_win_steps >= MEDIA_AUDIO_WIN_MAX_STEPS ||
                    c->audio_win_bytes >= MEDIA_AUDIO_WIN_MAX_BYTES ||
                    c->audio_win_us >= MEDIA_AUDIO_WIN_MAX_US) {
                    discard_exhausted = true;
                    break;
                }
                uint64_t t0 = now_us();
                size_t step_bytes = 0;
                if (!audio_step(c, hard_deadline, &step_bytes)) return false;
                uint64_t t1 = now_us();
                // Charge only if the newly decoded packet is still wholly before raw_pos.
                int64_t new_end = c->has_anext
                    ? (c->audio_epoch * c->length_samples + c->anext_from + (int64_t)c->anext_len)
                    : (raw_pos + 1);
                if (c->loop && new_end > (c->audio_epoch + 1) * c->length_samples) {
                    new_end = (c->audio_epoch + 1) * c->length_samples;
                }
                if (raw_pos >= new_end) {
                    if (t1 > t0) c->audio_win_us += t1 - t0;
                    c->audio_win_steps++;
                    c->audio_win_bytes += step_bytes;
                }
                continue;
            }
            if (raw_pos < u_base) {
                if (u_base - raw_pos <= MEDIA_CACHE_SAMPLES / 2) {
                    int64_t fill_to = raw_pos + (int64_t)(n - j);
                    if (fill_to > u_base) fill_to = u_base;
                    int64_t fill_from = (c->cache_end > c->cache_from && c->cache_end <= raw_pos) ? c->cache_end : raw_pos;
                    cache_zero_range(c, fill_from, fill_to);
                }
                break;
            }
            int64_t fill_from = (c->cache_end > c->cache_from && c->cache_end > u_base && c->cache_end <= raw_pos)
                ? c->cache_end : u_base;
            int64_t fill_to = u_end;
            if (fill_to - fill_from > MEDIA_CACHE_SAMPLES / 2) {
                fill_to = raw_pos + 16384;
                if (fill_to > u_end) fill_to = u_end;
                if (fill_to - fill_from > MEDIA_CACHE_SAMPLES / 2) fill_from = fill_to - MEDIA_CACHE_SAMPLES / 2;
            }
            cache_append_pcm(c, fill_from, c->anext_buf + (size_t)(fill_from - u_base), fill_to - fill_from);
            break;
        }
        if (c->audio.poisoned) return false;
        if (!c->has_anext && raw_pos >= c->cache_end) {
            int64_t fill_to = raw_pos + (int64_t)(n - j);
            if (c->loop) {
                int64_t epoch_end = (c->audio_epoch + 1) * c->length_samples;
                if (fill_to > epoch_end) fill_to = epoch_end;
            } else if (fill_to > c->length_samples) {
                fill_to = c->length_samples;
            }
            if (fill_to > raw_pos) {
                int64_t fill_from = (c->cache_end > c->cache_from && c->cache_end <= raw_pos) ? c->cache_end : raw_pos;
                cache_zero_range(c, fill_from, fill_to);
            }
        }
        dst[j] = (raw_pos >= c->cache_from && raw_pos < c->cache_end)
            ? c->cache[(uint64_t)raw_pos % MEDIA_CACHE_SAMPLES] : 0.0f;
    }
    return true;
}

// --- Atomic no-follow picture file handles & immutable sealed memfd stills ---
enum { PIC_FILE_SLOTS = 16, STILL_POOL_SLOTS = 384, STILL_BIND_SLOTS = 256 };

static pthread_mutex_t pic_file_lock = PTHREAD_MUTEX_INITIALIZER;
static int pic_fds[PIC_FILE_SLOTS];
static bool pic_fds_ready = false;

int64_t iso_picture_open(const uint8_t *path, size_t n, uint64_t max_bytes, uint64_t *size) {
    if (!path || !n || n >= PATH_MAX || memchr(path, 0, n) || path[0] != '/' || !size) return -1;
    char cpath[PATH_MAX];
    memcpy(cpath, path, n);
    cpath[n] = '\0';
    int fd = open("/", O_PATH | O_DIRECTORY | O_CLOEXEC);
    char *rest = cpath + 1;
    bool had_part = false;
    while (fd >= 0 && rest) {
        char *part = strsep(&rest, "/");
        if (!*part) {
            if (!rest) { close(fd); fd = -1; break; }
            continue;
        }
        if (!strcmp(part, ".") || !strcmp(part, "..")) { close(fd); fd = -1; break; }
        had_part = true;
        int mode = rest ? (O_PATH | O_DIRECTORY) : (O_RDONLY | O_NONBLOCK);
        int next = openat(fd, part, mode | O_NOFOLLOW | O_CLOEXEC);
        close(fd);
        fd = next;
    }
    if (!had_part && fd >= 0) { close(fd); fd = -1; }
    if (fd < 0) return -1;
    struct stat st;
    if (fstat(fd, &st) || !S_ISREG(st.st_mode) || st.st_size < 0 || (uint64_t)st.st_size > max_bytes) {
        close(fd);
        return -1;
    }
    pthread_mutex_lock(&pic_file_lock);
    if (!pic_fds_ready) {
        for (unsigned i = 0; i < PIC_FILE_SLOTS; ++i) pic_fds[i] = -1;
        pic_fds_ready = true;
    }
    int64_t handle = -1;
    for (unsigned i = 0; i < PIC_FILE_SLOTS; ++i) {
        if (pic_fds[i] < 0) {
            pic_fds[i] = fd;
            handle = (int64_t)(i + 1u);
            break;
        }
    }
    pthread_mutex_unlock(&pic_file_lock);
    if (handle < 0) { close(fd); return -1; }
    *size = (uint64_t)st.st_size;
    return handle;
}

int64_t iso_picture_read(int64_t handle, uint8_t *dst, size_t n) {
    if (handle < 1 || handle > PIC_FILE_SLOTS || (!dst && n)) return -1;
    pthread_mutex_lock(&pic_file_lock);
    int fd = pic_fds_ready ? pic_fds[handle - 1] : -1;
    pthread_mutex_unlock(&pic_file_lock);
    if (fd < 0) return -1;
    if (!n) return 0;
    ssize_t got;
    do { got = read(fd, dst, n); } while (got < 0 && errno == EINTR);
    return got < 0 ? -1 : (int64_t)got;
}

void iso_picture_close(int64_t handle) {
    if (handle < 1 || handle > PIC_FILE_SLOTS) return;
    pthread_mutex_lock(&pic_file_lock);
    int fd = -1;
    if (pic_fds_ready) {
        fd = pic_fds[handle - 1];
        pic_fds[handle - 1] = -1;
    }
    pthread_mutex_unlock(&pic_file_lock);
    if (fd >= 0) close(fd);
}

typedef struct {
    uint64_t id;
    int fd;
    uint32_t w, h;
} StillSlot;

static pthread_mutex_t still_lock = PTHREAD_MUTEX_INITIALIZER;
static StillSlot still_pool[STILL_POOL_SLOTS];
static uint64_t still_seq = 0;
static _Thread_local uint64_t still_bound[STILL_BIND_SLOTS];

uint64_t iso_still_stage(const uint8_t *pixels, size_t count, uint32_t w, uint32_t h, bool cacheable) {
    if (!pixels || !w || !h || w > 8192 || h > 8192 || (uint64_t)w * h > 67108864 ||
        count != (size_t)w * h * 4u) return 0;
    int fd = memfd_create("isocast-still", MFD_CLOEXEC | MFD_ALLOW_SEALING);
    if (fd < 0) return 0;
    int rc;
    do { rc = ftruncate(fd, (off_t)count); } while (rc < 0 && errno == EINTR);
    if (rc < 0) { close(fd); return 0; }
    void *m = mmap(NULL, count, PROT_READ | PROT_WRITE, MAP_SHARED, fd, 0);
    if (m == MAP_FAILED) { close(fd); return 0; }
    memcpy(m, pixels, count);
    if (munmap(m, count) != 0) { close(fd); return 0; }
    int seals = F_SEAL_SHRINK | F_SEAL_GROW | (cacheable ? F_SEAL_WRITE : 0) | F_SEAL_SEAL;
    if (fcntl(fd, F_ADD_SEALS, seals) < 0) { close(fd); return 0; }
    uint64_t id = 0;
    pthread_mutex_lock(&still_lock);
    for (unsigned i = 0; i < STILL_POOL_SLOTS; ++i) {
        if (!still_pool[i].id) {
            still_seq += 1u;
            id = (still_seq << 8) | (uint64_t)(i + 1u);
            still_pool[i] = (StillSlot){ id, fd, w, h };
            break;
        }
    }
    pthread_mutex_unlock(&still_lock);
    if (!id) close(fd);
    return id;
}

bool iso_still_bind(uint32_t slot, uint64_t still_id, uint64_t token, uint32_t *w, uint32_t *h) {
    if (slot == UINT32_MAX) {
        for (unsigned i = 0; i < STILL_BIND_SLOTS; ++i) {
            if (still_bound[i]) {
                (void)blood_dmabuf_unbind(still_bound[i]);
                still_bound[i] = 0;
            }
        }
        (void)blood_dmabuf_free_bank(19170);
        (void)blood_dmabuf_free_bank(19200);
        (void)blood_dmabuf_free_bank(19201);
        return true;
    }
    if (slot >= STILL_BIND_SLOTS) return false;
    if (still_bound[slot]) {
        (void)blood_dmabuf_unbind(still_bound[slot]);
        still_bound[slot] = 0;
    }
    if (!still_id) return true;
    if (!token || !w || !h) return false;
    unsigned idx = (unsigned)((still_id & 0xffu) - 1u);
    if (idx >= STILL_POOL_SLOTS) return false;
    int dupfd = -1;
    uint32_t sw = 0, sh = 0;
    pthread_mutex_lock(&still_lock);
    if (still_pool[idx].id == still_id && still_pool[idx].fd >= 0) {
        dupfd = fcntl(still_pool[idx].fd, F_DUPFD_CLOEXEC, 0);
        sw = still_pool[idx].w;
        sh = still_pool[idx].h;
    }
    pthread_mutex_unlock(&still_lock);
    if (dupfd < 0) return false;
    BloodDmaImport im;
    memset(&im, 0, sizeof im);
    im.width = sw;
    im.height = sh;
    im.fourcc = BLOOD_DRM_AR24;
    im.count = 1;
    im.sync_fd = -1;
    im.planes[0].fd = dupfd;
    im.planes[0].offset = 0;
    im.planes[0].stride = sw * 4u;
    int32_t rc = blood_dmabuf_import_dmabuf(token, &im);
    close(dupfd);
    if (rc != 0) return false;
    still_bound[slot] = token;
    *w = sw;
    *h = sh;
    return true;
}

void iso_still_drop(uint64_t still_id) {
    if (!still_id) return;
    unsigned idx = (unsigned)((still_id & 0xffu) - 1u);
    if (idx >= STILL_POOL_SLOTS) return;
    int fd = -1;
    pthread_mutex_lock(&still_lock);
    if (still_pool[idx].id == still_id) {
        fd = still_pool[idx].fd;
        still_pool[idx] = (StillSlot){ .id = 0, .fd = -1, .w = 0, .h = 0 };
    }
    pthread_mutex_unlock(&still_lock);
    if (fd >= 0) close(fd);
}

// --- Out-of-process `--svg-render` child runner (Linux) ---
// RLIMIT_AS (1536 MiB), PR_SET_PDEATHSIG(SIGKILL), RLIMIT_NOFILE(16), /proc RSS cap (768 MiB),
// 5 s wall-clock timeout, instant SIGKILL on Stop.

enum {
    SVG_PROC_SLOTS = 8,
    SVG_MAX_INPUT = 16u * 1024u * 1024u,
    SVG_WALL_MS = 5000ULL,
    SVG_MAX_RSS = 768ULL * 1024ULL * 1024ULL,
    SVG_MAX_AS = 1536ULL * 1024ULL * 1024ULL,
};

typedef struct {
    bool in_use;
    pid_t pid;
    int in_fd;
    int out_fd;
    uint8_t *in_buf;
    size_t in_len;
    size_t in_off;
    uint64_t deadline_ns;
} SvgProcSlot;

static pthread_mutex_t svg_proc_lock = PTHREAD_MUTEX_INITIALIZER;
static SvgProcSlot svg_procs[SVG_PROC_SLOTS];

static uint64_t svg_mono_ns(void) {
    struct timespec ts;
    clock_gettime(CLOCK_MONOTONIC, &ts);
    return (uint64_t)ts.tv_sec * 1000000000ULL + (uint64_t)ts.tv_nsec;
}

static uint64_t svg_proc_rss_bytes(pid_t pid) {
    char path[64];
    snprintf(path, sizeof path, "/proc/%d/statm", (int)pid);
    int fd = open(path, O_RDONLY | O_CLOEXEC);
    if (fd < 0) return 0;
    char buf[128];
    ssize_t n = read(fd, buf, sizeof buf - 1);
    close(fd);
    if (n <= 0) return 0;
    buf[n] = '\0';
    const char *p = buf;
    while (*p == ' ' || *p == '\t') p++;
    while (*p >= '0' && *p <= '9') p++;
    while (*p == ' ' || *p == '\t') p++;
    if (*p < '0' || *p > '9') return 0;
    uint64_t rss_pg = 0;
    while (*p >= '0' && *p <= '9') { rss_pg = rss_pg * 10u + (uint64_t)(*p - '0'); p++; }
    long ps = sysconf(_SC_PAGESIZE);
    return (uint64_t)rss_pg * (uint64_t)(ps > 0 ? ps : 4096L);
}

static void svg_slot_kill_reap(SvgProcSlot *s) {
    if (s->in_fd >= 0) { close(s->in_fd); s->in_fd = -1; }
    if (s->out_fd >= 0) { close(s->out_fd); s->out_fd = -1; }
    if (s->in_buf) { free(s->in_buf); s->in_buf = NULL; }
    s->in_len = 0;
    s->in_off = 0;
    if (s->pid > 0) {
        (void)kill(s->pid, SIGKILL);
        int st = 0;
        while (waitpid(s->pid, &st, 0) < 0 && errno == EINTR) {}
        s->pid = 0;
    }
}

int64_t iso_svg_spawn(const uint8_t *exe, size_t exe_len, uint32_t req_w, uint32_t req_h,
                      const uint8_t *data, size_t data_len) {
    if (!exe || exe_len == 0 || exe_len >= PATH_MAX || !data || data_len == 0 || data_len > SVG_MAX_INPUT) {
        return -1;
    }
    char exe_c[PATH_MAX];
    memcpy(exe_c, exe, exe_len);
    exe_c[exe_len] = '\0';
    if (memchr(exe_c, '\0', exe_len) != NULL) return -1;

    uint8_t *buf = (uint8_t *)malloc(16 + data_len);
    if (!buf) return -1;
    buf[0] = 'I'; buf[1] = 'S'; buf[2] = 'V'; buf[3] = 'G';
    buf[4] = (uint8_t)(req_w & 0xffu);
    buf[5] = (uint8_t)((req_w >> 8) & 0xffu);
    buf[6] = (uint8_t)((req_w >> 16) & 0xffu);
    buf[7] = (uint8_t)((req_w >> 24) & 0xffu);
    buf[8] = (uint8_t)(req_h & 0xffu);
    buf[9] = (uint8_t)((req_h >> 8) & 0xffu);
    buf[10] = (uint8_t)((req_h >> 16) & 0xffu);
    buf[11] = (uint8_t)((req_h >> 24) & 0xffu);
    uint32_t dlen = (uint32_t)data_len;
    buf[12] = (uint8_t)(dlen & 0xffu);
    buf[13] = (uint8_t)((dlen >> 8) & 0xffu);
    buf[14] = (uint8_t)((dlen >> 16) & 0xffu);
    buf[15] = (uint8_t)((dlen >> 24) & 0xffu);
    memcpy(buf + 16, data, data_len);

    int in_p[2] = { -1, -1 };
    int out_p[2] = { -1, -1 };
    if (pipe2(in_p, O_CLOEXEC) != 0 || pipe2(out_p, O_CLOEXEC) != 0) {
        free(buf);
        if (in_p[0] >= 0) close(in_p[0]);
        if (in_p[1] >= 0) close(in_p[1]);
        if (out_p[0] >= 0) close(out_p[0]);
        if (out_p[1] >= 0) close(out_p[1]);
        return -1;
    }

    // Preserve only LD_LIBRARY_PATH if set; leak no daemon secrets to the child.
    char ld_env[4096];
    char *envp[2] = { NULL, NULL };
    const char *ld = getenv("LD_LIBRARY_PATH");
    if (ld && ld[0] != '\0' && strlen(ld) + 18 < sizeof ld_env) {
        snprintf(ld_env, sizeof ld_env, "LD_LIBRARY_PATH=%s", ld);
        envp[0] = ld_env;
    }

    long open_max = sysconf(_SC_OPEN_MAX);
    int max_fd = (open_max > 3 && open_max <= 4096) ? (int)open_max : 4096;
    pid_t pid = fork();
    if (pid < 0) {
        free(buf);
        close(in_p[0]); close(in_p[1]); close(out_p[0]); close(out_p[1]);
        return -1;
    }
    if (pid == 0) {
        (void)prctl(PR_SET_PDEATHSIG, SIGKILL);
        if (dup2(in_p[0], STDIN_FILENO) < 0 || dup2(out_p[1], STDOUT_FILENO) < 0) _exit(127);
        int dn = open("/dev/null", O_WRONLY);
        if (dn >= 0) {
            (void)dup2(dn, STDERR_FILENO);
        }
#ifdef __NR_close_range
        if (syscall(__NR_close_range, 3u, ~0u, 0u) != 0)
#endif
        {
            for (int fd = 3; fd < max_fd; ++fd) close(fd);
        }
        struct rlimit as_lim = { (rlim_t)SVG_MAX_AS, (rlim_t)SVG_MAX_AS };
        (void)setrlimit(RLIMIT_AS, &as_lim);
        struct rlimit nf_lim = { 16, 16 };
        (void)setrlimit(RLIMIT_NOFILE, &nf_lim);
        char *argv[] = { exe_c, (char *)"--svg-render", NULL };
        execve(exe_c, argv, envp);
        _exit(127);
    }

    close(in_p[0]);
    close(out_p[1]);
    (void)fcntl(in_p[1], F_SETFL, O_NONBLOCK);
    (void)fcntl(out_p[0], F_SETFL, O_NONBLOCK);

    int64_t slot_id = -1;
    pthread_mutex_lock(&svg_proc_lock);
    for (int i = 0; i < SVG_PROC_SLOTS; ++i) {
        if (!svg_procs[i].in_use) {
            svg_procs[i].in_use = true;
            svg_procs[i].pid = pid;
            svg_procs[i].in_fd = in_p[1];
            svg_procs[i].out_fd = out_p[0];
            svg_procs[i].in_buf = buf;
            svg_procs[i].in_len = 16 + data_len;
            svg_procs[i].in_off = 0;
            svg_procs[i].deadline_ns = svg_mono_ns() + SVG_WALL_MS * 1000000ULL;
            slot_id = i;
            break;
        }
    }
    pthread_mutex_unlock(&svg_proc_lock);
    if (slot_id < 0) {
        free(buf);
        close(in_p[1]);
        close(out_p[0]);
        (void)kill(pid, SIGKILL);
        int st = 0;
        while (waitpid(pid, &st, 0) < 0 && errno == EINTR) {}
    }
    return slot_id;
}

int64_t iso_svg_poll(int64_t handle, uint8_t *dst, size_t cap) {
    if (handle < 0 || handle >= SVG_PROC_SLOTS || !dst || cap == 0) return -2;
    SvgProcSlot *s = &svg_procs[handle];
    if (!s->in_use || s->pid <= 0) return -2;

    if (svg_mono_ns() >= s->deadline_ns) {
        svg_slot_kill_reap(s);
        return -2;
    }
    if (svg_proc_rss_bytes(s->pid) > SVG_MAX_RSS) {
        svg_slot_kill_reap(s);
        return -3;
    }

    struct pollfd fds[2];
    nfds_t nfds = 0;
    int out_idx = -1, in_idx = -1;
    if (s->out_fd >= 0) {
        out_idx = (int)nfds;
        fds[nfds].fd = s->out_fd;
        fds[nfds].events = POLLIN;
        fds[nfds].revents = 0;
        nfds++;
    }
    if (s->in_fd >= 0 && s->in_off < s->in_len) {
        in_idx = (int)nfds;
        fds[nfds].fd = s->in_fd;
        fds[nfds].events = POLLOUT;
        fds[nfds].revents = 0;
        nfds++;
    }
    if (nfds == 0) return -2;

    int prc = poll(fds, nfds, 10);
    if (prc < 0) {
        if (errno == EINTR) return 0;
        svg_slot_kill_reap(s);
        return -2;
    }
    if (in_idx >= 0 && (fds[in_idx].revents & (POLLOUT | POLLERR | POLLHUP))) {
        if (fds[in_idx].revents & (POLLERR | POLLHUP)) {
            close(s->in_fd); s->in_fd = -1;
            free(s->in_buf); s->in_buf = NULL; s->in_len = 0; s->in_off = 0;
        } else {
            size_t rem = s->in_len - s->in_off;
            size_t want = rem > 65536u ? 65536u : rem;
            ssize_t nw = write(s->in_fd, s->in_buf + s->in_off, want);
            if (nw > 0) {
                s->in_off += (size_t)nw;
                if (s->in_off >= s->in_len) {
                    close(s->in_fd); s->in_fd = -1;
                    free(s->in_buf); s->in_buf = NULL; s->in_len = 0; s->in_off = 0;
                }
            } else if (nw < 0 && errno != EAGAIN && errno != EWOULDBLOCK && errno != EINTR) {
                close(s->in_fd); s->in_fd = -1;
                free(s->in_buf); s->in_buf = NULL; s->in_len = 0; s->in_off = 0;
            }
        }
    }
    if (out_idx >= 0 && (fds[out_idx].revents & (POLLIN | POLLHUP | POLLERR))) {
        ssize_t nr = read(s->out_fd, dst, cap);
        if (nr > 0) return (int64_t)nr;
        if (nr == 0) {
            if (s->in_fd >= 0) { close(s->in_fd); s->in_fd = -1; }
            if (s->in_buf) { free(s->in_buf); s->in_buf = NULL; s->in_len = 0; s->in_off = 0; }
            close(s->out_fd); s->out_fd = -1;
            int st = 0;
            pid_t w = 0;
            for (int tries = 0; tries < 50; ++tries) {
                w = waitpid(s->pid, &st, WNOHANG);
                if (w != 0) break;
                struct timespec ts = { 0, 1000000 };
                nanosleep(&ts, NULL);
            }
            if (w <= 0) {
                (void)kill(s->pid, SIGKILL);
                while (waitpid(s->pid, &st, 0) < 0 && errno == EINTR) {}
                s->pid = 0;
                return -2;
            }
            s->pid = 0;
            return (WIFEXITED(st) && WEXITSTATUS(st) == 0) ? -1 : -2;
        }
        if (errno != EAGAIN && errno != EWOULDBLOCK && errno != EINTR) {
            svg_slot_kill_reap(s);
            return -2;
        }
    }
    return 0;
}

void iso_svg_close(int64_t handle) {
    if (handle < 0 || handle >= SVG_PROC_SLOTS) return;
    pthread_mutex_lock(&svg_proc_lock);
    if (svg_procs[handle].in_use) {
        svg_slot_kill_reap(&svg_procs[handle]);
        svg_procs[handle].in_use = false;
    }
    pthread_mutex_unlock(&svg_proc_lock);
}
