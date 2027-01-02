#define _GNU_SOURCE
#include "../../../pkg/frame/dmabuf/include/blood_dmabuf.h"
#include <dlfcn.h>
#include <errno.h>
#include <fcntl.h>
#include <limits.h>
#include <math.h>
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
// Media thread owns every clip slot; blocking helper opens and loop restarts run
// on a persistent background worker pool so the recording loop and Stop never wait.
enum {
    MEDIA_MAX_CLIPS = 72,
    MEDIA_MAX_SIDE = 8192,
    MEDIA_MAX_TEXT = 65536,
    MEDIA_MAX_AUDIO = 16 * 1024 * 1024,
    // Keep a power-of-two ring larger than the trailing-reader history window
    // so packet overshoot never evicts samples needed by lagging mixers.
    MEDIA_HISTORY_SAMPLES = 65536,
    MEDIA_CACHE_SAMPLES = 131072,
    MEDIA_INIT_MS = 60000,
    MEDIA_OPEN_MS = 7500,
    MEDIA_SAMPLE_MS = 10000,
    MEDIA_AUDIO_STALL_MS = 5000,
    MEDIA_RESTART_MS = 5000,
    MEDIA_VIDEO_MIN_STEP = 200,
    MEDIA_VIDEO_EXCESS_STEPS = 16,
    MEDIA_VIDEO_EXCESS_BYTES = 32 * 1024 * 1024,
    MEDIA_VIDEO_EXCESS_US = 8000,
    MEDIA_AUDIO_WIN_US = 30000,
    MEDIA_AUDIO_NORMAL_WAIT_US = 12000,
    MEDIA_AUDIO_OBS_STEPS = 16,
    MEDIA_AUDIO_MIN_AVG_FRAMES = 15,
    MEDIA_AUDIO_OBS_BAD_BYTES = 4 * 1024 * 1024,
    MEDIA_AUDIO_SLOW_WIN_US = 20000,
    MEDIA_AUDIO_HEAVY_PCT = 15,
    MEDIA_AUDIO_TOTAL_PCT = 70,
    MEDIA_AUDIO_LOAD_TTL_US = 100000,
    MEDIA_AUDIO_UNMARK_STEPS = 4,
    MEDIA_AUDIO_UNMARK_FRAMES = 480,
    MEDIA_AUDIO_TH_CLIP_STEPS = 16,
    MEDIA_AUDIO_TH_CLIP_US = 1500,
    MEDIA_AUDIO_TH_CLIP_BYTES = 2 * 1024 * 1024,
    MEDIA_AUDIO_TH_SHARED_STEPS = 48,
    MEDIA_AUDIO_TH_SHARED_US = 4000,
    MEDIA_AUDIO_TH_SHARED_BYTES = 8 * 1024 * 1024,
    MEDIA_AUDIO_DISC_MAX_STEPS = 512,
    MEDIA_AUDIO_DISC_MAX_US = 12000,
    MEDIA_AUDIO_DISC_MAX_BYTES = 4 * 1024 * 1024,
    MEDIA_AUDIO_LOOP_MAX = 96000,
    MEDIA_VLOOP_MAX_SAMPLES = 96000,
    MEDIA_VLOOP_MAX_FRAMES = 32,
    MEDIA_VLOOP_MAX_BYTES = 8 * 1024 * 1024,
    MEDIA_PREFETCH_LEAD_SAMPLES = 24000,
    MEDIA_BG_WORKERS = 8,
    MEDIA_BG_QUEUE_CAP = 48,
    MEDIA_BG_MAX_RESTARTS = 2,
    MEDIA_SLOW_RESTART_US = 150000,
    MEDIA_MAX_COOLDOWN_US = 4000000,
    MEDIA_ERR_CAP = 512,
};

typedef struct {
    pid_t pid;
    int fd;
    int cancel_fd;
    bool ended;
    bool poisoned;
    bool timed_out;
    bool fail_reported;
    char *fail_msg;
    size_t fail_len;
    int64_t last;
} Helper;

typedef struct {
    int64_t pts;
    uint32_t w;
    uint32_t h;
    uint8_t *pixels;
    size_t bytes;
} VLoopFrame;

enum { MEDIA_VR_SLOTS = 2 };

typedef struct {
    int fd;
    uint8_t *map;
    size_t size;
} VBuf;

typedef struct {
    VBuf buf;
    int64_t pos;
    uint32_t w;
    uint32_t h;
} VSlot;

// Per-clip background video reader. Owns the video Helper while running and
// reads validated VBGR payloads straight into F_SEAL_SHRINK|F_SEAL_GROW memfds
// so the media thread never blocks in recv/poll or copies vnext_buf -> memfd.
typedef struct VReader {
    pthread_t thread;
    bool started;
    pthread_mutex_t mu;
    pthread_cond_t cond;
    int cancel_pipe[2];
    Helper video;
    bool stop;
    bool ended;
    bool failed;
    bool timed_out;
    bool oom;
    uint8_t err_kind;
    char *err_msg;
    size_t err_len;
    bool has_due;
    bool skipped;
    int64_t target_due;
    size_t last_payload;
    VSlot q[MEDIA_VR_SLOTS];
    unsigned head;
    unsigned count;
    VBuf spare[MEDIA_VR_SLOTS];
    unsigned spare_count;
} VReader;

typedef struct ClipJob {
    pthread_mutex_t mu;
    int refs;
    bool cancelled;
    bool done;
    bool ok;
    bool oom;
    bool timed_out;
    bool is_open;
    bool restart_audio;
    bool want_audio;
    bool counted_restart;
    int cancel_pipe[2];
    pid_t active_pid;
    int clip_fd;
    char path[PATH_MAX];
    size_t path_len;
    // Output fields transferred to Clip on media thread once done && ok && !cancelled
    bool has_video;
    bool has_audio;
    bool file_has_audio;
    int64_t length_samples;
    Helper video;
    bool has_vnext;
    int64_t vnext_pos;
    uint32_t vnext_w;
    uint32_t vnext_h;
    uint8_t *vnext_buf;
    size_t vnext_cap;
    Helper audio;
    bool has_anext;
    int64_t anext_from;
    float *anext_buf;
    size_t anext_len;
    size_t anext_cap;
    uint64_t elapsed_us;
    uint8_t err_kind; // 0=none, 1=helper FAIL, 2=runtime/spawn/crash, 3=timeout
    char err_op[8];
    char err_msg[MEDIA_ERR_CAP];
} ClipJob;

typedef struct {
    bool inited;
    bool open;
    bool opening;
    bool open_failed;
    bool open_busy;
    bool open_oom;
    uint8_t err_kind;
    char err_op[8];
    char *err_msg;
    bool want_audio;
    char *path;
    size_t path_len;
    double speed;
    bool loop;
    bool has_video;
    bool has_audio;
    bool file_has_audio;
    int clip_fd;
    int64_t length_samples; // at 48000 Hz
    Helper video;
    VReader *vr;
    Helper audio;
    ClipJob *open_job;
    ClipJob *v_job;
    ClipJob *a_job;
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
    // Short looping video cache, single-frame detection, async wrap state
    bool v_single_frame;
    bool v_pass_incomplete;
    bool v_wrap_waiting;
    bool has_last_raw_due;
    int64_t last_raw_due;
    uint64_t last_slot;
    uint32_t v_pass_frames;
    bool vloop_ok;
    bool vloop_ready;
    VLoopFrame *vloop_frames;
    size_t vloop_count;
    size_t vloop_cap;
    size_t vloop_bytes;
    int vloop_cur_idx;
    uint64_t v_restart_not_before_us;
    // Audio lookahead + interleaved stereo 48 kHz unwrapped ring buffer
    float *cache;
    int64_t cache_from;
    int64_t cache_end;
    int64_t audio_epoch;
    int64_t audio_max;
    float *anext_buf;
    size_t anext_len; // stereo frames
    size_t anext_cap;
    int64_t anext_from;
    bool has_anext;
    // Non-blocking pipelined audio read state (kept outside the PCM history ring)
    int aread_stage;
    unsigned aread_inflight;
    uint8_t aread_tx_buf[128];
    size_t aread_tx_pos;
    size_t aread_tx_len;
    uint8_t aread_hdr[8];
    uint8_t aread_pts[8];
    uint8_t *aread_raw;
    size_t aread_raw_cap;
    size_t aread_pos;
    size_t aread_need;
    uint32_t aread_pkt_len;
    uint64_t aread_ns;
    uint64_t aread_wait_since_ms;
    bool aread_tx_closed;
    bool a_epoch_done;
    bool a_throttled;
    bool a_pending_slow;
    bool a_discarding;
    bool has_a_max_end;
    int64_t a_max_end;
    unsigned a_obs_steps;
    uint64_t a_obs_frames;
    uint64_t a_obs_us;
    uint64_t a_obs_out_us;
    size_t a_obs_bad_bytes;
    uint64_t a_slow_us;
    uint64_t a_slow_out_us;
    uint64_t a_load_at_us;
    unsigned a_load_pct;
    unsigned a_heavy_streak;
    uint64_t audio_win_start;
    unsigned a_th_steps;
    uint64_t a_th_us;
    size_t a_th_bytes;
    unsigned a_disc_steps;
    uint64_t a_disc_us;
    size_t a_disc_bytes;
    // Short looping audio buffer, permanent failure flag, async restart state
    float *loop_pcm;
    int64_t loop_filled;
    bool loop_ready;
    bool loop_dirty;
    bool audio_started;
    bool audio_failed;
    bool a_reset_pending;
    int64_t a_reset_pos;
    int64_t a_reset_epoch;
    uint64_t a_restart_not_before_us;
} Clip;

typedef struct {
    uint64_t win_start_us;
    unsigned steps;
    uint64_t us;
    size_t bytes;
} AudioThrottle;

static _Thread_local Clip clips[MEDIA_MAX_CLIPS];
static _Thread_local AudioThrottle g_audio_throttle;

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

static void helper_init(Helper *h) {
    h->pid = 0;
    h->fd = -1;
    h->cancel_fd = -1;
    h->ended = false;
    h->poisoned = false;
    h->timed_out = false;
    h->fail_reported = false;
    h->fail_msg = NULL;
    h->fail_len = 0;
    h->last = -1;
}

static void helper_stop_job(Helper *h, ClipJob *job) {
    pid_t pid = h->pid;
    if (job && pid > 0) {
        pthread_mutex_lock(&job->mu);
        if (job->active_pid == pid) job->active_pid = 0;
        pthread_mutex_unlock(&job->mu);
    }
    if (h->fd >= 0) {
        shutdown(h->fd, SHUT_RDWR);
        close(h->fd);
        h->fd = -1;
    }
    if (pid > 0) {
        kill(pid, SIGKILL);
        int status = 0;
        while (waitpid(pid, &status, 0) < 0 && errno == EINTR) {}
        h->pid = 0;
    }
    h->ended = false;
    h->poisoned = false;
    h->timed_out = false;
    h->fail_reported = false;
    free(h->fail_msg);
    h->fail_msg = NULL;
    h->fail_len = 0;
    h->last = -1;
}

static void helper_stop(Helper *h) {
    helper_stop_job(h, NULL);
}

static bool io_all(Helper *h, bool writing, uint8_t *buf, size_t len, uint64_t deadline) {
    if (h->poisoned || h->fd < 0) return false;
    size_t pos = 0;
    while (pos < len) {
        uint64_t now = now_ms();
        if (now >= deadline) { h->timed_out = true; h->poisoned = true; return false; }
        int wait_ms = (int)(deadline - now > 500u ? 500u : deadline - now);
        struct pollfd pfds[2];
        nfds_t nfds = 1;
        pfds[0].fd = h->fd;
        pfds[0].events = writing ? POLLOUT : POLLIN;
        pfds[0].revents = 0;
        if (h->cancel_fd >= 0) {
            pfds[1].fd = h->cancel_fd;
            pfds[1].events = POLLIN;
            pfds[1].revents = 0;
            nfds = 2;
        }
        int pr = poll(pfds, nfds, wait_ms);
        if (pr < 0) {
            if (errno == EINTR) continue;
            h->poisoned = true;
            return false;
        }
        if (pr == 0) continue;
        if (nfds == 2 && (pfds[1].revents & (POLLIN | POLLHUP | POLLERR))) {
            h->poisoned = true;
            return false;
        }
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
        struct pollfd pfds[2];
        nfds_t nfds = 1;
        pfds[0].fd = h->fd;
        pfds[0].events = POLLOUT;
        pfds[0].revents = 0;
        if (h->cancel_fd >= 0) {
            pfds[1].fd = h->cancel_fd;
            pfds[1].events = POLLIN;
            pfds[1].revents = 0;
            nfds = 2;
        }
        int pr = poll(pfds, nfds, wait_ms);
        if (pr < 0) {
            if (errno == EINTR) continue;
            h->poisoned = true;
            return false;
        }
        if (pr == 0) continue;
        if (nfds == 2 && (pfds[1].revents & (POLLIN | POLLHUP | POLLERR))) {
            h->poisoned = true;
            return false;
        }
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
        int saved_err = errno;
        close(dir);
        if (next < 0) { errno = saved_err; return -1; }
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

static void copy_clean_err_redacted(char *dst, size_t cap, const char *src, size_t len,
                                    const char *clip_path, size_t clip_path_len) {
    if (!dst || cap == 0) return;
    if (!src || len == 0) { dst[0] = '\0'; return; }
    static const char repl[] = "media file";
    const size_t rlen = sizeof repl - 1u;
    size_t out = 0, i = 0;
    while (i < len && out < cap - 1u) {
        if (clip_path && clip_path_len > 0 && len - i >= clip_path_len &&
            memcmp(src + i, clip_path, clip_path_len) == 0) {
            size_t take = (cap - 1u - out < rlen) ? (cap - 1u - out) : rlen;
            memcpy(dst + out, repl, take);
            out += take;
            i += clip_path_len;
            continue;
        }
        unsigned char ch = (unsigned char)src[i++];
        dst[out++] = (ch < 0x20u || ch == 0x7fu) ? ' ' : (char)ch;
    }
    dst[out] = '\0';
}

static void job_set_err(ClipJob *j, uint8_t kind, const char *op, const char *msg, size_t len) {
    if (!j || j->err_kind != 0) return;
    j->err_kind = kind;
    snprintf(j->err_op, sizeof j->err_op, "%s", op ? op : "video");
    copy_clean_err_redacted(j->err_msg, sizeof j->err_msg, msg, len, j->path, j->path_len);
}

static void job_note_helper_err(ClipJob *j, const Helper *h, const char *op) {
    if (!j || j->err_kind != 0 || !h) return;
    if (h->fail_reported) {
        job_set_err(j, 1u, op, h->fail_msg, h->fail_len);
    } else if (h->timed_out) {
        job_set_err(j, 3u, op, NULL, 0u);
    } else {
        job_set_err(j, 2u, op, NULL, 0u);
    }
}

static void clip_set_err(Clip *c, uint8_t kind, const char *op, const char *msg, size_t len,
                         const char *clip_path, size_t clip_path_len) {
    if (!c) return;
    free(c->err_msg);
    c->err_msg = NULL;
    c->err_kind = kind;
    snprintf(c->err_op, sizeof c->err_op, "%s", op ? op : "video");
    if (msg && len > 0) {
        char buf[MEDIA_ERR_CAP];
        copy_clean_err_redacted(buf, sizeof buf, msg, len, clip_path, clip_path_len);
        size_t n = strlen(buf);
        if (n > 0) {
            c->err_msg = malloc(n + 1u);
            if (c->err_msg) memcpy(c->err_msg, buf, n + 1u);
        }
    }
}

static bool read_tag_len(Helper *h, char tag[4], uint32_t *len, uint64_t deadline) {
    uint8_t hdr[8];
    if (!io_all(h, false, hdr, 8, deadline)) return false;
    memcpy(tag, hdr, 4);
    *len = get_u32_le(hdr + 4);
    if (memcmp(tag, "FAIL", 4) == 0) {
        h->fail_reported = true;
        free(h->fail_msg);
        h->fail_msg = NULL;
        h->fail_len = 0;
        if (*len > 0 && *len <= MEDIA_MAX_TEXT) {
            // Keep the full FAIL body so job_note_helper_err can replace the
            // known clip path before truncating to MEDIA_ERR_CAP.
            char *raw = malloc((size_t)*len);
            if (raw) {
                if (io_all(h, false, (uint8_t *)raw, (size_t)*len, deadline)) {
                    h->fail_msg = raw;
                    h->fail_len = (size_t)*len;
                } else {
                    free(raw);
                }
            } else {
                (void)skip_bytes(h, (size_t)*len, deadline);
            }
        }
        h->poisoned = true;
        return false;
    }
    return true;
}

static bool helper_start_job(Helper *h, ClipJob *job, const char *op, const char *path,
                             size_t path_len, int clip_fd, uint64_t init_deadline, uint64_t open_deadline) {
    helper_stop_job(h, job);
    if (job) {
        pthread_mutex_lock(&job->mu);
        bool dead = job->cancelled;
        pthread_mutex_unlock(&job->mu);
        if (dead) return false;
    }
    char exe[PATH_MAX];
    if (path_len == 0 || path_len > 4096 || clip_fd < 0) return false;
    if (!find_helper_exe(exe, sizeof exe)) {
        job_set_err(job, 2u, "start", "isocast-media helper not found", sizeof "isocast-media helper not found" - 1u);
        return false;
    }
    int sv[2];
    if (socketpair(AF_UNIX, SOCK_STREAM | SOCK_CLOEXEC, 0, sv) != 0) {
        job_set_err(job, 2u, "start", "could not start isocast-media", sizeof "could not start isocast-media" - 1u);
        return false;
    }
    int sock_buf = 4 * 1024 * 1024;
    (void)setsockopt(sv[0], SOL_SOCKET, SO_RCVBUF, &sock_buf, sizeof sock_buf);
    (void)setsockopt(sv[1], SOL_SOCKET, SO_SNDBUF, &sock_buf, sizeof sock_buf);
    char pid_str[32];
    snprintf(pid_str, sizeof pid_str, "%ld", (long)getpid());
    pid_t pid = fork();
    if (pid < 0) {
        close(sv[0]);
        close(sv[1]);
        job_set_err(job, 2u, "start", "could not start isocast-media", sizeof "could not start isocast-media" - 1u);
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
    h->cancel_fd = job ? job->cancel_pipe[0] : -1;
    h->ended = false;
    h->poisoned = false;
    h->timed_out = false;
    h->fail_reported = false;
    h->fail_msg = NULL;
    h->fail_len = 0;
    h->last = -1;

    if (job) {
        pthread_mutex_lock(&job->mu);
        job->active_pid = pid;
        bool dead = job->cancelled;
        pthread_mutex_unlock(&job->mu);
        if (dead) {
            helper_stop_job(h, job);
            return false;
        }
    }

    char tag[4];
    uint32_t len = 0;
    if (!read_tag_len(h, tag, &len, init_deadline) || memcmp(tag, "INIT", 4) != 0 || len != 0) {
        job_note_helper_err(job, h, op);
        helper_stop_job(h, job);
        return false;
    }
    if (!send_record_with_fd(h, "PATH", (const uint8_t *)path, path_len, clip_fd, open_deadline)) {
        job_note_helper_err(job, h, op);
        helper_stop_job(h, job);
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

static const size_t MEDIA_GLOBAL_VIDEO_MAX_BYTES = 512u * 1024u * 1024u;
static const size_t MEDIA_GLOBAL_VLOOP_MAX_BYTES = 64u * 1024u * 1024u;
static pthread_mutex_t g_mem_lock = PTHREAD_MUTEX_INITIALIZER;
static size_t g_video_bytes = 0;
static size_t g_vloop_bytes = 0;

static bool video_bytes_reserve(size_t bytes) {
    if (bytes == 0) return true;
    pthread_mutex_lock(&g_mem_lock);
    bool ok = bytes <= MEDIA_GLOBAL_VIDEO_MAX_BYTES &&
              g_video_bytes <= MEDIA_GLOBAL_VIDEO_MAX_BYTES - bytes;
    if (ok) g_video_bytes += bytes;
    pthread_mutex_unlock(&g_mem_lock);
    return ok;
}

static void video_bytes_release(size_t bytes) {
    if (bytes == 0) return;
    pthread_mutex_lock(&g_mem_lock);
    g_video_bytes = (g_video_bytes >= bytes) ? (g_video_bytes - bytes) : 0u;
    pthread_mutex_unlock(&g_mem_lock);
}

static bool vloop_bytes_reserve(size_t bytes) {
    if (bytes == 0) return true;
    pthread_mutex_lock(&g_mem_lock);
    bool ok = bytes <= MEDIA_GLOBAL_VLOOP_MAX_BYTES &&
              g_vloop_bytes <= MEDIA_GLOBAL_VLOOP_MAX_BYTES - bytes &&
              bytes <= MEDIA_GLOBAL_VIDEO_MAX_BYTES &&
              g_video_bytes <= MEDIA_GLOBAL_VIDEO_MAX_BYTES - bytes;
    if (ok) {
        g_vloop_bytes += bytes;
        g_video_bytes += bytes;
    }
    pthread_mutex_unlock(&g_mem_lock);
    return ok;
}

static void vloop_bytes_release(size_t bytes) {
    if (bytes == 0) return;
    pthread_mutex_lock(&g_mem_lock);
    g_vloop_bytes = (g_vloop_bytes >= bytes) ? (g_vloop_bytes - bytes) : 0u;
    g_video_bytes = (g_video_bytes >= bytes) ? (g_video_bytes - bytes) : 0u;
    pthread_mutex_unlock(&g_mem_lock);
}

static bool video_step_into(Helper *h, bool *has_vnext, int64_t *vnext_pos,
                            uint32_t *vnext_w, uint32_t *vnext_h,
                            uint8_t **vnext_buf, size_t *vnext_cap,
                            uint64_t deadline, size_t *bytes_out, bool *oom_out) {
    if (bytes_out) *bytes_out = 0;
    if (h->ended) { *has_vnext = false; return true; }
    if (!send_record(h, "NEXT", NULL, 0, deadline)) return false;
    char tag[4];
    uint32_t len = 0;
    if (!read_tag_len(h, tag, &len, deadline)) return false;
    if (memcmp(tag, "END!", 4) == 0 && len == 0) {
        h->ended = true;
        *has_vnext = false;
        return true;
    }
    if (memcmp(tag, "VBGR", 4) != 0 || len < 20) {
        h->poisoned = true;
        return false;
    }
    uint8_t meta[16];
    if (!io_all(h, false, meta, 16, deadline)) return false;
    uint64_t ns = get_u64_le(meta);
    uint32_t w = get_u32_le(meta + 8);
    uint32_t hgt = get_u32_le(meta + 12);
    size_t payload = (size_t)len - 16u;
    if (w == 0 || w > MEDIA_MAX_SIDE || hgt == 0 || hgt > MEDIA_MAX_SIDE ||
        payload != (size_t)w * (size_t)hgt * 4u) {
        h->poisoned = true;
        return false;
    }
    if (payload > *vnext_cap) {
        size_t grow = payload - *vnext_cap;
        if (!video_bytes_reserve(grow)) {
            if (oom_out) *oom_out = true;
            return false;
        }
        uint8_t *nb = realloc(*vnext_buf, payload);
        if (!nb) {
            video_bytes_release(grow);
            if (oom_out) *oom_out = true;
            return false;
        }
        *vnext_buf = nb;
        *vnext_cap = payload;
    }
    if (!io_all(h, false, *vnext_buf, payload, deadline)) return false;
    *vnext_pos = (int64_t)(((__uint128_t)ns * 48000u + 500000000u) / 1000000000u);
    *vnext_w = w;
    *vnext_h = hgt;
    *has_vnext = true;
    if (bytes_out) *bytes_out = payload;
    return true;
}

static bool audio_step_into(Helper *h, bool *has_anext, int64_t *anext_from,
                            float **anext_buf, size_t *anext_len, size_t *anext_cap,
                            uint64_t deadline, size_t *bytes_out) {
    if (bytes_out) *bytes_out = 0;
    if (h->ended) { *has_anext = false; return true; }
    if (!send_record(h, "NEXT", NULL, 0, deadline)) return false;
    char tag[4];
    uint32_t len = 0;
    if (!read_tag_len(h, tag, &len, deadline)) return false;
    if (memcmp(tag, "END!", 4) == 0 && len == 0) {
        h->ended = true;
        *has_anext = false;
        return true;
    }
    if (memcmp(tag, "AF32", 4) != 0 || len < 16 || len - 8u > MEDIA_MAX_AUDIO || (len & 7u) != 0) {
        h->poisoned = true;
        return false;
    }
    uint8_t pts_bytes[8];
    if (!io_all(h, false, pts_bytes, 8, deadline)) return false;
    uint64_t ns = get_u64_le(pts_bytes);
    size_t payload = (size_t)len - 8u;
    size_t frames = payload / 8u; // interleaved stereo f32 frames
    uint8_t *raw = malloc(payload);
    if (!raw) return false;
    if (!io_all(h, false, raw, payload, deadline)) {
        free(raw);
        return false;
    }
    if (frames > *anext_cap) {
        float *nb = realloc(*anext_buf, frames * 2u * sizeof(float));
        if (!nb) { free(raw); return false; }
        *anext_buf = nb;
        *anext_cap = frames;
    }
    for (size_t i = 0; i < frames; ++i) {
        float l, r;
        memcpy(&l, raw + i * 8u, 4);
        memcpy(&r, raw + i * 8u + 4u, 4);
        (*anext_buf)[i * 2u] = isfinite(l) ? l : 0.0f;
        (*anext_buf)[i * 2u + 1u] = isfinite(r) ? r : 0.0f;
    }
    free(raw);
    *anext_from = (int64_t)(((__uint128_t)ns * 48000u + 500000000u) / 1000000000u);
    *anext_len = frames;
    *has_anext = true;
    if (bytes_out) *bytes_out = payload;
    return true;
}

static void audio_rx_reset(Clip *c) {
    c->aread_stage = 0;
    c->aread_inflight = 0;
    c->aread_tx_pos = 0;
    c->aread_tx_len = 0;
    c->aread_pos = 0;
    c->aread_need = 0;
    c->aread_wait_since_ms = 0;
    c->aread_tx_closed = false;
    c->a_epoch_done = false;
}

static unsigned audio_inflight_target(const Clip *c) {
    if (c->a_throttled || c->a_pending_slow) return 1u;
    if (c->loop_pcm && !c->loop_ready) return 4u;
    double pkts = (1600.0 * c->speed) / 960.0 + 2.0;
    unsigned t = (unsigned)ceil(pkts);
    if (t < 4u) t = 4u;
    if (t > 16u) t = 16u;
    return t;
}

static bool audio_flush_tx(Clip *c) {
    if (c->aread_tx_closed) {
        c->aread_tx_pos = 0;
        c->aread_tx_len = 0;
        return true;
    }
    while (c->aread_tx_pos < c->aread_tx_len) {
        ssize_t n = send(c->audio.fd, c->aread_tx_buf + c->aread_tx_pos,
                         c->aread_tx_len - c->aread_tx_pos, MSG_NOSIGNAL | MSG_DONTWAIT);
        if (n > 0) {
            c->aread_tx_pos += (size_t)n;
            continue;
        }
        if (n < 0 && errno == EINTR) continue;
        if (n < 0 && (errno == EAGAIN || errno == EWOULDBLOCK)) return true;
        if (n < 0 && (errno == EPIPE || errno == ECONNRESET)) {
            // Peer closed after writing buffered packets or END!; let recv drain them.
            c->aread_tx_closed = true;
            c->aread_tx_pos = 0;
            c->aread_tx_len = 0;
            return true;
        }
        audio_rx_reset(c);
        c->audio.poisoned = true;
        helper_stop(&c->audio);
        return false;
    }
    c->aread_tx_pos = 0;
    c->aread_tx_len = 0;
    return true;
}

// Keep a bounded pipeline of non-blocking NEXT requests in the socket so the
// helper decodes ahead between video ticks without touching the PCM history ring.
static bool audio_pipeline_fill(Clip *c) {
    if (c->audio.ended || c->a_epoch_done || c->loop_ready || c->audio_failed || c->aread_tx_closed) return true;
    if (c->audio.poisoned || c->audio.fd < 0) return false;
    if (!audio_flush_tx(c)) return false;
    if (c->aread_tx_closed) return true;
    unsigned target = audio_inflight_target(c);
    static const uint8_t next_hdr[8] = { 'N', 'E', 'X', 'T', 0, 0, 0, 0 };
    while (c->aread_inflight < target && c->aread_tx_len + 8u <= sizeof c->aread_tx_buf) {
        memcpy(c->aread_tx_buf + c->aread_tx_len, next_hdr, 8);
        c->aread_tx_len += 8u;
        c->aread_inflight++;
    }
    return audio_flush_tx(c);
}

// Non-blocking (bounded by wait_us) incremental AF32/END! reader.
// Returns 1 when a packet or EOF landed, 0 while still in flight, -1 on error/stall.
static int audio_poll(Clip *c, uint64_t wait_us, size_t *bytes_out) {
    if (bytes_out) *bytes_out = 0;
    if (c->audio.poisoned || c->audio.fd < 0) {
        audio_rx_reset(c);
        return -1;
    }
    if (c->aread_tx_pos < c->aread_tx_len && !audio_flush_tx(c)) return -1;
    if (c->aread_inflight == 0) return c->aread_tx_closed ? -1 : 1;
    if (c->aread_stage == 0) {
        c->aread_stage = 2;
        c->aread_pos = 0;
        c->aread_need = 8;
    }
    uint64_t poll_deadline = (wait_us > 0) ? (now_us() + wait_us) : 0u;
    while (c->aread_stage != 0) {
        if (c->aread_tx_pos < c->aread_tx_len && !audio_flush_tx(c)) return -1;
        uint8_t *dst = NULL;
        if (c->aread_stage == 2) dst = c->aread_hdr + c->aread_pos;
        else if (c->aread_stage == 3) dst = c->aread_pts + c->aread_pos;
        else dst = c->aread_raw + c->aread_pos;
        size_t rem = c->aread_need - c->aread_pos;
        ssize_t n = recv(c->audio.fd, dst, rem, MSG_DONTWAIT);
        if (n > 0) {
            c->aread_pos += (size_t)n;
            c->aread_wait_since_ms = 0;
            if (c->aread_pos < c->aread_need) continue;
            if (c->aread_stage == 2) {
                uint32_t len = get_u32_le(c->aread_hdr + 4);
                if (memcmp(c->aread_hdr, "END!", 4) == 0 && len == 0) {
                    c->audio.ended = true;
                    c->has_anext = false;
                    audio_rx_reset(c);
                    return 1;
                }
                if (memcmp(c->aread_hdr, "AF32", 4) != 0 || len < 16 ||
                    len - 8u > MEDIA_MAX_AUDIO || (len & 7u) != 0) {
                    c->audio.poisoned = true;
                    audio_rx_reset(c);
                    helper_stop(&c->audio);
                    return -1;
                }
                c->aread_pkt_len = len;
                c->aread_stage = 3;
                c->aread_pos = 0;
                c->aread_need = 8;
            } else if (c->aread_stage == 3) {
                c->aread_ns = get_u64_le(c->aread_pts);
                size_t payload = (size_t)c->aread_pkt_len - 8u;
                if (payload > c->aread_raw_cap) {
                    uint8_t *nb = realloc(c->aread_raw, payload);
                    if (!nb) {
                        c->audio.poisoned = true;
                        audio_rx_reset(c);
                        helper_stop(&c->audio);
                        return -1;
                    }
                    c->aread_raw = nb;
                    c->aread_raw_cap = payload;
                }
                c->aread_stage = 4;
                c->aread_pos = 0;
                c->aread_need = payload;
            } else {
                size_t frames = c->aread_need / 8u;
                if (frames > c->anext_cap) {
                    float *nb = realloc(c->anext_buf, frames * 2u * sizeof(float));
                    if (!nb) {
                        c->audio.poisoned = true;
                        audio_rx_reset(c);
                        helper_stop(&c->audio);
                        return -1;
                    }
                    c->anext_buf = nb;
                    c->anext_cap = frames;
                }
                for (size_t k = 0; k < frames; ++k) {
                    float l, r;
                    memcpy(&l, c->aread_raw + k * 8u, 4);
                    memcpy(&r, c->aread_raw + k * 8u + 4u, 4);
                    c->anext_buf[k * 2u] = isfinite(l) ? l : 0.0f;
                    c->anext_buf[k * 2u + 1u] = isfinite(r) ? r : 0.0f;
                }
                c->anext_from = (int64_t)(((__uint128_t)c->aread_ns * 48000u + 500000000u) / 1000000000u);
                c->anext_len = frames;
                c->has_anext = true;
                if (bytes_out) *bytes_out = c->aread_need;
                c->aread_stage = 0;
                if (c->aread_inflight > 0) c->aread_inflight--;
                return 1;
            }
            continue;
        }
        if (n < 0 && errno == EINTR) continue;
        if (n < 0 && (errno == EAGAIN || errno == EWOULDBLOCK)) {
            if (poll_deadline > 0) {
                uint64_t now = now_us();
                if (now < poll_deadline) {
                    uint64_t rem_us = poll_deadline - now;
                    struct timespec ts;
                    ts.tv_sec = (time_t)(rem_us / 1000000u);
                    ts.tv_nsec = (long)((rem_us % 1000000u) * 1000u);
                    short ev = POLLIN;
                    if (c->aread_tx_pos < c->aread_tx_len) ev |= POLLOUT;
                    struct pollfd p = { .fd = c->audio.fd, .events = ev, .revents = 0 };
                    int pr = ppoll(&p, 1, &ts, NULL);
                    if (pr > 0) continue;
                }
            }
            uint64_t ms = now_ms();
            if (c->aread_wait_since_ms == 0) {
                c->aread_wait_since_ms = ms ? ms : 1u;
            } else if (ms >= c->aread_wait_since_ms &&
                       ms - c->aread_wait_since_ms >= MEDIA_AUDIO_STALL_MS) {
                audio_rx_reset(c);
                helper_stop(&c->audio);
                c->audio.timed_out = true;
                c->audio.poisoned = true;
                return -1;
            }
            return 0;
        }
        audio_rx_reset(c);
        helper_stop(&c->audio);
        c->audio.poisoned = true;
        return -1;
    }
    return 1;
}

static void audio_obs_clear(Clip *c) {
    c->a_obs_steps = 0;
    c->a_obs_frames = 0;
    c->a_obs_us = 0;
    c->a_obs_out_us = 0;
    c->a_obs_bad_bytes = 0;
}

static void audio_mark_throttled(Clip *c) {
    c->a_throttled = true;
    c->a_slow_us = 0;
    c->a_slow_out_us = 0;
    c->a_load_at_us = 0;
    c->a_load_pct = 0;
    c->a_heavy_streak = 0;
    audio_obs_clear(c);
}

static unsigned audio_ratio_pct(uint64_t us, uint64_t out_us) {
    if (out_us == 0) return 1000u;
    if (us / 10u >= out_us) return 1000u;
    return (unsigned)((us * 100u) / out_us);
}

static unsigned audio_other_load_pct(const Clip *c, uint64_t now) {
    unsigned sum = 0;
    for (unsigned k = 0; k < MEDIA_MAX_CLIPS; ++k) {
        const Clip *x = &clips[k];
        if (x == c || x->a_throttled || x->audio_failed || x->loop_ready ||
            x->a_load_at_us == 0 || now < x->a_load_at_us ||
            now - x->a_load_at_us > MEDIA_AUDIO_LOAD_TTL_US) {
            continue;
        }
        sum += x->a_load_pct;
    }
    return sum;
}

static void audio_pass_reset(Clip *c) {
    c->a_pending_slow = false;
    c->a_discarding = false;
    c->has_a_max_end = false;
    c->a_max_end = 0;
    c->a_slow_us = 0;
    c->a_slow_out_us = 0;
    c->a_load_at_us = 0;
    c->a_load_pct = 0;
    c->a_heavy_streak = 0;
    audio_obs_clear(c);
}

static uint64_t audio_adv_out_us(uint64_t adv_frames, double speed) {
    if (adv_frames == 0 || !(speed > 0.0)) return 0;
    double us = ((double)adv_frames / speed) * (1000000.0 / 48000.0);
    if (!(us > 0.0)) return 0;
    if (us >= 10000000.0) return 10000000u;
    return (uint64_t)us;
}

static void audio_win_begin(Clip *c, uint64_t now) {
    if (g_audio_throttle.win_start_us == 0 || now < g_audio_throttle.win_start_us ||
        now - g_audio_throttle.win_start_us >= MEDIA_AUDIO_WIN_US) {
        g_audio_throttle.win_start_us = now ? now : 1u;
        g_audio_throttle.steps = 0;
        g_audio_throttle.us = 0;
        g_audio_throttle.bytes = 0;
    }
    if (c->audio_win_start != g_audio_throttle.win_start_us) {
        c->audio_win_start = g_audio_throttle.win_start_us;
        c->a_th_steps = 0;
        c->a_th_us = 0;
        c->a_th_bytes = 0;
        c->a_disc_steps = 0;
        c->a_disc_us = 0;
        c->a_disc_bytes = 0;
    }
}

static bool audio_throttle_exhausted(const Clip *c) {
    if (c->a_th_steps >= MEDIA_AUDIO_TH_CLIP_STEPS ||
        c->a_th_us >= MEDIA_AUDIO_TH_CLIP_US ||
        c->a_th_bytes >= MEDIA_AUDIO_TH_CLIP_BYTES) {
        return true;
    }
    return c->a_th_steps >= 1u &&
           (g_audio_throttle.steps >= MEDIA_AUDIO_TH_SHARED_STEPS ||
            g_audio_throttle.us >= MEDIA_AUDIO_TH_SHARED_US ||
            g_audio_throttle.bytes >= MEDIA_AUDIO_TH_SHARED_BYTES);
}

static bool audio_discard_exhausted(const Clip *c) {
    return c->a_disc_steps >= MEDIA_AUDIO_DISC_MAX_STEPS ||
           c->a_disc_us >= MEDIA_AUDIO_DISC_MAX_US ||
           c->a_disc_bytes >= MEDIA_AUDIO_DISC_MAX_BYTES;
}

// Leave ordinary clips unrestricted; throttle only clips whose sustained reads
// average fewer than 15 frames, exceed real-time mixer cost, or stay >= 15%
// of real time while active clips together exceed 70%.
static bool audio_step_allow(const Clip *c, bool check_discard, uint64_t *wait_out) {
    *wait_out = 0;
    if (!c->a_throttled) {
        if (c->a_pending_slow) return true;
        if (check_discard && audio_discard_exhausted(c)) return false;
        *wait_out = MEDIA_AUDIO_NORMAL_WAIT_US;
        return true;
    }
    if (audio_throttle_exhausted(c)) return false;
    if (c->a_pending_slow) return true;
    uint64_t rem_c = MEDIA_AUDIO_TH_CLIP_US > c->a_th_us
        ? (MEDIA_AUDIO_TH_CLIP_US - c->a_th_us) : 0u;
    uint64_t rem_g = MEDIA_AUDIO_TH_SHARED_US > g_audio_throttle.us
        ? (MEDIA_AUDIO_TH_SHARED_US - g_audio_throttle.us) : 0u;
    *wait_out = rem_c < rem_g ? rem_c : rem_g;
    return true;
}

static void audio_observe_read(Clip *c, bool was_th, bool was_ps,
                               uint64_t adv, uint64_t dt, size_t bytes,
                               bool caught_up, uint64_t now) {
    if (adv > 1000000u) adv = 1000000u;
    uint64_t out_us = audio_adv_out_us(adv, c->speed);
    if (was_th) {
        if (was_ps) return;
        if (c->a_th_steps < 2u && !caught_up) return;
        c->a_obs_steps++;
        c->a_obs_frames += adv;
        c->a_obs_us += dt;
        c->a_obs_out_us += out_us;
        unsigned obs_pct = audio_ratio_pct(c->a_obs_us, c->a_obs_out_us);
        unsigned other = (obs_pct < MEDIA_AUDIO_HEAVY_PCT) ? 0u : audio_other_load_pct(c, now);
        bool fits = obs_pct < MEDIA_AUDIO_HEAVY_PCT || other == 0u ||
                    other + obs_pct <= MEDIA_AUDIO_TOTAL_PCT;
        if (fits &&
            c->a_obs_frames >= (uint64_t)c->a_obs_steps * MEDIA_AUDIO_MIN_AVG_FRAMES &&
            c->a_obs_us <= c->a_obs_out_us / 2u &&
            (c->a_obs_steps >= MEDIA_AUDIO_OBS_STEPS ||
             (c->a_obs_steps >= MEDIA_AUDIO_UNMARK_STEPS &&
              c->a_obs_frames >= MEDIA_AUDIO_UNMARK_FRAMES))) {
            c->a_throttled = false;
            c->a_slow_us = 0;
            c->a_slow_out_us = 0;
            c->a_load_pct = obs_pct;
            c->a_load_at_us = now ? now : 1u;
            c->a_heavy_streak = 0;
            audio_obs_clear(c);
        } else if (c->a_obs_steps >= MEDIA_AUDIO_OBS_STEPS) {
            audio_obs_clear(c);
        }
        return;
    }
    c->a_obs_steps++;
    c->a_obs_frames += adv;
    if (adv < MEDIA_AUDIO_MIN_AVG_FRAMES) c->a_obs_bad_bytes += bytes;
    if (c->a_obs_bad_bytes >= MEDIA_AUDIO_OBS_BAD_BYTES) {
        audio_mark_throttled(c);
        return;
    }
    if (c->a_obs_steps >= MEDIA_AUDIO_OBS_STEPS) {
        bool low = c->a_obs_frames < (uint64_t)MEDIA_AUDIO_OBS_STEPS * MEDIA_AUDIO_MIN_AVG_FRAMES;
        audio_obs_clear(c);
        if (low) {
            audio_mark_throttled(c);
            return;
        }
    }
    c->a_slow_us += dt;
    c->a_slow_out_us += out_us;
    if (c->a_slow_us >= MEDIA_AUDIO_SLOW_WIN_US ||
        c->a_slow_out_us >= MEDIA_AUDIO_SLOW_WIN_US) {
        unsigned pct = audio_ratio_pct(c->a_slow_us, c->a_slow_out_us);
        unsigned other = (pct < MEDIA_AUDIO_HEAVY_PCT) ? 0u : audio_other_load_pct(c, now);
        if (c->a_slow_us >= MEDIA_AUDIO_SLOW_WIN_US && c->a_slow_us > c->a_slow_out_us) {
            audio_mark_throttled(c);
            return;
        }
        if (pct >= MEDIA_AUDIO_HEAVY_PCT && other > 0u &&
            other + pct > MEDIA_AUDIO_TOTAL_PCT) {
            if (++c->a_heavy_streak >= 2u) {
                audio_mark_throttled(c);
                return;
            }
        } else {
            c->a_heavy_streak = 0;
        }
        c->a_load_pct = pct;
        c->a_load_at_us = now ? now : 1u;
        c->a_slow_us = 0;
        c->a_slow_out_us = 0;
    }
}

static int audio_step_nonblock(Clip *c, int64_t raw_pos, bool check_discard) {
    if (c->audio.ended || c->a_epoch_done) return 1;
    uint64_t wait_us = 0;
    if (!audio_step_allow(c, check_discard, &wait_us)) return 0;
    bool was_th = c->a_throttled;
    bool was_ps = c->a_pending_slow;
    uint64_t t0 = now_us();
    if (c->aread_inflight == 0 && !audio_pipeline_fill(c)) return -1;
    size_t step_bytes = 0;
    int pr = audio_poll(c, wait_us, &step_bytes);
    uint64_t t1 = now_us();
    uint64_t dt = (t1 > t0) ? (t1 - t0) : 0u;
    if (pr < 0) return -1;
    if (was_th) {
        c->a_th_steps++;
        g_audio_throttle.steps++;
        c->a_th_us += dt;
        g_audio_throttle.us += dt;
        c->a_th_bytes += step_bytes;
        g_audio_throttle.bytes += step_bytes;
    }
    if (pr == 0) {
        c->a_pending_slow = true;
        if (was_th) {
            if (wait_us >= MEDIA_AUDIO_TH_CLIP_US) {
                audio_obs_clear(c);
            } else if (!was_ps) {
                c->a_obs_us += dt;
            }
        } else if (!was_ps) {
            c->a_slow_us += dt;
            if (c->a_slow_us >= MEDIA_AUDIO_SLOW_WIN_US) {
                if (c->a_slow_us > c->a_slow_out_us) {
                    audio_mark_throttled(c);
                } else {
                    c->a_slow_us = 0;
                    c->a_slow_out_us = 0;
                }
            }
        }
        return 0;
    }
    c->a_pending_slow = false;
    if (c->has_anext) {
        int64_t pkt_frames = (int64_t)c->anext_len;
        int64_t new_end = c->audio_epoch * c->length_samples + c->anext_from + pkt_frames;
        if (c->loop) {
            int64_t epoch_end = (c->audio_epoch + 1) * c->length_samples;
            if (new_end > epoch_end) new_end = epoch_end;
        }
        uint64_t adv = 0;
        if (c->has_a_max_end) {
            if (new_end > c->a_max_end) adv = (uint64_t)(new_end - c->a_max_end);
        } else if (pkt_frames > 0) {
            adv = (uint64_t)pkt_frames;
        }
        if (!c->has_a_max_end || new_end > c->a_max_end) {
            c->a_max_end = new_end;
            c->has_a_max_end = true;
        }
        if (check_discard && !was_th && new_end <= raw_pos) {
            c->a_disc_steps++;
            c->a_disc_us += dt;
            c->a_disc_bytes += step_bytes;
        }
        audio_observe_read(c, was_th, was_ps, adv, dt, step_bytes, new_end > raw_pos, t1);
    } else if (!c->audio.ended) {
        audio_observe_read(c, was_th, was_ps, 0, dt, 0, false, t1);
    }
    return 1;
}


// --- Persistent background worker pool for async clip opens and restarts ---
// Keeping worker threads alive preserves thread-scoped parent-death signals on
// spawned isocast-media helpers handed back to the media thread.
static pthread_mutex_t bg_lock = PTHREAD_MUTEX_INITIALIZER;
static pthread_cond_t bg_cond = PTHREAD_COND_INITIALIZER;
static pthread_once_t bg_once = PTHREAD_ONCE_INIT;
static ClipJob *bg_queue[MEDIA_BG_QUEUE_CAP];
static size_t bg_q_head = 0;
static size_t bg_q_len = 0;
static int bg_restarts_inflight = 0;
static bool bg_pool_ok = false;

static void job_destroy(ClipJob *j) {
    helper_stop(&j->video);
    helper_stop(&j->audio);
    if (j->vnext_cap) video_bytes_release(j->vnext_cap);
    free(j->vnext_buf);
    free(j->anext_buf);
    if (j->clip_fd >= 0) close(j->clip_fd);
    if (j->cancel_pipe[0] >= 0) close(j->cancel_pipe[0]);
    if (j->cancel_pipe[1] >= 0) close(j->cancel_pipe[1]);
    pthread_mutex_destroy(&j->mu);
    free(j);
}

static void job_release(ClipJob *j) {
    if (!j) return;
    pthread_mutex_lock(&j->mu);
    int left = --j->refs;
    pthread_mutex_unlock(&j->mu);
    if (left == 0) job_destroy(j);
}

static void job_cancel_and_release(ClipJob **slot) {
    ClipJob *j = *slot;
    if (!j) return;
    *slot = NULL;
    pthread_mutex_lock(&j->mu);
    j->cancelled = true;
    pid_t pid = j->active_pid;
    if (pid > 0) kill(pid, SIGKILL);
    if (j->cancel_pipe[1] >= 0) {
        uint8_t b = 1;
        ssize_t wr = write(j->cancel_pipe[1], &b, 1);
        (void)wr;
    }
    int left = --j->refs;
    pthread_mutex_unlock(&j->mu);
    if (left == 0) job_destroy(j);
}

static bool bg_start_video_track(ClipJob *j, uint64_t init_deadline, uint64_t deadline) {
    if (!helper_start_job(&j->video, j, "video", j->path, j->path_len,
                          j->clip_fd, init_deadline, deadline)) return false;
    char tag[4];
    uint32_t len = 0;
    if (!read_tag_len(&j->video, tag, &len, deadline) ||
        memcmp(tag, "REDY", 4) != 0 || len != 0) {
        job_note_helper_err(j, &j->video, "video");
        helper_stop_job(&j->video, j);
        return false;
    }
    j->has_vnext = false;
    j->video.last = -1;
    bool ok = video_step_into(&j->video, &j->has_vnext, &j->vnext_pos,
                              &j->vnext_w, &j->vnext_h, &j->vnext_buf, &j->vnext_cap,
                              deadline, NULL, &j->oom);
    if (!ok) {
        j->timed_out = j->video.timed_out;
        if (!j->oom) job_note_helper_err(j, &j->video, "video");
        helper_stop_job(&j->video, j);
        return false;
    }
    pthread_mutex_lock(&j->mu);
    if (j->active_pid == j->video.pid) j->active_pid = 0;
    bool dead = j->cancelled;
    pthread_mutex_unlock(&j->mu);
    if (dead) {
        helper_stop(&j->video);
        return false;
    }
    j->video.cancel_fd = -1;
    return true;
}

static bool bg_start_audio_track(ClipJob *j, uint64_t init_deadline, uint64_t deadline) {
    if (!helper_start_job(&j->audio, j, "audio", j->path, j->path_len,
                          j->clip_fd, init_deadline, deadline)) return false;
    char tag[4];
    uint32_t len = 0;
    if (!read_tag_len(&j->audio, tag, &len, deadline) ||
        memcmp(tag, "REDY", 4) != 0 || len != 0) {
        job_note_helper_err(j, &j->audio, "audio");
        helper_stop_job(&j->audio, j);
        return false;
    }
    j->has_anext = false;
    j->audio.last = -1;
    bool ok = audio_step_into(&j->audio, &j->has_anext, &j->anext_from,
                              &j->anext_buf, &j->anext_len, &j->anext_cap,
                              deadline, NULL);
    if (!ok) {
        j->timed_out = j->audio.timed_out;
        job_note_helper_err(j, &j->audio, "audio");
        helper_stop_job(&j->audio, j);
        return false;
    }
    pthread_mutex_lock(&j->mu);
    if (j->active_pid == j->audio.pid) j->active_pid = 0;
    bool dead = j->cancelled;
    pthread_mutex_unlock(&j->mu);
    if (dead) {
        helper_stop(&j->audio);
        return false;
    }
    j->audio.cancel_fd = -1;
    return true;
}

static void bg_run_job(ClipJob *j) {
    uint64_t t0 = now_us();
    bool ok = false;
    pthread_mutex_lock(&j->mu);
    bool cancelled = j->cancelled;
    pthread_mutex_unlock(&j->mu);

    if (!cancelled) {
        if (j->is_open) {
            Helper info;
            helper_init(&info);
            uint64_t now = now_ms();
            if (helper_start_job(&info, j, "info", j->path, j->path_len, j->clip_fd,
                                 now + MEDIA_INIT_MS, now + MEDIA_OPEN_MS)) {
                char tag[4];
                uint32_t len = 0;
                uint64_t deadline = now_ms() + MEDIA_OPEN_MS;
                if (read_tag_len(&info, tag, &len, deadline) &&
                    memcmp(tag, "INFO", 4) == 0 && len > 0 && len <= MEDIA_MAX_TEXT) {
                    char *json = malloc((size_t)len + 1u);
                    if (json) {
                        bool got = io_all(&info, false, (uint8_t *)json, len, deadline);
                        helper_stop_job(&info, j);
                        if (got) {
                            json[len] = '\0';
                            bool has_v = false, has_a = false;
                            uint64_t dur_ns = 0;
                            if (parse_info_json(json, &has_v, &has_a, &dur_ns)) {
                                __uint128_t s128 = ((__uint128_t)dur_ns * 48000u + 500000000u) / 1000000000u;
                                if ((has_v || has_a) && s128 > 0 && s128 <= (__uint128_t)(INT64_MAX / 2)) {
                                    j->length_samples = (int64_t)s128;
                                    j->has_video = has_v;
                                    j->has_audio = j->want_audio && has_a;
                                    j->file_has_audio = has_a;
                                    bool vok = true;
                                    bool aok = true;
                                    if (has_v) {
                                        uint64_t vt = now_ms();
                                        vok = bg_start_video_track(j, vt + MEDIA_INIT_MS, vt + MEDIA_SAMPLE_MS);
                                    }
                                    if (vok && j->want_audio && has_a) {
                                        uint64_t at = now_ms();
                                        aok = bg_start_audio_track(j, at + MEDIA_INIT_MS, at + MEDIA_SAMPLE_MS);
                                    }
                                    ok = vok && aok;
                                }
                            }
                        }
                        free(json);
                    } else {
                        helper_stop_job(&info, j);
                    }
                } else {
                    job_note_helper_err(j, &info, "info");
                    helper_stop_job(&info, j);
                }
            }
        } else if (!j->restart_audio) {
            uint64_t d = now_ms() + MEDIA_SAMPLE_MS;
            ok = bg_start_video_track(j, d, d);
        } else {
            uint64_t d = now_ms() + MEDIA_RESTART_MS;
            ok = bg_start_audio_track(j, d, d);
        }
    }

    uint64_t t1 = now_us();
    pthread_mutex_lock(&j->mu);
    if (j->cancelled || !ok) {
        ok = false;
        pthread_mutex_unlock(&j->mu);
        helper_stop(&j->video);
        helper_stop(&j->audio);
        pthread_mutex_lock(&j->mu);
    }
    j->ok = ok;
    j->elapsed_us = (t1 > t0) ? (t1 - t0) : 0u;
    j->done = true;
    pthread_mutex_unlock(&j->mu);

    if (j->counted_restart) {
        pthread_mutex_lock(&bg_lock);
        if (bg_restarts_inflight > 0) bg_restarts_inflight--;
        pthread_mutex_unlock(&bg_lock);
    }
}

static void *bg_worker_main(void *arg) {
    (void)arg;
    for (;;) {
        pthread_mutex_lock(&bg_lock);
        while (bg_q_len == 0) pthread_cond_wait(&bg_cond, &bg_lock);
        ClipJob *j = bg_queue[bg_q_head];
        bg_q_head = (bg_q_head + 1u) % MEDIA_BG_QUEUE_CAP;
        bg_q_len--;
        pthread_mutex_unlock(&bg_lock);
        bg_run_job(j);
        job_release(j);
    }
    return NULL;
}

static void bg_init(void) {
    pthread_attr_t attr;
    if (pthread_attr_init(&attr) != 0) return;
    pthread_attr_setdetachstate(&attr, PTHREAD_CREATE_DETACHED);
    int started = 0;
    for (int i = 0; i < MEDIA_BG_WORKERS; ++i) {
        pthread_t tid;
        if (pthread_create(&tid, &attr, bg_worker_main, NULL) == 0) started++;
    }
    pthread_attr_destroy(&attr);
    bg_pool_ok = (started > 0);
}

static ClipJob *bg_submit_ex(const Clip *c, bool is_open, bool restart_audio, bool *busy_out) {
    if (busy_out) *busy_out = false;
    pthread_once(&bg_once, bg_init);
    if (!bg_pool_ok || c->clip_fd < 0 || !c->path) {
        if (!bg_pool_ok && busy_out) *busy_out = true;
        return NULL;
    }
    pthread_mutex_lock(&bg_lock);
    if (bg_q_len >= MEDIA_BG_QUEUE_CAP ||
        (!is_open && bg_restarts_inflight >= MEDIA_BG_MAX_RESTARTS)) {
        pthread_mutex_unlock(&bg_lock);
        if (busy_out) *busy_out = true;
        return NULL;
    }
    if (!is_open) bg_restarts_inflight++;
    pthread_mutex_unlock(&bg_lock);

    int dup_fd = fcntl(c->clip_fd, F_DUPFD_CLOEXEC, 0);
    if (dup_fd < 0) { if (busy_out) *busy_out = true; goto fail_slot; }
    int cpipe[2] = { -1, -1 };
    if (pipe2(cpipe, O_CLOEXEC | O_NONBLOCK) != 0) {
        close(dup_fd);
        if (busy_out) *busy_out = true;
        goto fail_slot;
    }
    ClipJob *j = calloc(1, sizeof *j);
    if (!j) {
        close(dup_fd);
        close(cpipe[0]);
        close(cpipe[1]);
        if (busy_out) *busy_out = true;
        goto fail_slot;
    }
    pthread_mutex_init(&j->mu, NULL);
    j->refs = 2; // 1 for media thread, 1 for worker
    j->is_open = is_open;
    j->restart_audio = restart_audio;
    j->want_audio = c->want_audio;
    j->counted_restart = !is_open;
    j->cancel_pipe[0] = cpipe[0];
    j->cancel_pipe[1] = cpipe[1];
    j->clip_fd = dup_fd;
    memcpy(j->path, c->path, c->path_len + 1u);
    j->path_len = c->path_len;
    helper_init(&j->video);
    helper_init(&j->audio);

    pthread_mutex_lock(&bg_lock);
    if (bg_q_len >= MEDIA_BG_QUEUE_CAP) {
        if (!is_open && bg_restarts_inflight > 0) bg_restarts_inflight--;
        pthread_mutex_unlock(&bg_lock);
        j->refs = 0;
        job_destroy(j);
        if (busy_out) *busy_out = true;
        return NULL;
    }
    bg_queue[(bg_q_head + bg_q_len) % MEDIA_BG_QUEUE_CAP] = j;
    bg_q_len++;
    pthread_cond_signal(&bg_cond);
    pthread_mutex_unlock(&bg_lock);
    return j;
fail_slot:
    if (!is_open) {
        pthread_mutex_lock(&bg_lock);
        if (bg_restarts_inflight > 0) bg_restarts_inflight--;
        pthread_mutex_unlock(&bg_lock);
    }
    return NULL;
}

static ClipJob *bg_submit(const Clip *c, bool is_open, bool restart_audio) {
    return bg_submit_ex(c, is_open, restart_audio, NULL);
}

static void vbuf_drop(VBuf *b) {
    if (b->map) {
        munmap(b->map, b->size);
        video_bytes_release(b->size);
        b->map = NULL;
        b->size = 0;
    }
    if (b->fd >= 0) {
        close(b->fd);
        b->fd = -1;
    }
}

static bool vbuf_ensure(VBuf *b, size_t bytes, bool *oom_out) {
    if (b->fd >= 0 && b->map && b->size == bytes) return true;
    vbuf_drop(b);
    if (!video_bytes_reserve(bytes)) {
        if (oom_out) *oom_out = true;
        return false;
    }
    int fd = memfd_create("isocast-clip", MFD_CLOEXEC | MFD_ALLOW_SEALING);
    if (fd < 0) { video_bytes_release(bytes); return false; }
    int rc;
    do { rc = ftruncate(fd, (off_t)bytes); } while (rc < 0 && errno == EINTR);
    int seals = F_SEAL_SHRINK | F_SEAL_GROW | F_SEAL_SEAL;
    if (rc < 0 || fcntl(fd, F_ADD_SEALS, seals) < 0) {
        close(fd);
        video_bytes_release(bytes);
        return false;
    }
    void *m = mmap(NULL, bytes, PROT_READ | PROT_WRITE, MAP_SHARED, fd, 0);
    if (m == MAP_FAILED) {
        close(fd);
        video_bytes_release(bytes);
        return false;
    }
    b->fd = fd;
    b->map = m;
    b->size = bytes;
    return true;
}

static bool video_bytes_can_fit(size_t bytes) {
    if (bytes == 0) return true;
    pthread_mutex_lock(&g_mem_lock);
    bool ok = bytes <= MEDIA_GLOBAL_VIDEO_MAX_BYTES &&
              g_video_bytes <= MEDIA_GLOBAL_VIDEO_MAX_BYTES - bytes;
    pthread_mutex_unlock(&g_mem_lock);
    return ok;
}

// Progress-resetting, cancel-aware socket I/O for VReader. Attempts a
// non-blocking transfer first so already-buffered chunks skip poll().
static bool vreader_io(Helper *h, bool writing, uint8_t *buf, size_t len, uint64_t stall_ms) {
    if (h->poisoned || h->fd < 0) return false;
    size_t pos = 0;
    uint64_t last = now_ms();
    while (pos < len) {
        ssize_t n = writing
            ? send(h->fd, buf + pos, len - pos, MSG_NOSIGNAL | MSG_DONTWAIT)
            : recv(h->fd, buf + pos, len - pos, MSG_DONTWAIT);
        if (n > 0) {
            pos += (size_t)n;
            last = now_ms();
            continue;
        }
        if (n < 0 && errno == EINTR) continue;
        if (n < 0 && (errno == EAGAIN || errno == EWOULDBLOCK)) {
            uint64_t now = now_ms();
            if (now - last >= stall_ms) {
                h->timed_out = true;
                h->poisoned = true;
                return false;
            }
            uint64_t rem = stall_ms - (now - last);
            int wait_ms = (int)(rem > 500u ? 500u : rem);
            struct pollfd pfds[2];
            pfds[0] = (struct pollfd){ .fd = h->fd, .events = writing ? POLLOUT : POLLIN };
            pfds[1] = (struct pollfd){ .fd = h->cancel_fd, .events = POLLIN };
            int pr = poll(pfds, 2, wait_ms);
            if (pr < 0) {
                if (errno == EINTR) continue;
                h->poisoned = true;
                return false;
            }
            if (pr > 0 && (pfds[1].revents & (POLLIN | POLLHUP | POLLERR))) {
                return false;
            }
            continue;
        }
        h->poisoned = true;
        return false;
    }
    return true;
}

static void vreader_fail(VReader *r, uint8_t kind, const char *msg, size_t len, bool timed_out, bool oom) {
    helper_stop(&r->video);
    // Keep the full FAIL payload (bounded by MEDIA_MAX_TEXT) so clip_set_err
    // can strip c->path before truncating to MEDIA_ERR_CAP.
    char *copy = NULL;
    size_t copy_len = 0;
    if (msg && len > 0) {
        copy = malloc(len + 1u);
        if (copy) {
            memcpy(copy, msg, len);
            copy[len] = '\0';
            copy_len = len;
        }
    }
    pthread_mutex_lock(&r->mu);
    if (!r->stop && !r->failed) {
        r->failed = true;
        r->timed_out = timed_out;
        r->oom = oom;
        r->err_kind = kind;
        free(r->err_msg);
        r->err_msg = copy;
        r->err_len = copy_len;
        copy = NULL;
    }
    pthread_cond_broadcast(&r->cond);
    pthread_mutex_unlock(&r->mu);
    free(copy);
}

static bool vreader_can_skip(const VReader *r) {
    return r->count == MEDIA_VR_SLOTS && r->has_due &&
           r->q[(r->head + 1u) % MEDIA_VR_SLOTS].pos <= r->target_due;
}

static void *vreader_main(void *arg) {
    VReader *r = (VReader *)arg;
    for (;;) {
        pthread_mutex_lock(&r->mu);
        while (!r->stop && (r->ended || r->failed ||
               (r->count >= MEDIA_VR_SLOTS && !vreader_can_skip(r)) ||
               (r->count > 0 && !vreader_can_skip(r) && r->spare_count == 0 &&
                r->last_payload > 0 && !video_bytes_can_fit(r->last_payload)))) {
            pthread_cond_wait(&r->cond, &r->mu);
        }
        if (r->stop) { pthread_mutex_unlock(&r->mu); break; }
        VBuf dst = { -1, NULL, 0 };
        if (r->count >= MEDIA_VR_SLOTS) {
            // q[head] is superseded by q[head + 1] <= target_due; recycle its
            // memfd in place so sped-up and high-fps clips keep up without
            // growing the lookahead ring.
            dst = r->q[r->head].buf;
            r->q[r->head] = (VSlot){ .buf = { -1, NULL, 0 } };
            r->head = (r->head + 1u) % MEDIA_VR_SLOTS;
            r->count--;
            r->skipped = true;
        } else if (r->spare_count > 0) {
            dst = r->spare[--r->spare_count];
        }
        pthread_mutex_unlock(&r->mu);

        uint8_t next_hdr[8] = { 'N', 'E', 'X', 'T', 0, 0, 0, 0 };
        uint8_t hdr[8];
        if (!vreader_io(&r->video, true, next_hdr, 8, 3000u) ||
            !vreader_io(&r->video, false, hdr, 8, 3000u)) {
            bool to = r->video.timed_out;
            vbuf_drop(&dst);
            vreader_fail(r, to ? 3u : 2u, NULL, 0, to, false);
            break;
        }
        uint32_t len = get_u32_le(hdr + 4);
        if (memcmp(hdr, "END!", 4) == 0 && len == 0) {
            vbuf_drop(&dst);
            pthread_mutex_lock(&r->mu);
            r->ended = true;
            pthread_cond_broadcast(&r->cond);
            pthread_mutex_unlock(&r->mu);
            break;
        }
        if (memcmp(hdr, "VBGR", 4) != 0 || len < 20) {
            vbuf_drop(&dst);
            if (memcmp(hdr, "FAIL", 4) == 0 && len <= MEDIA_MAX_TEXT) {
                char *tmp = len > 0 ? malloc((size_t)len) : NULL;
                size_t got = 0;
                if (tmp && vreader_io(&r->video, false, (uint8_t *)tmp, (size_t)len, 1000u)) got = (size_t)len;
                vreader_fail(r, 1u, tmp, got, false, false);
                free(tmp);
            } else {
                vreader_fail(r, 2u, NULL, 0, false, false);
            }
            break;
        }
        uint8_t meta[16];
        if (!vreader_io(&r->video, false, meta, 16, 3000u)) {
            bool to = r->video.timed_out;
            vbuf_drop(&dst);
            vreader_fail(r, to ? 3u : 2u, NULL, 0, to, false);
            break;
        }
        uint64_t ns = get_u64_le(meta);
        uint32_t w = get_u32_le(meta + 8);
        uint32_t hgt = get_u32_le(meta + 12);
        size_t payload = (size_t)len - 16u;
        if (w == 0 || w > MEDIA_MAX_SIDE || hgt == 0 || hgt > MEDIA_MAX_SIDE ||
            payload != (size_t)w * (size_t)hgt * 4u) {
            vbuf_drop(&dst);
            vreader_fail(r, 2u, NULL, 0, false, false);
            break;
        }
        bool oom = false;
        while (!vbuf_ensure(&dst, payload, &oom)) {
            if (!oom) {
                vreader_fail(r, 2u, NULL, 0, false, false);
                return NULL;
            }
            // If a frame is already queued, wait for the media thread to
            // consume it and return a spare memfd instead of failing OOM.
            pthread_mutex_lock(&r->mu);
            if (r->stop) { pthread_mutex_unlock(&r->mu); vbuf_drop(&dst); return NULL; }
            if (r->count == 0 && r->spare_count == 0) {
                pthread_mutex_unlock(&r->mu);
                vreader_fail(r, 2u, NULL, 0, false, true);
                return NULL;
            }
            while (!r->stop && r->count > 0 && r->spare_count == 0) {
                pthread_cond_wait(&r->cond, &r->mu);
            }
            if (r->stop) { pthread_mutex_unlock(&r->mu); vbuf_drop(&dst); return NULL; }
            if (r->spare_count > 0 && dst.fd < 0) dst = r->spare[--r->spare_count];
            pthread_mutex_unlock(&r->mu);
            oom = false;
        }
        if (!vreader_io(&r->video, false, dst.map, payload, 3000u)) {
            bool to = r->video.timed_out;
            vbuf_drop(&dst);
            vreader_fail(r, to ? 3u : 2u, NULL, 0, to, false);
            break;
        }
        int64_t pos = (int64_t)(((__uint128_t)ns * 48000u + 500000000u) / 1000000000u);
        pthread_mutex_lock(&r->mu);
        if (r->stop) {
            pthread_mutex_unlock(&r->mu);
            vbuf_drop(&dst);
            break;
        }
        unsigned idx = (r->head + r->count) % MEDIA_VR_SLOTS;
        r->q[idx] = (VSlot){ .buf = dst, .pos = pos, .w = w, .h = hgt };
        r->count++;
        r->last_payload = payload;
        pthread_cond_broadcast(&r->cond);
        pthread_mutex_unlock(&r->mu);
    }
    return NULL;
}

static void vreader_stop(Clip *c) {
    VReader *r = c->vr;
    if (!r) return;
    c->vr = NULL;
    pthread_mutex_lock(&r->mu);
    r->stop = true;
    pthread_cond_broadcast(&r->cond);
    pthread_mutex_unlock(&r->mu);
    if (r->cancel_pipe[1] >= 0) {
        uint8_t b = 1;
        ssize_t ignored = write(r->cancel_pipe[1], &b, 1);
        (void)ignored;
    }
    if (r->started) pthread_join(r->thread, NULL);
    helper_stop(&r->video);
    if (r->cancel_pipe[0] >= 0) close(r->cancel_pipe[0]);
    if (r->cancel_pipe[1] >= 0) close(r->cancel_pipe[1]);
    for (unsigned k = 0; k < r->count; ++k) {
        vbuf_drop(&r->q[(r->head + k) % MEDIA_VR_SLOTS].buf);
    }
    for (unsigned k = 0; k < r->spare_count; ++k) {
        vbuf_drop(&r->spare[k]);
    }
    free(r->err_msg);
    r->err_msg = NULL;
    pthread_cond_destroy(&r->cond);
    pthread_mutex_destroy(&r->mu);
    free(r);
}

static bool vreader_start(Clip *c, size_t hint_payload) {
    if (c->vr || c->video.ended || c->video.poisoned || c->video.fd < 0) return true;
    int cpipe[2] = { -1, -1 };
    if (pipe2(cpipe, O_CLOEXEC | O_NONBLOCK) != 0) return false;
    VReader *r = calloc(1, sizeof *r);
    if (!r) { close(cpipe[0]); close(cpipe[1]); return false; }
    pthread_mutex_init(&r->mu, NULL);
    pthread_cond_init(&r->cond, NULL);
    r->cancel_pipe[0] = cpipe[0];
    r->cancel_pipe[1] = cpipe[1];
    for (unsigned k = 0; k < MEDIA_VR_SLOTS; ++k) {
        r->q[k].buf.fd = -1;
        r->spare[k].fd = -1;
    }
    int64_t saved_last = c->video.last;
    r->video = c->video;
    r->video.cancel_fd = cpipe[0];
    r->last_payload = hint_payload;
    helper_init(&c->video);
    c->video.last = saved_last;
    c->vr = r;
    if (pthread_create(&r->thread, NULL, vreader_main, r) != 0) {
        c->video = r->video;
        c->video.cancel_fd = -1;
        c->video.last = saved_last;
        helper_init(&r->video);
        vreader_stop(c);
        return false;
    }
    r->started = true;
    return true;
}

static void drop_memfd(Clip *c) {
    if (c->bound_token) {
        (void)blood_dmabuf_unbind(c->bound_token);
        c->bound_token = 0;
    }
    if (c->map) {
        munmap(c->map, c->map_size);
        video_bytes_release(c->map_size);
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
    if (!video_bytes_reserve(bytes)) { c->open_oom = true; return false; }
    int fd = memfd_create("isocast-clip", MFD_CLOEXEC | MFD_ALLOW_SEALING);
    if (fd < 0) { video_bytes_release(bytes); return false; }
    int rc;
    do { rc = ftruncate(fd, (off_t)bytes); } while (rc < 0 && errno == EINTR);
    int seals = F_SEAL_SHRINK | F_SEAL_GROW | F_SEAL_SEAL;
    if (rc < 0 || fcntl(fd, F_ADD_SEALS, seals) < 0) {
        close(fd);
        video_bytes_release(bytes);
        return false;
    }
    void *m = mmap(NULL, bytes, PROT_READ | PROT_WRITE, MAP_SHARED, fd, 0);
    if (m == MAP_FAILED) {
        close(fd);
        video_bytes_release(bytes);
        return false;
    }
    c->memfd = fd;
    c->map = m;
    c->map_size = bytes;
    return true;
}

static void vloop_free(Clip *c) {
    for (size_t k = 0; k < c->vloop_count; ++k) free(c->vloop_frames[k].pixels);
    free(c->vloop_frames);
    c->vloop_frames = NULL;
    if (c->vloop_bytes) vloop_bytes_release(c->vloop_bytes);
    c->vloop_count = 0;
    c->vloop_cap = 0;
    c->vloop_bytes = 0;
    c->vloop_cur_idx = -1;
    c->vloop_ready = false;
    c->vloop_ok = false;
}

static void clip_clear(Clip *c) {
    if (c->inited) {
        job_cancel_and_release(&c->open_job);
        job_cancel_and_release(&c->v_job);
        job_cancel_and_release(&c->a_job);
        vreader_stop(c);
        helper_stop(&c->video);
        helper_stop(&c->audio);
        drop_memfd(c);
        vloop_free(c);
        if (c->clip_fd >= 0) close(c->clip_fd);
        free(c->path);
        free(c->err_msg);
        if (c->vnext_cap) video_bytes_release(c->vnext_cap);
        free(c->vnext_buf);
        free(c->anext_buf);
        free(c->aread_raw);
        free(c->cache);
        free(c->loop_pcm);
    }
    memset(c, 0, sizeof *c);
    c->clip_fd = -1;
    helper_init(&c->video);
    helper_init(&c->audio);
    c->memfd = -1;
    c->audio_max = -1;
    c->vloop_cur_idx = -1;
    c->inited = true;
}

void iso_clips_close(void) {
    for (unsigned i = 0; i < MEDIA_MAX_CLIPS; ++i) {
        if (clips[i].inited && (clips[i].open || clips[i].opening || clips[i].open_failed ||
            clips[i].open_busy || clips[i].open_oom ||
            clips[i].clip_fd >= 0 || clips[i].path != NULL || clips[i].video.pid > 0 || clips[i].vr != NULL || clips[i].audio.pid > 0 ||
            clips[i].memfd >= 0 || clips[i].open_job || clips[i].v_job || clips[i].a_job)) {
            clip_clear(&clips[i]);
        }
    }
    (void)blood_dmabuf_free_bank(19000);
    (void)blood_dmabuf_free_bank(19160);
}

// Refuse still-image formats on the clip media path by both extension and
// leading file bytes; still images belong to image/slideshow sources.
static bool ascii_prefix_ci(const uint8_t *p, size_t n, const char *lit) {
    size_t m = strlen(lit);
    if (n < m) return false;
    for (size_t i = 0; i < m; ++i) {
        unsigned char a = p[i];
        unsigned char b = (unsigned char)lit[i];
        if (a >= 'A' && a <= 'Z') a = (unsigned char)(a - 'A' + 'a');
        if (a != b) return false;
    }
    return true;
}

static bool is_still_ext(const char *path, size_t n) {
    size_t i = n;
    while (i > 0) {
        --i;
        if (path[i] == '/' || path[i] == '\\') return false;
        if (path[i] == '.') {
            const char *ext = path + i + 1;
            static const char *const exts[] = {
                "png", "apng", "jpg", "jpeg", "jpe", "jfif", "gif", "webp", "bmp", "dib",
                "tga", "svg", "svgz", "tif", "tiff", "ico", "cur", "heic", "heif", "avif",
                "pbm", "pgm", "ppm", "pnm", "pam", "qoi", "jp2", "j2k", "jpx", "jxl",
                "exr", "psd", "xbm", "xpm", "pcx", "dds", "hdr", NULL
            };
            for (size_t k = 0; exts[k]; ++k) {
                if (strcasecmp(ext, exts[k]) == 0) return true;
            }
            return false;
        }
    }
    return false;
}

static bool is_still_magic(const uint8_t *p, size_t n, int64_t file_size) {
    if (n >= 3 && p[0] == 0xFF && p[1] == 0xD8 && p[2] == 0xFF) return true;
    if (n >= 8 && memcmp(p, "\x89PNG\r\n\x1a\n", 8) == 0) return true;
    if (n >= 6 && (memcmp(p, "GIF87a", 6) == 0 || memcmp(p, "GIF89a", 6) == 0)) return true;
    if (n >= 12 && memcmp(p, "RIFF", 4) == 0 && memcmp(p + 8, "WEBP", 4) == 0) return true;
    if (n >= 26 && p[0] == 'B' && p[1] == 'M' &&
        p[6] == 0 && p[7] == 0 && p[8] == 0 && p[9] == 0) {
        uint32_t dib = get_u32_le(p + 14);
        if (dib == 12u || dib == 40u || dib == 52u || dib == 56u || dib == 108u || dib == 124u) return true;
    }
    if (n >= 4 && ((p[0] == 'I' && p[1] == 'I' && (p[2] == 42 || p[2] == 43) && p[3] == 0) ||
                   (p[0] == 'M' && p[1] == 'M' && p[2] == 0 && (p[3] == 42 || p[3] == 43)))) return true;
    if (n >= 4 && memcmp(p, "qoif", 4) == 0) return true;
    if (n >= 6 && memcmp(p, "8BPS\x00", 5) == 0 && (p[5] == 1 || p[5] == 2)) return true;
    if (n >= 4 && p[0] == 0x76 && p[1] == 0x2F && p[2] == 0x31 && p[3] == 0x01) return true;
    if ((n >= 12 && memcmp(p, "\x00\x00\x00\x0cjP  \r\n\x87\n", 12) == 0) ||
        (n >= 4 && p[0] == 0xFF && p[1] == 0x4F && p[2] == 0xFF && p[3] == 0x51)) return true;
    if ((n >= 2 && p[0] == 0xFF && p[1] == 0x0A) ||
        (n >= 12 && memcmp(p, "\x00\x00\x00\x0cJXL \r\n\x87\n", 12) == 0)) return true;
    if (n >= 3 && p[0] == 'P' && p[1] >= '1' && p[1] <= '7' &&
        (p[2] == ' ' || p[2] == '\t' || p[2] == '\r' || p[2] == '\n' || p[2] == '#')) return true;
    if (n >= 8 && memcmp(p, "DDS \x7c\x00\x00\x00", 8) == 0) return true;
    if ((n >= 10 && memcmp(p, "#?RADIANCE", 10) == 0) ||
        (n >= 6 && memcmp(p, "#?RGBE", 6) == 0)) return true;
    if (n >= 12 && memcmp(p + 4, "ftyp", 4) == 0) {
        static const char *const img_brands[] = {
            "mif1", "msf1", "heic", "heix", "heim", "heis",
            "avif", "avis", "jxl ", "jp2 ", "jpx ", "jpm ", NULL
        };
        for (size_t k = 0; img_brands[k]; ++k) {
            if (memcmp(p + 8, img_brands[k], 4) == 0) return true;
        }
    }
    if (n >= 22 && p[0] == 0 && p[1] == 0 && (p[2] == 1 || p[2] == 2) && p[3] == 0) {
        uint16_t cnt = (uint16_t)((uint16_t)p[4] | ((uint16_t)p[5] << 8));
        uint32_t img_sz = get_u32_le(p + 14);
        uint32_t img_off = get_u32_le(p + 18);
        if (cnt >= 1u && cnt <= 64u && p[9] == 0 && img_sz > 0 &&
            img_off >= 6u + (uint32_t)cnt * 16u &&
            (int64_t)img_off + (int64_t)img_sz <= file_size) {
            return true;
        }
    }
    if (n >= 3 && p[0] == 0x1F && p[1] == 0x8B && p[2] == 0x08) return true;
    size_t off = 0;
    if (n >= 3 && p[0] == 0xEF && p[1] == 0xBB && p[2] == 0xBF) off = 3;
    while (off < n && (p[off] == ' ' || p[off] == '\t' || p[off] == '\r' || p[off] == '\n')) ++off;
    if (ascii_prefix_ci(p + off, n - off, "<svg") ||
        ascii_prefix_ci(p + off, n - off, "<?xml") ||
        ascii_prefix_ci(p + off, n - off, "<!doctype") ||
        ascii_prefix_ci(p + off, n - off, "/* xpm */")) {
        return true;
    }
    return false;
}

// Non-blocking check for background open completion on the media thread.
// Returns 1 when ready, 0 while still opening, -1 when open failed.
static int clip_poll_open(Clip *c) {
    if (c->open) return 1;
    if (c->open_failed || !c->opening || !c->open_job) return -1;
    ClipJob *j = c->open_job;
    pthread_mutex_lock(&j->mu);
    bool done = j->done;
    bool ok = j->ok;
    pthread_mutex_unlock(&j->mu);
    if (!done) return 0;

    c->open_job = NULL;
    c->opening = false;
    if (!ok) {
        c->open_oom = j->oom;
        if (!j->oom && j->err_kind != 0) {
            clip_set_err(c, j->err_kind, j->err_op, j->err_msg, strlen(j->err_msg), NULL, 0u);
        }
        c->open_failed = true;
        job_release(j);
        return -1;
    }

    c->length_samples = j->length_samples;
    c->has_video = j->has_video;
    c->has_audio = j->has_audio;
    c->file_has_audio = j->file_has_audio;
    if (j->has_video) {
        c->video = j->video;
        helper_init(&j->video);
        c->has_vnext = j->has_vnext;
        c->vnext_pos = j->vnext_pos;
        c->vnext_w = j->vnext_w;
        c->vnext_h = j->vnext_h;
        if (c->vnext_cap) video_bytes_release(c->vnext_cap);
        free(c->vnext_buf);
        c->vnext_buf = j->vnext_buf;
        c->vnext_cap = j->vnext_cap;
        j->vnext_buf = NULL;
        j->vnext_cap = 0;
        if (c->loop && c->length_samples <= MEDIA_VLOOP_MAX_SAMPLES) {
            c->vloop_ok = true;
        }
    }
    if (j->has_audio) {
        c->cache = calloc(MEDIA_CACHE_SAMPLES, 2u * sizeof(float));
        if (!c->cache) {
            c->open_failed = true;
            job_release(j);
            return -1;
        }
        if (c->loop && c->length_samples <= MEDIA_AUDIO_LOOP_MAX) {
            c->loop_pcm = calloc((size_t)c->length_samples, 2u * sizeof(float));
            if (!c->loop_pcm) {
                c->open_failed = true;
                job_release(j);
                return -1;
            }
        }
        c->audio = j->audio;
        helper_init(&j->audio);
        audio_rx_reset(c);
        c->a_throttled = false;
        audio_pass_reset(c);
        c->has_anext = j->has_anext;
        c->anext_from = j->anext_from;
        free(c->anext_buf);
        c->anext_buf = j->anext_buf;
        c->anext_len = j->anext_len;
        c->anext_cap = j->anext_cap;
        j->anext_buf = NULL;
        j->anext_cap = 0;
        if (!c->audio.ended) (void)audio_pipeline_fill(c);
    }
    job_release(j);
    c->open = true;
    return 1;
}

bool iso_clip_open(uint32_t i, const uint8_t *path, size_t n, double speed, bool loop, bool audio) {
    if (i >= MEDIA_MAX_CLIPS) return false;
    Clip *c = &clips[i];
    c->open_busy = false;
    c->open_oom = false;
    // Empty path explicitly closes one slot while leaving all other slots open.
    if (!path || n == 0) {
        clip_clear(c);
        return false;
    }
    if (n >= PATH_MAX || memchr(path, 0, n) || path[0] != '/' || !(speed > 0.0 && speed <= 8.0)) {
        if (c->inited) { c->err_kind = 0; free(c->err_msg); c->err_msg = NULL; }
        return false;
    }
    clip_clear(c);
    pthread_once(&bg_once, bg_init);
    pthread_mutex_lock(&bg_lock);
    bool qfull = !bg_pool_ok || bg_q_len >= MEDIA_BG_QUEUE_CAP;
    pthread_mutex_unlock(&bg_lock);
    if (qfull) {
        c->open_busy = true;
        return false;
    }
    c->path = malloc(n + 1u);
    if (!c->path) {
        clip_clear(c);
        c->open_busy = true;
        return false;
    }
    memcpy(c->path, path, n);
    c->path[n] = '\0';
    c->path_len = n;
    c->speed = speed;
    c->loop = loop;
    c->want_audio = audio;

    if (is_still_ext(c->path, c->path_len)) {
        clip_clear(c);
        return false;
    }

    // Pin one regular descriptor without following symlinks and share dups with background helpers.
    errno = 0;
    c->clip_fd = open_regular_nofollow(c->path, c->path_len);
    if (c->clip_fd < 0) {
        int err = errno;
        clip_clear(c);
        if (err == EMFILE || err == ENFILE || err == ENOMEM || err == EAGAIN) c->open_busy = true;
        return false;
    }

    struct stat st;
    if (fstat(c->clip_fd, &st) != 0 || st.st_size <= 0) {
        clip_clear(c);
        return false;
    }
    uint8_t head[512];
    ssize_t got_head;
    do {
        got_head = pread(c->clip_fd, head, sizeof head, 0);
    } while (got_head < 0 && errno == EINTR);
    if (got_head <= 0 || is_still_magic(head, (size_t)got_head, (int64_t)st.st_size)) {
        clip_clear(c);
        return false;
    }

    bool busy = false;
    c->open_job = bg_submit_ex(c, true, false, &busy);
    if (!c->open_job) {
        clip_clear(c);
        c->open_busy = busy;
        return false;
    }
    c->opening = true;
    return true;
}

int32_t iso_clip_info(uint32_t i, uint32_t *flags, uint64_t *length) {
    if (i >= MEDIA_MAX_CLIPS || !flags || !length) return -1;
    Clip *c = &clips[i];
    if (c->open_busy) return -2;
    int open_state = clip_poll_open(c);
    if (open_state == 0) return 0;
    if (open_state < 0) return c->open_oom ? -3 : -1;
    uint32_t fl = 0u;
    if (c->has_video) fl |= 1u;
    if (c->has_audio) fl |= 2u;
    if (c->file_has_audio || c->has_audio) fl |= 4u;
    *flags = fl;
    *length = (c->length_samples > 0) ? (uint64_t)c->length_samples : 0u;
    return 1;
}

uint64_t iso_clip_error(const uint8_t *args, size_t alen, uint8_t *out, size_t cap) {
    if (!args || alen == 0 || alen > 4u || !out || cap < 32u) return 0;
    uint32_t idx = 0;
    for (size_t k = 0; k < alen; ++k) {
        if (args[k] < '0' || args[k] > '9') return 0;
        idx = idx * 10u + (uint32_t)(args[k] - '0');
    }
    if (idx >= MEDIA_MAX_CLIPS) return 0;
    const Clip *c = &clips[idx];
    if (!c->inited || c->err_kind == 0) return 0;
    int n = snprintf((char *)out, cap, "%u\t%s\t%s", (unsigned)c->err_kind, c->err_op, c->err_msg ? c->err_msg : "");
    if (n <= 0) return 0;
    return (size_t)n < cap ? (uint64_t)n : (uint64_t)(cap - 1u);
}

void iso_clip_hold(uint32_t i) {
    if (i >= MEDIA_MAX_CLIPS) return;
    Clip *c = &clips[i];
    if (!c->open || !c->has_vcur || c->memfd < 0) return;
    job_cancel_and_release(&c->v_job);
    job_cancel_and_release(&c->a_job);
    vreader_stop(c);
    helper_stop(&c->video);
    helper_stop(&c->audio);
    vloop_free(c);
    if (c->vnext_cap) video_bytes_release(c->vnext_cap);
    free(c->vnext_buf);
    c->vnext_buf = NULL;
    c->vnext_cap = 0;
    c->has_vnext = false;
    c->vread_stage = 0;
    audio_rx_reset(c);
    free(c->aread_raw);
    c->aread_raw = NULL;
    c->aread_raw_cap = 0;
    free(c->anext_buf);
    c->anext_buf = NULL;
    c->anext_cap = 0;
    c->anext_len = 0;
    c->has_anext = false;
    free(c->cache);
    c->cache = NULL;
    free(c->loop_pcm);
    c->loop_pcm = NULL;
    c->loop_ready = false;
    c->has_audio = false;
    c->a_throttled = false;
    c->a_pending_slow = false;
    c->a_discarding = false;
    c->a_load_at_us = 0;
    c->a_load_pct = 0;
    c->a_heavy_streak = 0;
    if (c->clip_fd >= 0) { close(c->clip_fd); c->clip_fd = -1; }
    c->v_single_frame = true;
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

static void vloop_append(Clip *c, int64_t pts, uint32_t w, uint32_t h, const uint8_t *pixels) {
    if (!c->vloop_ok || c->vloop_ready) return;
    size_t bytes = (size_t)w * (size_t)h * 4u;
    if (c->vloop_count >= MEDIA_VLOOP_MAX_FRAMES ||
        bytes > MEDIA_VLOOP_MAX_BYTES ||
        c->vloop_bytes + bytes > MEDIA_VLOOP_MAX_BYTES ||
        !vloop_bytes_reserve(bytes)) {
        vloop_free(c);
        return;
    }
    if (c->vloop_count == c->vloop_cap) {
        size_t ncap = c->vloop_cap ? c->vloop_cap * 2u : 8u;
        if (ncap > MEDIA_VLOOP_MAX_FRAMES) ncap = MEDIA_VLOOP_MAX_FRAMES;
        VLoopFrame *nf = realloc(c->vloop_frames, ncap * sizeof(VLoopFrame));
        if (!nf) { vloop_bytes_release(bytes); vloop_free(c); return; }
        c->vloop_frames = nf;
        c->vloop_cap = ncap;
    }
    uint8_t *copy = malloc(bytes);
    if (!copy) { vloop_bytes_release(bytes); vloop_free(c); return; }
    memcpy(copy, pixels, bytes);
    c->vloop_frames[c->vloop_count++] = (VLoopFrame){
        .pts = pts, .w = w, .h = h, .pixels = copy, .bytes = bytes
    };
    c->vloop_bytes += bytes;
}

static void vloop_maybe_seal(Clip *c) {
    if (!c->video.ended || !c->loop || !c->has_vcur || c->v_pass_incomplete) return;
    if (c->v_pass_frames == 1u) {
        c->v_single_frame = true;
        vloop_free(c);
        job_cancel_and_release(&c->v_job);
        vreader_stop(c);
        helper_stop(&c->video);
        return;
    }
    if (c->vloop_ok && c->vloop_count >= 2u) {
        c->vloop_ready = true;
        c->vloop_cur_idx = -1;
        job_cancel_and_release(&c->v_job);
        vreader_stop(c);
        helper_stop(&c->video);
    }
}

static void video_maybe_prefetch(Clip *c, int64_t due, bool sub_frame_loop) {
    if (!c->loop || sub_frame_loop || c->v_single_frame || c->vloop_ready || c->vloop_ok) return;
    if (c->v_job) return;
    if (now_us() < c->v_restart_not_before_us) return;
    int64_t lead = c->length_samples / 2;
    if (lead > MEDIA_PREFETCH_LEAD_SAMPLES) lead = MEDIA_PREFETCH_LEAD_SAMPLES;
    if (!c->video.ended && due + lead < c->length_samples) return;
    c->v_job = bg_submit(c, false, false);
}

// Attempt to swap in a completed background video restart without blocking.
// Returns 1 if swapped, 0 if still running or waiting cooldown, -1 if failed.
static int video_try_swap_restart(Clip *c) {
    if (!c->v_job) {
        if (c->vr) vreader_stop(c);
        if (c->vnext_cap) {
            helper_stop(&c->video);
            c->vread_stage = 0;
            c->has_vnext = false;
            video_bytes_release(c->vnext_cap);
            free(c->vnext_buf);
            c->vnext_buf = NULL;
            c->vnext_cap = 0;
        }
        if (now_us() >= c->v_restart_not_before_us) {
            c->v_job = bg_submit(c, false, false);
        }
        return 0;
    }
    ClipJob *j = c->v_job;
    pthread_mutex_lock(&j->mu);
    bool done = j->done;
    bool ok = j->ok;
    uint64_t elapsed = j->elapsed_us;
    pthread_mutex_unlock(&j->mu);
    if (!done) return 0;

    c->v_job = NULL;
    if (elapsed > MEDIA_SLOW_RESTART_US) {
        uint64_t cd = elapsed > MEDIA_MAX_COOLDOWN_US ? MEDIA_MAX_COOLDOWN_US : elapsed;
        c->v_restart_not_before_us = now_us() + cd;
    }
    if (!ok) {
        c->v_restart_not_before_us = now_us() + ((j->oom && (c->vnext_cap || c->vr)) ? 0u : 2000000u);
        job_release(j);
        return -1;
    }

    c->vread_stage = 0;
    vreader_stop(c);
    helper_stop(&c->video);
    c->video = j->video;
    helper_init(&j->video);
    c->has_vnext = j->has_vnext;
    c->vnext_pos = j->vnext_pos;
    c->vnext_w = j->vnext_w;
    c->vnext_h = j->vnext_h;
    if (c->vnext_cap) video_bytes_release(c->vnext_cap);
    free(c->vnext_buf);
    c->vnext_buf = j->vnext_buf;
    c->vnext_cap = j->vnext_cap;
    j->vnext_buf = NULL;
    j->vnext_cap = 0;
    job_release(j);

    if (c->vloop_ok && !c->vloop_ready) {
        vloop_free(c);
        c->vloop_ok = true;
    }
    c->v_wrap_waiting = false;
    c->v_pass_frames = 0;
    c->v_pass_incomplete = false;
    return 1;
}

bool iso_clip_frame(uint32_t i, uint64_t token, uint64_t slot, uint32_t fps, uint32_t *w, uint32_t *h) {
    if (i >= MEDIA_MAX_CLIPS || !w || !h) return false;
    Clip *c = &clips[i];
    int open_state = clip_poll_open(c);
    if (token == 0 && fps == 0) {
        // Readiness probe; slot == 1 also prefetches a background rewind while fading out.
        if (open_state == 0) { *w = 3u; return false; }
        if (open_state < 0) { *w = 4u; return false; }
        if (slot == 1 && c->has_video && !c->v_single_frame && !c->vloop_ready &&
            !c->v_job && c->has_last_raw_due && c->last_slot > 0 &&
            now_us() >= c->v_restart_not_before_us) {
            c->v_job = bg_submit(c, false, false);
        }
        *w = c->has_video ? 0u : 5u;
        *h = 0u;
        return true;
    }
    if (!fps) return false;
    if (open_state == 0) { *w = 3u; return false; }
    if (open_state < 0) { *w = 4u; return false; }
    if (!c->has_video) { *w = 5u; return false; }

    if (c->v_single_frame) return bind_frame(c, token, w, h);

    double step_samples = 48000.0 * c->speed / (double)fps;
    int64_t raw_due = (int64_t)(((double)slot + 0.5) * step_samples);
    bool sub_frame_loop = c->loop && (double)c->length_samples < step_samples;
    int64_t due = (c->loop && !sub_frame_loop) ? (raw_due % c->length_samples) : raw_due;
    bool rewind = c->has_last_raw_due && raw_due < c->last_raw_due;
    c->has_last_raw_due = true;
    c->last_raw_due = raw_due;
    c->last_slot = slot;

    if (!c->vloop_ready && c->vr &&
        (!c->v_wrap_waiting || (c->has_vcur && (c->vloop_ok || c->v_pass_frames == 1u)))) {
        VReader *r = c->vr;
        pthread_mutex_lock(&r->mu);
        if (r->skipped) {
            r->skipped = false;
            c->v_pass_incomplete = true;
            vloop_free(c);
        }
        bool vr_ended = (r->count == 0 && r->ended);
        bool vr_failed = (r->count == 0 && r->failed);
        bool vr_to = r->timed_out;
        bool vr_oom = r->oom;
        uint8_t vr_kind = r->err_kind;
        char *vr_msg = NULL;
        size_t vr_len = 0;
        if (vr_failed) {
            vr_msg = r->err_msg;
            vr_len = r->err_len;
            r->err_msg = NULL;
            r->err_len = 0;
        }
        pthread_mutex_unlock(&r->mu);
        if (vr_failed) {
            vreader_stop(c);
            if (!c->v_wrap_waiting && !(rewind && due < c->video.last)) {
                if (vr_kind == 1u) clip_set_err(c, 1u, "video", vr_msg, vr_len, c->path, c->path_len);
                else if (vr_kind != 0u) clip_set_err(c, vr_kind, "video", NULL, 0u, NULL, 0u);
                free(vr_msg);
                c->open_oom = vr_oom;
                c->video.timed_out = vr_to;
                c->video.poisoned = true;
                *w = vr_oom ? 6u : (vr_to ? 1u : 2u);
                return false;
            }
            free(vr_msg);
            c->open_oom = false;
        } else if (vr_ended) {
            vreader_stop(c);
            c->video.ended = true;
            vloop_maybe_seal(c);
            if (c->v_single_frame) return bind_frame(c, token, w, h);
        }
    }

    if (c->vloop_ready) {
        size_t pick = 0;
        for (size_t k = 0; k < c->vloop_count; ++k) {
            if (c->vloop_frames[k].pts <= due) pick = k;
            else break;
        }
        VLoopFrame *vf = &c->vloop_frames[pick];
        if ((int)pick != c->vloop_cur_idx || !c->has_vcur) {
            if (!ensure_memfd(c, vf->w, vf->h)) { *w = c->open_oom ? 6u : 2u; return false; }
            memcpy(c->map, vf->pixels, vf->bytes);
            c->vcur_w = vf->w;
            c->vcur_h = vf->h;
            c->has_vcur = true;
            c->vloop_cur_idx = (int)pick;
        }
        return bind_frame(c, token, w, h);
    }

    // Forward loop wraps hold the last picture; explicit backward rewinds
    // drop it so a stale frame never shows while restarting or on a late pts.
    if (rewind && (c->v_wrap_waiting || due < c->video.last || c->v_pass_frames == 0)) {
        c->has_vcur = false;
    }
    if (c->v_wrap_waiting || due < c->video.last) {
        c->v_wrap_waiting = true;
        int sr = video_try_swap_restart(c);
        if (sr <= 0) {
            if (c->has_vcur) return bind_frame(c, token, w, h);
            *w = 3u;
            return false;
        }
    }
    c->video.last = due;

    // Let ordinary advancing catch-up run via the non-blocking reader; cap only
    // non-advancing or overly dense pictures and hold the current picture when hit.
    unsigned excess_steps = 0;
    size_t excess_bytes = 0;
    uint64_t excess_us = 0;
    bool has_max_pts = false;
    int64_t max_pts = 0;

    // Consume the initial frame decoded by ClipJob once per open/loop wrap,
    // release its heap buffer, and start the background VReader for the rest.
    if (c->has_vnext && (c->vnext_pos <= due || !c->has_vcur)) {
        size_t bytes = (size_t)c->vnext_w * (size_t)c->vnext_h * 4u;
        if (!ensure_memfd(c, c->vnext_w, c->vnext_h)) { *w = c->open_oom ? 6u : 2u; return false; }
        memcpy(c->map, c->vnext_buf, bytes);
        c->vcur_w = c->vnext_w;
        c->vcur_h = c->vnext_h;
        c->has_vcur = true;
        if (c->v_pass_frames < 2u) c->v_pass_frames++;
        if (c->vloop_ok) vloop_append(c, c->vnext_pos, c->vnext_w, c->vnext_h, c->vnext_buf);
        max_pts = c->vnext_pos;
        has_max_pts = true;
        c->has_vnext = false;
        if (c->vnext_cap) video_bytes_release(c->vnext_cap);
        free(c->vnext_buf);
        c->vnext_buf = NULL;
        c->vnext_cap = 0;
        if (!c->video.ended && !vreader_start(c, bytes)) {
            helper_stop(&c->video);
            c->video.poisoned = true;
            *w = 2u;
            return false;
        }
    }

    if (c->vr) {
        VReader *r = c->vr;
        VBuf to_drop[MEDIA_VR_SLOTS];
        unsigned drop_n = 0;
        bool popped = false;
        bool vr_ended = false, vr_failed = false, vr_to = false, vr_oom = false;
        uint8_t vr_kind = 0;
        char *vr_msg = NULL;
        size_t vr_len = 0;
        pthread_mutex_lock(&r->mu);
        if (r->skipped) {
            r->skipped = false;
            c->v_pass_incomplete = true;
            vloop_free(c);
        }
        bool due_changed = (!r->has_due || r->target_due != due);
        r->target_due = due;
        r->has_due = true;
        while (r->count > 0 && (r->q[r->head].pos <= due || !c->has_vcur)) {
            VSlot vs = r->q[r->head];
            bool advancing = !has_max_pts || vs.pos >= max_pts + MEDIA_VIDEO_MIN_STEP;
            if (!advancing && c->has_vcur &&
                (excess_steps >= MEDIA_VIDEO_EXCESS_STEPS ||
                 excess_bytes >= MEDIA_VIDEO_EXCESS_BYTES ||
                 excess_us >= MEDIA_VIDEO_EXCESS_US)) {
                c->v_pass_incomplete = true;
                vloop_free(c);
                break;
            }
            r->q[r->head] = (VSlot){ .buf = { -1, NULL, 0 } };
            r->head = (r->head + 1u) % MEDIA_VR_SLOTS;
            r->count--;
            popped = true;
            if (c->bound_token) {
                (void)blood_dmabuf_unbind(c->bound_token);
                c->bound_token = 0;
            }
            VBuf old = { c->memfd, c->map, c->map_size };
            c->memfd = vs.buf.fd;
            c->map = vs.buf.map;
            c->map_size = vs.buf.size;
            c->vcur_w = vs.w;
            c->vcur_h = vs.h;
            c->has_vcur = true;
            if (old.fd >= 0) {
                if (r->spare_count < MEDIA_VR_SLOTS) r->spare[r->spare_count++] = old;
                else if (drop_n < MEDIA_VR_SLOTS) to_drop[drop_n++] = old;
            }
            if (c->v_pass_frames < 2u) c->v_pass_frames++;
            if (c->vloop_ok) vloop_append(c, vs.pos, vs.w, vs.h, c->map);
            if (advancing) {
                max_pts = vs.pos;
                has_max_pts = true;
            } else {
                excess_steps++;
                excess_bytes += vs.buf.size;
            }
        }
        if (popped || due_changed) pthread_cond_signal(&r->cond);
        vr_ended = (r->count == 0 && r->ended);
        vr_failed = (r->count == 0 && r->failed);
        if (vr_failed) {
            vr_to = r->timed_out;
            vr_oom = r->oom;
            vr_kind = r->err_kind;
            vr_msg = r->err_msg;
            vr_len = r->err_len;
            r->err_msg = NULL;
            r->err_len = 0;
        }
        pthread_mutex_unlock(&r->mu);
        for (unsigned k = 0; k < drop_n; ++k) vbuf_drop(&to_drop[k]);
        if (vr_failed) {
            vreader_stop(c);
            if (vr_kind == 1u) clip_set_err(c, 1u, "video", vr_msg, vr_len, c->path, c->path_len);
            else if (vr_kind != 0u) clip_set_err(c, vr_kind, "video", NULL, 0u, NULL, 0u);
            free(vr_msg);
            c->open_oom = vr_oom;
            c->video.timed_out = vr_to;
            c->video.poisoned = true;
            *w = vr_oom ? 6u : (vr_to ? 1u : 2u);
            return false;
        }
        if (vr_ended) {
            vreader_stop(c);
            c->video.ended = true;
        }
    }

    vloop_maybe_seal(c);
    video_maybe_prefetch(c, due, sub_frame_loop);

    if (!c->has_vcur && c->vr != NULL) { *w = 3u; return false; }
    if (!bind_frame(c, token, w, h)) { *w = 2u; return false; }
    return true;
}

static void cache_zero_range(Clip *c, int64_t from, int64_t to) {
    if (!c->cache || to <= from) return;
    int64_t start = from;
    if (to - start > MEDIA_CACHE_SAMPLES) start = to - MEDIA_CACHE_SAMPLES;
    for (int64_t p = start; p < to; ++p) {
        size_t idx = (size_t)((uint64_t)p % MEDIA_CACHE_SAMPLES) * 2u;
        c->cache[idx] = 0.0f;
        c->cache[idx + 1u] = 0.0f;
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
        if (u_base - c->cache_end <= MEDIA_HISTORY_SAMPLES / 2) {
            cache_zero_range(c, c->cache_end, u_base);
        } else {
            c->cache_from = u_base;
            c->cache_end = u_base;
        }
    }
    int64_t start = u_base;
    if (u_end - start > MEDIA_CACHE_SAMPLES) start = u_end - MEDIA_CACHE_SAMPLES;
    for (int64_t p = start; p < u_end; ++p) {
        size_t di = (size_t)((uint64_t)p % MEDIA_CACHE_SAMPLES) * 2u;
        size_t si = (size_t)(p - u_base) * 2u;
        c->cache[di] = src[si];
        c->cache[di + 1u] = src[si + 1u];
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

static void loop_seal(Clip *c) {
    c->loop_filled = c->length_samples;
    c->loop_ready = true;
    c->has_anext = false;
    audio_rx_reset(c);
    job_cancel_and_release(&c->a_job);
    helper_stop(&c->audio);
}

static void loop_record_pcm(Clip *c, int64_t file_base, const float *src, int64_t count) {
    if (!c->loop_pcm || c->loop_ready || c->loop_dirty || !src || count <= 0) return;
    int64_t f0 = file_base;
    int64_t f1 = file_base + count;
    if (f1 <= 0 || f0 >= c->length_samples) return;
    int64_t copy_from = f0 < 0 ? 0 : f0;
    int64_t copy_to = f1 > c->length_samples ? c->length_samples : f1;
    if (copy_to <= c->loop_filled) return;
    if (copy_from < c->loop_filled) copy_from = c->loop_filled;
    for (int64_t p = copy_from; p < copy_to; ++p) {
        size_t si = (size_t)(p - f0) * 2u;
        size_t di = (size_t)p * 2u;
        c->loop_pcm[di] = isfinite(src[si]) ? src[si] : 0.0f;
        c->loop_pcm[di + 1u] = isfinite(src[si + 1u]) ? src[si + 1u] : 0.0f;
    }
    c->loop_filled = copy_to;
    if (c->loop_filled >= c->length_samples) loop_seal(c);
}

static void loop_finish_on_eof(Clip *c) {
    if (!c->loop_pcm || c->loop_ready || c->loop_dirty || !c->audio.ended) return;
    loop_seal(c);
}

static void audio_maybe_prefetch(Clip *c, int64_t raw_pos) {
    if (!c->loop || c->loop_ready || c->audio_failed || c->a_job) return;
    if (c->loop_pcm && !c->loop_dirty) return;
    if (now_us() < c->a_restart_not_before_us) return;
    int64_t file_pos = raw_pos % c->length_samples;
    int64_t lead = c->length_samples / 2;
    if (lead > MEDIA_PREFETCH_LEAD_SAMPLES) lead = MEDIA_PREFETCH_LEAD_SAMPLES;
    if (!c->audio.ended && !c->a_epoch_done && file_pos + lead < c->length_samples) return;
    c->a_job = bg_submit(c, false, true);
}

// Attempt to swap in a completed background audio restart without blocking.
// Returns 1 if swapped, 0 if still running/waiting, -1 if permanently failed.
static int audio_try_swap_restart(Clip *c, bool keep_cache, int64_t new_epoch, int64_t reset_pos) {
    if (!c->a_job) {
        if (now_us() >= c->a_restart_not_before_us) {
            c->a_job = bg_submit(c, false, true);
        }
        return 0;
    }
    ClipJob *j = c->a_job;
    pthread_mutex_lock(&j->mu);
    bool done = j->done;
    bool ok = j->ok;
    uint64_t elapsed = j->elapsed_us;
    pthread_mutex_unlock(&j->mu);
    if (!done) return 0;

    c->a_job = NULL;
    if (elapsed > MEDIA_SLOW_RESTART_US) {
        uint64_t cd = elapsed > MEDIA_MAX_COOLDOWN_US ? MEDIA_MAX_COOLDOWN_US : elapsed;
        c->a_restart_not_before_us = now_us() + cd;
    }
    if (!ok) {
        c->audio_failed = true;
        helper_stop(&c->audio);
        job_release(j);
        return -1;
    }

    if (keep_cache) {
        if (c->cache_end > c->cache_from && new_epoch == c->audio_epoch + 1) {
            int64_t boundary = new_epoch * c->length_samples;
            if (boundary > c->cache_end && boundary - c->cache_end <= MEDIA_HISTORY_SAMPLES / 2) {
                cache_zero_range(c, c->cache_end, boundary);
            }
        }
    } else {
        c->cache_from = reset_pos;
        c->cache_end = reset_pos;
        c->audio_max = reset_pos;
    }
    c->audio_epoch = new_epoch;
    if (c->loop_pcm && !c->loop_ready) {
        memset(c->loop_pcm, 0, (size_t)c->length_samples * 2u * sizeof(float));
        c->loop_filled = 0;
        c->loop_dirty = false;
    }
    helper_stop(&c->audio);
    c->audio = j->audio;
    helper_init(&j->audio);
    audio_rx_reset(c);
    audio_pass_reset(c);
    c->has_anext = j->has_anext;
    c->anext_from = j->anext_from;
    free(c->anext_buf);
    c->anext_buf = j->anext_buf;
    c->anext_len = j->anext_len;
    c->anext_cap = j->anext_cap;
    j->anext_buf = NULL;
    j->anext_cap = 0;
    job_release(j);
    c->a_reset_pending = false;
    if (!c->audio.ended) (void)audio_pipeline_fill(c);
    return 1;
}

static inline void write_stereo(float *dst, size_t j, float l, float r) {
    dst[j] = isfinite(l) ? l : 0.0f;
    dst[128u + j] = isfinite(r) ? r : 0.0f;
}

static inline void write_loop(const Clip *c, float *dst, size_t j, int64_t raw_pos) {
    size_t idx = (size_t)((uint64_t)raw_pos % (uint64_t)c->length_samples) * 2u;
    write_stereo(dst, j, c->loop_pcm[idx], c->loop_pcm[idx + 1u]);
}

// The graph uses two 128-sample planes (L then R); the helper produces interleaved stereo.
bool iso_clip_pcm(uint32_t i, uint64_t start, float *dst, size_t n) {
    if (i >= MEDIA_MAX_CLIPS || !dst || n != 256 || start > UINT64_C(1000000000000)) return false;
    Clip *c = &clips[i];
    int open_state = clip_poll_open(c);
    if (open_state == 0) {
        memset(dst, 0, n * sizeof(float));
        return true;
    }
    if (open_state < 0 || !c->has_audio || c->audio_failed || (!c->cache && !c->loop_ready)) {
        return false;
    }
    if (c->loop_ready) {
        for (size_t j = 0; j < 128; ++j) {
            int64_t raw_pos = (int64_t)(((double)(start + j)) * c->speed);
            if (raw_pos < 0) raw_pos = 0;
            write_loop(c, dst, j, raw_pos);
        }
        return true;
    }
    audio_win_begin(c, now_us());
    bool read_blocked = false;
    int64_t last_raw_pos = 0;

    for (size_t j = 0; j < 128; ++j) {
        int64_t raw_pos = (int64_t)(((double)(start + j)) * c->speed);
        if (raw_pos < 0) raw_pos = 0;
        last_raw_pos = raw_pos;
        if (!c->loop && raw_pos >= c->length_samples) {
            write_stereo(dst, j, 0.0f, 0.0f);
            continue;
        }
        if (c->loop_ready) {
            write_loop(c, dst, j, raw_pos);
            continue;
        }
        if (c->a_reset_pending) {
            int sr = audio_try_swap_restart(c, false, c->a_reset_epoch, c->a_reset_pos);
            if (sr < 0) return false;
            if (sr == 0) {
                write_stereo(dst, j, 0.0f, 0.0f);
                continue;
            }
            if (c->audio.ended) loop_finish_on_eof(c);
            if (c->loop_ready) {
                write_loop(c, dst, j, raw_pos);
                continue;
            }
        }
        if (raw_pos >= c->cache_from && raw_pos < c->cache_end) {
            if (raw_pos > c->audio_max) c->audio_max = raw_pos;
            size_t idx = (size_t)((uint64_t)raw_pos % MEDIA_CACHE_SAMPLES) * 2u;
            write_stereo(dst, j, c->cache[idx], c->cache[idx + 1u]);
            continue;
        }
        int64_t target_epoch = c->loop ? (raw_pos / c->length_samples) : 0;
        if (!c->audio_started) {
            c->audio_started = true;
            c->audio_epoch = target_epoch;
            c->audio_max = raw_pos;
            if (c->audio.ended) loop_finish_on_eof(c);
            if (c->loop_ready) {
                write_loop(c, dst, j, raw_pos);
                continue;
            }
        }
        // Keep trailing outputs (stream, archive, monitor, Cover) from restarting the decoder.
        if (c->audio_max >= 0 && raw_pos < c->audio_max) {
            if (c->audio_max - raw_pos <= MEDIA_HISTORY_SAMPLES) {
                write_stereo(dst, j, 0.0f, 0.0f);
                continue;
            }
            if (c->a_throttled && audio_throttle_exhausted(c)) {
                write_stereo(dst, j, 0.0f, 0.0f);
                continue;
            }
            // Genuine backward reset (such as restart_on_activate): run off-thread.
            c->a_reset_pending = true;
            c->a_reset_pos = raw_pos;
            c->a_reset_epoch = target_epoch;
            int sr = audio_try_swap_restart(c, false, target_epoch, raw_pos);
            if (sr < 0) return false;
            if (sr == 0) {
                write_stereo(dst, j, 0.0f, 0.0f);
                continue;
            }
            if (c->audio.ended) loop_finish_on_eof(c);
            if (c->loop_ready) {
                write_loop(c, dst, j, raw_pos);
                continue;
            }
        }
        if (raw_pos > c->audio_max) c->audio_max = raw_pos;

        if (target_epoch > c->audio_epoch) {
            if (c->loop_pcm && !c->loop_ready && !c->loop_dirty) {
                while (!c->loop_ready && !read_blocked) {
                    if (!c->has_anext) {
                        if (c->audio.ended || c->a_epoch_done) break;
                        int pr = audio_step_nonblock(c, raw_pos, true);
                        if (pr < 0) {
                            c->audio_failed = true;
                            helper_stop(&c->audio);
                            return false;
                        }
                        if (pr == 0) {
                            read_blocked = true;
                            break;
                        }
                        if (!c->has_anext) break;
                    }
                    if (c->anext_from >= c->length_samples) {
                        loop_seal(c);
                        break;
                    }
                    loop_record_pcm(c, c->anext_from, c->anext_buf, (int64_t)c->anext_len);
                    if (c->loop_ready) break;
                    c->has_anext = false;
                    if (!c->audio.ended && !audio_pipeline_fill(c)) {
                        c->audio_failed = true;
                        helper_stop(&c->audio);
                        return false;
                    }
                }
                if (!c->loop_ready && c->audio.ended) loop_finish_on_eof(c);
                if (c->loop_ready) {
                    write_loop(c, dst, j, raw_pos);
                    continue;
                }
                if (read_blocked) {
                    write_stereo(dst, j, 0.0f, 0.0f);
                    continue;
                }
            }
            if (c->a_throttled && audio_throttle_exhausted(c)) {
                write_stereo(dst, j, 0.0f, 0.0f);
                continue;
            }
            int sr = audio_try_swap_restart(c, true, target_epoch, raw_pos);
            if (sr < 0) return false;
            if (sr == 0) {
                write_stereo(dst, j, 0.0f, 0.0f);
                continue;
            }
            if (c->audio.ended) loop_finish_on_eof(c);
            if (c->loop_ready) {
                write_loop(c, dst, j, raw_pos);
                continue;
            }
        }

        while (!read_blocked) {
            if (!c->has_anext) {
                if (c->audio.ended || c->a_epoch_done) break;
                int pr = audio_step_nonblock(c, raw_pos, c->a_discarding);
                if (pr < 0) {
                    c->audio_failed = true;
                    helper_stop(&c->audio);
                    return false;
                }
                if (pr == 0) {
                    read_blocked = true;
                    break;
                }
                if (!c->has_anext) break;
            }
            if (c->loop_pcm && !c->loop_ready && !c->loop_dirty) {
                if (c->anext_from >= c->length_samples) {
                    loop_seal(c);
                    break;
                }
                loop_record_pcm(c, c->anext_from, c->anext_buf, (int64_t)c->anext_len);
                if (c->loop_ready) break;
            }
            int64_t u_base = c->audio_epoch * c->length_samples + c->anext_from;
            int64_t u_end = u_base + (int64_t)c->anext_len;
            if (c->loop) {
                int64_t epoch_end = (c->audio_epoch + 1) * c->length_samples;
                if (u_base >= epoch_end) {
                    c->has_anext = false;
                    c->a_epoch_done = true;
                    break;
                }
                if (u_end > epoch_end) u_end = epoch_end;
            }
            if (raw_pos >= u_end) {
                if (u_end > c->cache_end && raw_pos - u_end < MEDIA_CACHE_SAMPLES) {
                    int64_t slice_from = (c->cache_end > u_base && c->cache_end < u_end) ? c->cache_end : u_base;
                    if (u_end - slice_from > MEDIA_HISTORY_SAMPLES / 2) slice_from = u_end - MEDIA_HISTORY_SAMPLES / 2;
                    cache_append_pcm(c, slice_from, c->anext_buf + (size_t)(slice_from - u_base) * 2u, u_end - slice_from);
                }
                c->a_discarding = true;
                c->has_anext = false;
                if (!c->audio.ended && !c->a_epoch_done && !audio_pipeline_fill(c)) {
                    c->audio_failed = true;
                    helper_stop(&c->audio);
                    return false;
                }
                continue;
            }
            c->a_discarding = false;
            if (raw_pos < u_base) {
                if (u_base - raw_pos <= MEDIA_HISTORY_SAMPLES / 2) {
                    int64_t fill_to = raw_pos + (int64_t)(128u - j);
                    if (fill_to > u_base) fill_to = u_base;
                    int64_t fill_from = (c->cache_end > c->cache_from && c->cache_end <= raw_pos) ? c->cache_end : raw_pos;
                    cache_zero_range(c, fill_from, fill_to);
                }
                break;
            }
            int64_t fill_from = (c->cache_end > c->cache_from && c->cache_end > u_base && c->cache_end <= raw_pos)
                ? c->cache_end : u_base;
            int64_t fill_to = u_end;
            if (fill_to - fill_from > MEDIA_HISTORY_SAMPLES / 2) {
                fill_to = raw_pos + 16384;
                if (fill_to > u_end) fill_to = u_end;
                if (fill_to - fill_from > MEDIA_HISTORY_SAMPLES / 2) fill_from = fill_to - MEDIA_HISTORY_SAMPLES / 2;
            }
            cache_append_pcm(c, fill_from, c->anext_buf + (size_t)(fill_from - u_base) * 2u, fill_to - fill_from);
            if (fill_to >= u_end) {
                c->has_anext = false;
                if (!c->audio.ended && !c->a_epoch_done && !audio_pipeline_fill(c)) {
                    c->audio_failed = true;
                    helper_stop(&c->audio);
                    return false;
                }
            }
            break;
        }
        if (c->audio_failed || c->audio.poisoned) {
            c->audio_failed = true;
            helper_stop(&c->audio);
            return false;
        }
        if (c->audio.ended) loop_finish_on_eof(c);
        if (c->loop_ready) {
            write_loop(c, dst, j, raw_pos);
            continue;
        }
        if ((c->audio.ended || c->a_epoch_done) && !c->has_anext && raw_pos >= c->cache_end) {
            int64_t fill_to = raw_pos + (int64_t)(128u - j);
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
        if (raw_pos >= c->cache_from && raw_pos < c->cache_end) {
            size_t idx = (size_t)((uint64_t)raw_pos % MEDIA_CACHE_SAMPLES) * 2u;
            write_stereo(dst, j, c->cache[idx], c->cache[idx + 1u]);
        } else {
            write_stereo(dst, j, 0.0f, 0.0f);
        }
    }
    if (!read_blocked) (void)audio_pipeline_fill(c);
    audio_maybe_prefetch(c, last_raw_pos);
    return true;
}

// --- Atomic no-follow picture file handles & immutable sealed memfd stills ---
enum { PIC_FILE_SLOTS = 16, STILL_POOL_SLOTS = 384, STILL_BIND_SLOTS = 256 };
_Static_assert(STILL_POOL_SLOTS < 65535, "still id slot bits");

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
            id = (still_seq << 16) | (uint64_t)(i + 1u);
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
    unsigned idx = (unsigned)((still_id & 0xffffu) - 1u);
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
    unsigned idx = (unsigned)((still_id & 0xffffu) - 1u);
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
    // 16 MiB SVG/SVGZ + up to 4 MiB parent-supplied bundled fonts + ISV2 framing.
    SVG_MAX_INPUT = 20u * 1024u * 1024u + 4096u,
    SVG_WALL_MS = 5000ULL,
    SVG_MAX_RSS = 768ULL * 1024ULL * 1024ULL,
    SVG_MAX_AS = 1536ULL * 1024ULL * 1024ULL,
};

typedef struct {
    bool in_use;
    pid_t pid;
    int in_fd;
    int out_fd;
    int exec_fd;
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
    if (s->exec_fd >= 0) { close(s->exec_fd); s->exec_fd = -1; }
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
    int exec_p[2] = { -1, -1 };
    if (pipe2(in_p, O_CLOEXEC) != 0 || pipe2(out_p, O_CLOEXEC) != 0 ||
        pipe2(exec_p, O_CLOEXEC) != 0) {
        free(buf);
        if (in_p[0] >= 0) close(in_p[0]);
        if (in_p[1] >= 0) close(in_p[1]);
        if (out_p[0] >= 0) close(out_p[0]);
        if (out_p[1] >= 0) close(out_p[1]);
        if (exec_p[0] >= 0) close(exec_p[0]);
        if (exec_p[1] >= 0) close(exec_p[1]);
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
        close(exec_p[0]); close(exec_p[1]);
        return -1;
    }
    if (pid == 0) {
        (void)prctl(PR_SET_PDEATHSIG, SIGKILL);
        if (dup2(in_p[0], STDIN_FILENO) < 0 || dup2(out_p[1], STDOUT_FILENO) < 0) _exit(127);
        int dn = open("/dev/null", O_WRONLY);
        if (dn >= 0) {
            (void)dup2(dn, STDERR_FILENO);
            if (dn > STDERR_FILENO && dn != exec_p[1]) close(dn);
        }
        // Keep the exec-status write end on fd 3 with FD_CLOEXEC so the parent
        // waits until execve replaces the forked COW address space before
        // checking /proc/<pid>/statm against SVG_MAX_RSS.
        if (exec_p[1] != 3) {
            if (dup3(exec_p[1], 3, O_CLOEXEC) < 0) _exit(127);
        } else if (fcntl(3, F_SETFD, FD_CLOEXEC) < 0) {
            _exit(127);
        }
#ifdef __NR_close_range
        if (syscall(__NR_close_range, 4u, ~0u, 0u) != 0)
#endif
        {
            for (int fd = 4; fd < max_fd; ++fd) close(fd);
        }
        struct rlimit as_lim = { (rlim_t)SVG_MAX_AS, (rlim_t)SVG_MAX_AS };
        (void)setrlimit(RLIMIT_AS, &as_lim);
        struct rlimit nf_lim = { 16, 16 };
        (void)setrlimit(RLIMIT_NOFILE, &nf_lim);
        char *argv[] = { exe_c, (char *)"--svg-render", NULL };
        execve(exe_c, argv, envp);
        uint8_t fail_byte = 1;
        ssize_t wr;
        do { wr = write(3, &fail_byte, 1); } while (wr < 0 && errno == EINTR);
        _exit(127);
    }

    close(in_p[0]);
    close(out_p[1]);
    close(exec_p[1]);
    (void)fcntl(in_p[1], F_SETFL, O_NONBLOCK);
    (void)fcntl(out_p[0], F_SETFL, O_NONBLOCK);
    (void)fcntl(exec_p[0], F_SETFL, O_NONBLOCK);

    int64_t slot_id = -1;
    pthread_mutex_lock(&svg_proc_lock);
    for (int i = 0; i < SVG_PROC_SLOTS; ++i) {
        if (!svg_procs[i].in_use) {
            svg_procs[i].in_use = true;
            svg_procs[i].pid = pid;
            svg_procs[i].in_fd = in_p[1];
            svg_procs[i].out_fd = out_p[0];
            svg_procs[i].exec_fd = exec_p[0];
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
        close(exec_p[0]);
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
    if (s->exec_fd >= 0) {
        uint8_t fail_byte = 0;
        ssize_t er;
        do { er = read(s->exec_fd, &fail_byte, 1); } while (er < 0 && errno == EINTR);
        if (er == 0) {
            close(s->exec_fd);
            s->exec_fd = -1;
        } else if (er > 0 || (errno != EAGAIN && errno != EWOULDBLOCK)) {
            svg_slot_kill_reap(s);
            return -2;
        }
    }
    if (s->exec_fd < 0 && svg_proc_rss_bytes(s->pid) > SVG_MAX_RSS) {
        svg_slot_kill_reap(s);
        return -3;
    }

    struct pollfd fds[3];
    nfds_t nfds = 0;
    int out_idx = -1, in_idx = -1;
    if (s->exec_fd >= 0) {
        fds[nfds].fd = s->exec_fd;
        fds[nfds].events = POLLIN;
        fds[nfds].revents = 0;
        nfds++;
    }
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
            if (s->exec_fd >= 0) { close(s->exec_fd); s->exec_fd = -1; }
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

// --- Out-of-process `--machine-calibration-worker` child runner (Linux) ---
// Single-purpose killable helper: minimal env (no secrets), PR_SET_PDEATHSIG(SIGKILL)
// plus stdin kept open as a parent-death pipe, 28 s self-exit watchdog, 29 s parent
// kill+reap deadline. Stays within GLIBC_2.34.

enum {
    CAL_PROC_SLOTS = 2,
    CAL_MAX_INPUT = 16384u,
    CAL_WALL_MS = 29000ULL,
    CAL_CHILD_MS = 28000ULL,
};

typedef struct {
    bool in_use;
    uint32_t gen;
    pid_t pid;
    int in_fd;
    int out_fd;
    uint8_t *in_buf;
    size_t in_len;
    size_t in_off;
    uint64_t deadline_ns;
} CalProcSlot;

static pthread_mutex_t cal_proc_lock = PTHREAD_MUTEX_INITIALIZER;
static CalProcSlot cal_procs[CAL_PROC_SLOTS];
static uint32_t cal_next_gen = 1;
static pthread_once_t cal_guard_once = PTHREAD_ONCE_INIT;
static pid_t cal_orig_ppid = 0;

static void *cal_watchdog_thread(void *arg) {
    (void)arg;
    uint64_t deadline = svg_mono_ns() + CAL_CHILD_MS * 1000000ULL;
    for (;;) {
        if (svg_mono_ns() >= deadline) _exit(2);
        if (cal_orig_ppid > 1 && getppid() != cal_orig_ppid) _exit(2);
        struct pollfd pfd;
        pfd.fd = STDIN_FILENO;
        pfd.events = 0;
        pfd.revents = 0;
        int r = poll(&pfd, 1, 200);
        if (r > 0 && (pfd.revents & (POLLHUP | POLLERR | POLLNVAL))) _exit(2);
    }
    return NULL;
}

static void cal_guard_start(void) {
    (void)setpriority(PRIO_PROCESS, 0, 10);
    cal_orig_ppid = getppid();
    pthread_t th;
    if (pthread_create(&th, NULL, cal_watchdog_thread, NULL) == 0) {
        (void)pthread_detach(th);
    } else {
        (void)alarm(28);
    }
}

void iso_cal_child_guard(void) {
    (void)pthread_once(&cal_guard_once, cal_guard_start);
}

bool iso_pid_dead(uint32_t pid) {
    if (pid == 0 || pid > 0x7fffffffu) return false;
    return kill((pid_t)pid, 0) != 0 && errno == ESRCH;
}

static void cal_slot_kill_reap(CalProcSlot *s) {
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

static CalProcSlot *cal_lookup_locked(int64_t handle) {
    if (handle <= 0) return NULL;
    int idx = (int)(handle & 0xff);
    uint32_t gen = (uint32_t)((uint64_t)handle >> 8);
    if (idx < 0 || idx >= CAL_PROC_SLOTS || gen == 0) return NULL;
    CalProcSlot *s = &cal_procs[idx];
    return (s->in_use && s->gen == gen) ? s : NULL;
}

int64_t iso_cal_spawn(const uint8_t *exe, size_t exe_len, const uint8_t *data, size_t data_len) {
    if (!exe || exe_len == 0 || exe_len >= PATH_MAX || !data || data_len == 0 || data_len > CAL_MAX_INPUT) {
        return -1;
    }
    char exe_c[PATH_MAX];
    memcpy(exe_c, exe, exe_len);
    exe_c[exe_len] = '\0';
    if (memchr(exe_c, '\0', exe_len) != NULL) return -1;

    uint8_t *buf = (uint8_t *)malloc(8u + data_len);
    if (!buf) return -1;
    buf[0] = 'I'; buf[1] = 'C'; buf[2] = 'A'; buf[3] = 'L';
    uint32_t dlen = (uint32_t)data_len;
    buf[4] = (uint8_t)(dlen & 0xffu);
    buf[5] = (uint8_t)((dlen >> 8) & 0xffu);
    buf[6] = (uint8_t)((dlen >> 16) & 0xffu);
    buf[7] = (uint8_t)((dlen >> 24) & 0xffu);
    memcpy(buf + 8, data, data_len);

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

    static const char *const allow[] = {
        "LD_LIBRARY_PATH", "ISOCAST_VIDEO_ENCODER", "BLOOD_OPENH264_PATH", "ISOCAST_OPENH264",
        "VK_DRIVER_FILES", "VK_ICD_FILENAMES", "LIBVA_DRIVER_NAME", "LIBVA_DRIVERS_PATH",
        "XDG_RUNTIME_DIR", "TMPDIR",
    };
    enum { CAL_ENV_MAX = 10 };
    char env_store[CAL_ENV_MAX][4096];
    char *envp[CAL_ENV_MAX + 1];
    memset(envp, 0, sizeof envp);
    size_t nenv = 0;
    for (size_t i = 0; i < CAL_ENV_MAX; ++i) {
        const char *v = getenv(allow[i]);
        if (!v || !v[0]) continue;
        size_t kl = strlen(allow[i]), vl = strlen(v);
        if (kl + 1 + vl + 1 <= sizeof env_store[nenv]) {
            memcpy(env_store[nenv], allow[i], kl);
            env_store[nenv][kl] = '=';
            memcpy(env_store[nenv] + kl + 1, v, vl + 1);
            envp[nenv] = env_store[nenv];
            nenv++;
        }
    }

    long open_max = sysconf(_SC_OPEN_MAX);
    int max_fd = (open_max > 3 && open_max <= 4096) ? (int)open_max : 4096;
    pid_t parent_pid = getpid();
    pid_t pid = fork();
    if (pid < 0) {
        free(buf);
        close(in_p[0]); close(in_p[1]); close(out_p[0]); close(out_p[1]);
        return -1;
    }
    if (pid == 0) {
        (void)prctl(PR_SET_PDEATHSIG, SIGKILL);
        if (getppid() != parent_pid) _exit(2);
        if (dup2(in_p[0], STDIN_FILENO) < 0 || dup2(out_p[1], STDOUT_FILENO) < 0) _exit(127);
        int dn = open("/dev/null", O_WRONLY);
        if (dn < 0 || dup2(dn, STDERR_FILENO) < 0) _exit(127);
#ifdef __NR_close_range
        if (syscall(__NR_close_range, 3u, ~0u, 0u) != 0)
#endif
        {
            for (int fd = 3; fd < max_fd; ++fd) close(fd);
        }
        char *argv[] = { exe_c, (char *)"--machine-calibration-worker", NULL };
        execve(exe_c, argv, envp);
        _exit(127);
    }

    close(in_p[0]);
    close(out_p[1]);
    (void)fcntl(in_p[1], F_SETFL, O_NONBLOCK);
    (void)fcntl(out_p[0], F_SETFL, O_NONBLOCK);

    size_t total = 8u + data_len;
    size_t off = 0;
    struct pollfd wf = { in_p[1], POLLOUT, 0 };
    if (poll(&wf, 1, 0) > 0 && (wf.revents & POLLOUT) && !(wf.revents & (POLLERR | POLLHUP))) {
        ssize_t nw = write(in_p[1], buf, total);
        if (nw > 0) off = (size_t)nw;
    }
    if (off >= total) { free(buf); buf = NULL; total = 0; off = 0; }

    int64_t handle = -1;
    pthread_mutex_lock(&cal_proc_lock);
    for (int i = 0; i < CAL_PROC_SLOTS; ++i) {
        if (!cal_procs[i].in_use) {
            uint32_t gen = cal_next_gen++;
            if (cal_next_gen == 0 || cal_next_gen > 0x007fffffu) cal_next_gen = 1;
            cal_procs[i].in_use = true;
            cal_procs[i].gen = gen;
            cal_procs[i].pid = pid;
            cal_procs[i].in_fd = in_p[1];
            cal_procs[i].out_fd = out_p[0];
            cal_procs[i].in_buf = buf;
            cal_procs[i].in_len = total;
            cal_procs[i].in_off = off;
            cal_procs[i].deadline_ns = svg_mono_ns() + CAL_WALL_MS * 1000000ULL;
            handle = ((int64_t)gen << 8) | (int64_t)i;
            break;
        }
    }
    pthread_mutex_unlock(&cal_proc_lock);
    if (handle < 0) {
        free(buf);
        close(in_p[1]);
        close(out_p[0]);
        (void)kill(pid, SIGKILL);
        int st = 0;
        while (waitpid(pid, &st, 0) < 0 && errno == EINTR) {}
    }
    return handle;
}

int64_t iso_cal_poll(int64_t handle, uint8_t *dst, size_t cap) {
    if (!dst || cap == 0) return -2;
    pthread_mutex_lock(&cal_proc_lock);
    CalProcSlot *s = cal_lookup_locked(handle);
    if (!s || s->pid <= 0) { pthread_mutex_unlock(&cal_proc_lock); return -2; }
    if (svg_mono_ns() >= s->deadline_ns) {
        cal_slot_kill_reap(s);
        pthread_mutex_unlock(&cal_proc_lock);
        return -3;
    }
    if (s->in_fd >= 0 && s->in_buf && s->in_off < s->in_len) {
        struct pollfd wf = { s->in_fd, POLLOUT, 0 };
        if (poll(&wf, 1, 0) > 0) {
            if (wf.revents & (POLLERR | POLLHUP)) {
                free(s->in_buf); s->in_buf = NULL; s->in_len = 0; s->in_off = 0;
            } else if (wf.revents & POLLOUT) {
                ssize_t nw = write(s->in_fd, s->in_buf + s->in_off, s->in_len - s->in_off);
                if (nw > 0) {
                    s->in_off += (size_t)nw;
                    if (s->in_off >= s->in_len) {
                        // Keep in_fd open as the parent-liveness pipe.
                        free(s->in_buf); s->in_buf = NULL; s->in_len = 0; s->in_off = 0;
                    }
                } else if (nw < 0 && errno != EAGAIN && errno != EWOULDBLOCK && errno != EINTR) {
                    cal_slot_kill_reap(s);
                    pthread_mutex_unlock(&cal_proc_lock);
                    return -2;
                }
            }
        }
    }
    if (s->out_fd >= 0) {
        struct pollfd rf = { s->out_fd, POLLIN, 0 };
        int prc = poll(&rf, 1, 0);
        if (prc < 0 && errno != EINTR) {
            cal_slot_kill_reap(s);
            pthread_mutex_unlock(&cal_proc_lock);
            return -2;
        }
        if (prc > 0 && (rf.revents & (POLLIN | POLLHUP | POLLERR))) {
            ssize_t nr = read(s->out_fd, dst, cap);
            if (nr > 0) {
                pthread_mutex_unlock(&cal_proc_lock);
                return (int64_t)nr;
            }
            if (nr == 0) {
                close(s->out_fd);
                s->out_fd = -1;
            } else if (errno != EAGAIN && errno != EWOULDBLOCK && errno != EINTR) {
                cal_slot_kill_reap(s);
                pthread_mutex_unlock(&cal_proc_lock);
                return -2;
            }
        }
    }
    if (s->out_fd < 0) {
        int st = 0;
        pid_t w = waitpid(s->pid, &st, WNOHANG);
        if (w == 0) { pthread_mutex_unlock(&cal_proc_lock); return 0; }
        if (w < 0 && errno == EINTR) { pthread_mutex_unlock(&cal_proc_lock); return 0; }
        if (w < 0) {
            cal_slot_kill_reap(s);
            pthread_mutex_unlock(&cal_proc_lock);
            return -2;
        }
        s->pid = 0;
        if (s->in_fd >= 0) { close(s->in_fd); s->in_fd = -1; }
        if (s->in_buf) { free(s->in_buf); s->in_buf = NULL; s->in_len = 0; s->in_off = 0; }
        int64_t res = (WIFEXITED(st) && WEXITSTATUS(st) == 0) ? -1 : -2;
        pthread_mutex_unlock(&cal_proc_lock);
        return res;
    }
    pthread_mutex_unlock(&cal_proc_lock);
    return 0;
}

void iso_cal_close(int64_t handle) {
    pthread_mutex_lock(&cal_proc_lock);
    CalProcSlot *s = cal_lookup_locked(handle);
    if (s) {
        cal_slot_kill_reap(s);
        s->in_use = false;
    }
    pthread_mutex_unlock(&cal_proc_lock);
}
