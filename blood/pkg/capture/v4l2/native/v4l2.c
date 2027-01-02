#define _GNU_SOURCE
#include <dirent.h>
#include <errno.h>
#include <fcntl.h>
#include <limits.h>
#include <poll.h>
#include <pthread.h>
#include <stdbool.h>
#include <stdint.h>
#include <stdlib.h>
#include <string.h>
#include <sys/ioctl.h>
#include <sys/mman.h>
#include <sys/stat.h>
#include <time.h>
#include <unistd.h>
#include <linux/videodev2.h>
#include "../../../frame/dmabuf/include/blood_dmabuf.h"

enum { SOURCE = -1, CONFIG = -2, OVERFLOW = -3, DISABLED = -4 };
enum { NV12 = 1, BGRA = 2, NODES = 64, SLOTS = 32, BUFFERS = 4, TICKS = 141120000 };
enum { KIND_OTHER = 0, KIND_BUILT_IN = 1, KIND_EXTERNAL = 2, KIND_VIRTUAL = 3 };
#define TYPE V4L2_BUF_TYPE_VIDEO_CAPTURE
#define MEMORY V4L2_MEMORY_MMAP

typedef struct {
    uint32_t width, height, num, den, fourcc, output;
    uint32_t max_width, max_height, step_width, step_height;
    uint32_t min_num, min_den, step_num, step_den;
    uint32_t flags, kind, id_len, name_len, model_len, mfg_len, node_len;
    char uid[256], name[64], model[128], mfg[128], node[64];
} Device;
typedef struct {
    uint64_t token, epoch;
    int64_t pts, duration;
    uint32_t width, height, discontinuity;
} Sample;
typedef struct {
    uint64_t captured, dropped;
    int64_t last;
    uint32_t stale, offline;
} Health;

static int control(int fd, unsigned long op, void *arg) {
    int rc;
    do { rc = ioctl(fd, op, arg); } while (rc < 0 && errno == EINTR);
    return rc;
}

static size_t node_path(char *dst, unsigned i) {
    size_t n = sizeof("/dev/video") - 1;
    memcpy(dst, "/dev/video", n);
    if (i >= 10) dst[n++] = (char)('0' + i/10);
    dst[n++] = (char)('0' + i%10);
    dst[n] = 0;
    return n;
}

static bool camera(int fd, struct v4l2_capability *cap) {
    struct stat st;
    if (fstat(fd, &st) || !S_ISCHR(st.st_mode)) return false;
    if (control(fd, VIDIOC_QUERYCAP, cap)) return false;
    uint32_t mask = cap->capabilities & V4L2_CAP_DEVICE_CAPS ? cap->device_caps : cap->capabilities;
    return (mask & V4L2_CAP_VIDEO_CAPTURE) && (mask & V4L2_CAP_STREAMING);
}

uint32_t blood_v4l2_permission_status(void) {
    char name[64];
    uint32_t status = 0;
    for (unsigned i = 0; i < NODES; ++i) {
        node_path(name, i);
        if (!access(name, R_OK | W_OK)) return 1;
        if (errno == EACCES || errno == EPERM) status = 2;
    }
    return status;
}

static bool is_mjpeg(uint32_t fmt) {
    return fmt == V4L2_PIX_FMT_MJPEG || fmt == V4L2_PIX_FMT_JPEG;
}

static uint32_t output(uint32_t fmt) {
    if (fmt == V4L2_PIX_FMT_NV12 || fmt == V4L2_PIX_FMT_YUYV) return NV12;
    if (fmt == V4L2_PIX_FMT_BGR24 || fmt == V4L2_PIX_FMT_RGB24 || is_mjpeg(fmt)) return BGRA;
    return 0;
}

static bool valid(struct v4l2_fract f) { return f.numerator && f.denominator; }

static size_t read_sysfs_attr(unsigned idx, const char *attr, char *dst, size_t cap) {
    char p[160];
    size_t n = sizeof("/sys/class/video4linux/video") - 1;
    memcpy(p, "/sys/class/video4linux/video", n);
    if (idx >= 10) p[n++] = (char)('0' + idx/10);
    p[n++] = (char)('0' + idx%10);
    const char *mid = "/device/../";
    size_t ml = strlen(mid), al = strlen(attr);
    if (n + ml + al + 1 > sizeof(p)) return 0;
    memcpy(p + n, mid, ml); n += ml;
    memcpy(p + n, attr, al); n += al;
    p[n] = 0;
    int fd = open(p, O_RDONLY | O_CLOEXEC | O_NONBLOCK);
    if (fd < 0) return 0;
    char buf[260];
    ssize_t got = read(fd, buf, sizeof(buf) - 1);
    close(fd);
    if (got <= 0) return 0;
    size_t start = 0, end = (size_t)got;
    while (start < end && (buf[start] == ' ' || buf[start] == '\t' || buf[start] == '\r' || buf[start] == '\n')) ++start;
    while (end > start && (buf[end - 1] == ' ' || buf[end - 1] == '\t' || buf[end - 1] == '\r' || buf[end - 1] == '\n')) --end;
    size_t len = end - start;
    if (!len || len > 256) return 0;
    if (len >= cap) len = cap - 1;
    memcpy(dst, buf + start, len);
    dst[len] = 0;
    return len;
}

static uint32_t classify_kind(unsigned idx, const char *driver, const char *bus) {
    if (strstr(driver, "loopback") || strstr(bus, "v4l2loopback")) return KIND_VIRTUAL;
    char rem[32];
    if (read_sysfs_attr(idx, "removable", rem, sizeof(rem)) > 0) {
        if (!strcmp(rem, "fixed")) return KIND_BUILT_IN;
        if (!strcmp(rem, "removable")) return KIND_EXTERNAL;
    }
    if (!strncmp(bus, "usb", 3)) return KIND_EXTERNAL;
    return KIND_OTHER;
}

/* Map each /dev/videoN to its lexicographically smallest /dev/v4l/by-id link, if any. */
static void collect_stable_ids(char stable[NODES][256]) {
    memset(stable, 0, sizeof(char) * NODES * 256);
    DIR *dir = opendir("/dev/v4l/by-id");
    if (!dir) return;
    struct dirent *ent;
    unsigned seen = 0;
    while ((ent = readdir(dir)) && seen < 1024) {
        if (ent->d_name[0] == '.') continue;
        ++seen;
        char link[300];
        size_t pre = sizeof("/dev/v4l/by-id/") - 1;
        size_t nl = strnlen(ent->d_name, 240);
        if (pre + nl >= 256) continue;
        memcpy(link, "/dev/v4l/by-id/", pre);
        memcpy(link + pre, ent->d_name, nl);
        link[pre + nl] = 0;
        char resolved[PATH_MAX];
        if (!realpath(link, resolved)) continue;
        for (unsigned i = 0; i < NODES; ++i) {
            char expected[64];
            node_path(expected, i);
            if (!strcmp(resolved, expected)) {
                if (!stable[i][0] || strcmp(link, stable[i]) < 0) {
                    memcpy(stable[i], link, pre + nl + 1);
                }
                break;
            }
        }
    }
    closedir(dir);
}

static bool resolve_device_node(const uint8_t *uid, size_t len, char out[64]) {
    if (!uid || !len || len >= 256) return false;
    for (unsigned i = 0; i < NODES; ++i) {
        if (node_path(out, i) == len && !memcmp(out, uid, len)) return true;
    }
    const char *pre = "/dev/v4l/by-id/";
    size_t pl = strlen(pre);
    if (len <= pl || memcmp(uid, pre, pl)) return false;
    for (size_t i = pl; i < len; ++i) {
        if (uid[i] == '/' || uid[i] == 0) return false;
    }
    char link[256];
    memcpy(link, uid, len);
    link[len] = 0;
    char resolved[PATH_MAX];
    if (!realpath(link, resolved)) return false;
    for (unsigned i = 0; i < NODES; ++i) {
        if (node_path(out, i) == strlen(resolved) && !strcmp(out, resolved)) return true;
    }
    return false;
}

static int intervals(int fd, Device d, struct v4l2_fract fallback, bool has_fallback, Device *rows, size_t cap, int n) {
    if (!d.width || !d.height) return n;
    struct v4l2_frmivalenum f = { .pixel_format = d.fourcc, .width = d.width, .height = d.height };
    for (f.index = 0; f.index < 1024; ++f.index) {
        bool found = control(fd, VIDIOC_ENUM_FRAMEINTERVALS, &f) == 0;
        if (!found && f.index) break;
        bool discrete = found && f.type == V4L2_FRMIVAL_TYPE_DISCRETE;
        struct v4l2_fract fast = found ? (discrete ? f.discrete : f.stepwise.min) : fallback;
        struct v4l2_fract slow = found && !discrete ? f.stepwise.max : fast;
        if (!valid(fast)) fast = fallback;
        if (!valid(slow)) slow = fast;
        d.num = fast.denominator;
        d.den = fast.numerator;
        d.min_num = slow.denominator;
        d.min_den = slow.numerator;
        d.step_num = 0;
        d.step_den = 0;
        /* Bit 1 marks unknown interval (e.g. v4l2loopback); bit 2 marks range. */
        d.flags &= ~6u;
        if (!found && !has_fallback) d.flags |= 2u;
        else if (found && !discrete) d.flags |= 4u;
        if (found && f.type == V4L2_FRMIVAL_TYPE_STEPWISE) {
            d.step_num = f.stepwise.step.numerator;
            d.step_den = f.stepwise.step.denominator;
        }
        if ((size_t)n >= cap || !rows) return OVERFLOW;
        rows[n++] = d;
        if (!discrete) break;
    }
    return n;
}

static int modes(int fd, Device d, Device *rows, size_t cap, int n) {
    struct v4l2_streamparm p = { .type = TYPE };
    struct v4l2_fract fallback = { 1, 30 };
    bool has_fallback = !control(fd, VIDIOC_G_PARM, &p) && valid(p.parm.capture.timeperframe);
    if (has_fallback) fallback = p.parm.capture.timeperframe;
    struct v4l2_fmtdesc fmt = { .type = TYPE };
    for (; fmt.index < 256 && !control(fd, VIDIOC_ENUM_FMT, &fmt); ++fmt.index) {
        d.fourcc = fmt.pixelformat;
        d.output = output(d.fourcc);
        if (!d.output) continue;
        struct v4l2_frmsizeenum sz = { .pixel_format = d.fourcc };
        for (; sz.index < 4096; ++sz.index) {
            bool found = control(fd, VIDIOC_ENUM_FRAMESIZES, &sz) == 0;
            d.step_width = d.step_height = 0;
            if (!found) {
                if (sz.index) break;
                struct v4l2_format current = { .type = TYPE };
                if (control(fd, VIDIOC_G_FMT, &current)) break;
                d.width = d.max_width = current.fmt.pix.width;
                d.height = d.max_height = current.fmt.pix.height;
            } else if (sz.type == V4L2_FRMSIZE_TYPE_DISCRETE) {
                d.width = d.max_width = sz.discrete.width;
                d.height = d.max_height = sz.discrete.height;
            } else {
                d.width = sz.stepwise.min_width;
                d.height = sz.stepwise.min_height;
                d.max_width = sz.stepwise.max_width;
                d.max_height = sz.stepwise.max_height;
                d.step_width = sz.stepwise.step_width;
                d.step_height = sz.stepwise.step_height;
            }
            n = intervals(fd, d, fallback, has_fallback, rows, cap, n);
            if (n < 0) return n;
            if (!found || sz.type != V4L2_FRMSIZE_TYPE_DISCRETE) break;
        }
    }
    return n;
}

int32_t blood_v4l2_list_devices(Device *rows, size_t cap) {
    char stable[NODES][256];
    collect_stable_ids(stable);
    int n = 0;
    for (unsigned i = 0; i < NODES; ++i) {
        char devnode[64];
        size_t nl = node_path(devnode, i);
        int fd = open(devnode, O_RDONLY | O_NONBLOCK | O_CLOEXEC | O_NOFOLLOW);
        if (fd < 0) continue;
        struct v4l2_capability info = {0};
        if (camera(fd, &info)) {
            Device d = { .flags = n == 0 ? 1u : 0u };
            d.node_len = (uint32_t)(nl < sizeof(d.node) ? nl : sizeof(d.node));
            memcpy(d.node, devnode, d.node_len);
            if (stable[i][0]) {
                d.id_len = (uint32_t)strnlen(stable[i], sizeof(d.uid));
                memcpy(d.uid, stable[i], d.id_len);
            } else {
                d.id_len = (uint32_t)nl;
                memcpy(d.uid, devnode, nl);
            }
            d.name_len = (uint32_t)strnlen((const char *)info.card, sizeof(info.card));
            memcpy(d.name, info.card, d.name_len);
            char driver[20] = {0}, bus[36] = {0};
            memcpy(driver, info.driver, sizeof(info.driver));
            memcpy(bus, info.bus_info, sizeof(info.bus_info));
            d.kind = classify_kind(i, driver, bus);
            /* Leave model empty when sysfs product is absent so a generic kernel
             * driver name like "uvcvideo" cannot cross-match an unrelated camera. */
            d.model_len = (uint32_t)read_sysfs_attr(i, "product", d.model, sizeof(d.model));
            d.mfg_len = (uint32_t)read_sysfs_attr(i, "manufacturer", d.mfg, sizeof(d.mfg));
            n = modes(fd, d, rows, cap, n);
        }
        close(fd);
        if (n < 0) break;
    }
    return n;
}

/* YUYV carries one U/V pair per two pixels on each row. Average vertically
 * with round-to-nearest, preserving luma and ignoring driver row padding. */
static void yuyv(const uint8_t *src, uint32_t stride, uint8_t *dst, uint32_t w, uint32_t h) {
    uint8_t *uv = dst + (size_t)w*h;
    for (uint32_t y = 0; y < h; y += 2) {
        const uint8_t *a = src + (size_t)y*stride, *b = a + stride;
        for (uint32_t x = 0; x < w; ++x) {
            dst[x] = a[2*x];
            dst[w+x] = b[2*x];
            uv[x] = (uint8_t)((a[2*x+1] + b[2*x+1] + 1) / 2);
        }
        dst += 2*w;
        uv += w;
    }
}

static void bgra(const uint8_t *src, uint32_t stride, uint8_t *dst, uint32_t w, uint32_t h, bool rgb) {
    for (uint32_t y = 0; y < h; ++y) {
        const uint8_t *p = src + (size_t)y*stride;
        for (uint32_t x = 0; x < w; ++x, p += 3, dst += 4) {
            dst[0] = p[rgb ? 2 : 0];
            dst[1] = p[1];
            dst[2] = p[rgb ? 0 : 2];
            dst[3] = 255;
        }
    }
}

bool blood_v4l2_conversion_test(void) {
    const uint8_t packed[] = { 1, 100, 2, 200, 7, 7, 3, 103, 4, 203, 9, 9 };
    const uint8_t expected[] = { 1, 2, 3, 4, 102, 202 };
    uint8_t dst[6] = {0};
    yuyv(packed, 6, dst, 2, 2);
    if (memcmp(dst, expected, sizeof(dst))) return false;
    bgra(packed, 6, dst, 1, 1, true);
    return dst[0] == 2 && dst[1] == 100 && dst[2] == 1 && dst[3] == 255;
}

typedef struct {
    uint8_t *addr;
    size_t len;
    int exported;
    bool held;
} Buffer;
typedef struct {
    uint64_t token;
    int held_index; /* -1 after a CPU copy */
} Lease;
typedef struct {
    int fd;
    uint32_t width, height, fmt, stride, count, limit, last_sequence;
    uint64_t epoch, cut_gen;
    int64_t duration, last_dq_pts;
    uint16_t bank;
    bool allocated, imported, streaming, paused, gap, seen, notified;
    Buffer buffers[BUFFERS];
    Lease leases[BUFFERS];
    uint8_t *converted;
    Health health;
} Camera;
typedef struct { Camera *camera; uint32_t generation, serial; } Slot;
static Slot slots[SLOTS];
static pthread_mutex_t lock = PTHREAD_MUTEX_INITIALIZER;

static Camera *lookup(uint64_t key) {
    uint32_t i = (uint32_t)key;
    return i < SLOTS && slots[i].generation == key >> 32 ? slots[i].camera : NULL;
}

static int64_t now(void) {
    struct timespec ts;
    if (clock_gettime(CLOCK_MONOTONIC, &ts)) return 0;
    return ts.tv_sec * (int64_t)TICKS + ts.tv_nsec * (int64_t)TICKS / 1000000000;
}

static bool queue(Camera *c, unsigned i) {
    struct v4l2_buffer b = { .type = TYPE, .memory = MEMORY, .index = i };
    if (!control(c->fd, VIDIOC_QBUF, &b)) return true;
    c->health.offline = 1;
    return false;
}

static bool start(Camera *c) {
    if (c->streaming || c->paused) return true;
    unsigned queued = 0;
    for (unsigned i = 0; i < c->count; ++i) {
        if (c->buffers[i].held) continue;
        if (!queue(c, i)) return false;
        ++queued;
    }
    if (!queued) return true;
    enum v4l2_buf_type type = TYPE;
    if (control(c->fd, VIDIOC_STREAMON, &type)) {
        c->health.offline = 1;
        return false;
    }
    c->streaming = true;
    return true;
}

static void stop(Camera *c) {
    enum v4l2_buf_type type = TYPE;
    if (c->streaming && control(c->fd, VIDIOC_STREAMOFF, &type)) c->health.offline = 1;
    c->streaming = false;
    c->seen = false;
    c->gap = true;
}

static void dispose(Camera *c) {
    stop(c);
    if (c->allocated) blood_dmabuf_free_bank(c->bank);
    if (c->imported) blood_dmabuf_free_bank(c->bank + 1);
    for (unsigned i = 0; i < c->count; ++i) {
        Buffer *b = &c->buffers[i];
        if (b->addr) munmap(b->addr, b->len);
        if (b->exported >= 0) close(b->exported);
    }
    if (c->count) {
        struct v4l2_requestbuffers req = { .type = TYPE, .memory = MEMORY };
        control(c->fd, VIDIOC_REQBUFS, &req);
    }
    if (c->fd >= 0) close(c->fd);
    free(c->converted);
    free(c);
}

static bool apply_format(Camera *c, uint32_t w, uint32_t h, uint32_t want_fourcc, uint32_t out,
                         bool allow_mjpeg, uint32_t num, uint32_t den) {
    uint32_t candidates[6];
    unsigned ncand = 0;
    if (want_fourcc) {
        if (!allow_mjpeg && is_mjpeg(want_fourcc)) return false;
        candidates[ncand++] = want_fourcc;
    } else {
        const uint32_t all[] = { V4L2_PIX_FMT_YUYV, V4L2_PIX_FMT_NV12,
                                 V4L2_PIX_FMT_BGR24, V4L2_PIX_FMT_RGB24,
                                 V4L2_PIX_FMT_MJPEG, V4L2_PIX_FMT_JPEG };
        for (unsigned i = 0; i < 6; ++i) {
            if (!allow_mjpeg && is_mjpeg(all[i])) continue;
            if (!out || output(all[i]) == out) candidates[ncand++] = all[i];
        }
    }
    for (unsigned i = 0; i < ncand; ++i) {
        struct v4l2_format f = { .type = TYPE, .fmt.pix = { .width = w, .height = h,
                                  .pixelformat = candidates[i], .field = V4L2_FIELD_ANY } };
        struct v4l2_pix_format *p = &f.fmt.pix;
        if (control(c->fd, VIDIOC_S_FMT, &f)) continue;
        uint32_t got_out = output(p->pixelformat);
        if (!got_out || !p->width || !p->height || p->width > 16384 || p->height > 16384) continue;
        if (!allow_mjpeg && is_mjpeg(p->pixelformat)) continue;
        if (want_fourcc == 0 && (p->width != w || p->height != h || (out && got_out != out))) continue;
        /* Both NV12 and YUYV publish into an NV12 dmabuf bank, requiring even width and height. */
        if ((p->pixelformat == V4L2_PIX_FMT_NV12 || p->pixelformat == V4L2_PIX_FMT_YUYV) &&
            ((p->width | p->height) & 1)) continue;
        c->fmt = p->pixelformat;
        c->width = p->width;
        c->height = p->height;
        if (is_mjpeg(c->fmt)) {
            c->stride = 0;
        } else {
            uint32_t row = c->width * (got_out == BGRA ? 3 : c->fmt == V4L2_PIX_FMT_YUYV ? 2 : 1);
            c->stride = p->bytesperline ? p->bytesperline : row;
            if (c->stride < row || (uint64_t)c->stride * c->height > UINT32_MAX) return false;
            if (c->fmt != V4L2_PIX_FMT_NV12) {
                size_t pixels = (size_t)c->width * c->height;
                c->converted = malloc(got_out == BGRA ? pixels * 4 : pixels * 3 / 2);
                if (!c->converted) return false;
            }
        }
        struct v4l2_streamparm rate = { .type = TYPE };
        rate.parm.capture.timeperframe = (struct v4l2_fract){ den, num };
        if (!control(c->fd, VIDIOC_S_PARM, &rate) || !control(c->fd, VIDIOC_G_PARM, &rate)) {
            struct v4l2_fract t = rate.parm.capture.timeperframe;
            if (valid(t)) { den = t.numerator; num = t.denominator; }
        }
        c->duration = ((int64_t)TICKS * den + num/2) / num;
        return c->duration > 0;
    }
    return false;
}

static bool allocate(Camera *c, uint16_t capacity) {
    struct v4l2_requestbuffers req = { .count = BUFFERS, .type = TYPE, .memory = MEMORY };
    if (control(c->fd, VIDIOC_REQBUFS, &req) || !req.count) return false;
    c->count = req.count < BUFFERS ? req.count : BUFFERS;
    c->limit = capacity < c->count ? capacity : c->count;
    for (unsigned i = 0; i < c->count; ++i) {
        struct v4l2_buffer q = { .type = TYPE, .memory = MEMORY, .index = i };
        if (control(c->fd, VIDIOC_QUERYBUF, &q) || !q.length) return false;
        void *addr = mmap(NULL, q.length, PROT_READ | PROT_WRITE, MAP_SHARED, c->fd, q.m.offset);
        if (addr == MAP_FAILED) return false;
        c->buffers[i].addr = addr;
        c->buffers[i].len = q.length;
        if (c->fmt == V4L2_PIX_FMT_NV12) {
            struct v4l2_exportbuffer exp = { .type = TYPE, .index = i, .flags = O_CLOEXEC | O_RDWR };
            if (!control(c->fd, VIDIOC_EXPBUF, &exp)) c->buffers[i].exported = exp.fd;
        }
    }
    return start(c);
}

static int32_t open_impl(const uint8_t *uid, size_t len, uint32_t w, uint32_t h, uint32_t num,
                         uint32_t den, uint32_t want_fourcc, uint32_t out, bool allow_mjpeg,
                         uint16_t capacity, uint64_t epoch, uint32_t *out_fourcc,
                         uint32_t *out_buf_len, uint64_t *key) {
    if (!uid || !key || !w || !h || w > 16384 || h > 16384 || !num || !den || !capacity ||
        capacity > 64 || (out != 0 && out != NV12 && out != BGRA)) return CONFIG;
    if (want_fourcc == 0 && out == NV12 && ((w | h) & 1)) return CONFIG;
    char name[64];
    if (!resolve_device_node(uid, len, name)) return SOURCE;
    Camera *c = calloc(1, sizeof(*c));
    if (!c) return OVERFLOW;
    for (unsigned i = 0; i < BUFFERS; ++i) c->buffers[i].exported = -1;
    c->epoch = epoch;
    c->fd = open(name, O_RDWR | O_NONBLOCK | O_CLOEXEC | O_NOFOLLOW);
    int rc = c->fd < 0 && (errno == EACCES || errno == EPERM) ? DISABLED : SOURCE;
    struct v4l2_capability cap = {0};
    if (c->fd < 0 || !camera(c->fd, &cap)) goto fail;
    rc = CONFIG;
    if (!apply_format(c, w, h, want_fourcc, out, allow_mjpeg, num, den)) goto fail;
    rc = DISABLED;
    if (!allocate(c, capacity)) goto fail;
    size_t max_len = 0;
    for (unsigned i = 0; i < c->count; ++i) {
        if (c->buffers[i].len > max_len) max_len = c->buffers[i].len;
    }
    pthread_mutex_lock(&lock);
    for (unsigned i = 0; i < SLOTS; ++i) {
        Slot *s = &slots[i];
        if (s->camera || s->generation == UINT32_MAX || s->serial == UINT32_MAX) continue;
        c->bank = (uint16_t)(0xd400 + 2*i);
        s->camera = c;
        if (out_fourcc) *out_fourcc = c->fmt;
        if (out_buf_len) *out_buf_len = max_len > UINT32_MAX ? UINT32_MAX : (uint32_t)max_len;
        *key = (uint64_t)++s->generation << 32 | i;
        pthread_mutex_unlock(&lock);
        return 0;
    }
    pthread_mutex_unlock(&lock);
    rc = OVERFLOW;
fail:
    dispose(c);
    return rc;
}

int32_t blood_v4l2_open_mode(const uint8_t *uid, size_t len, uint32_t w, uint32_t h, uint32_t num,
                             uint32_t den, uint32_t want_fourcc, uint32_t out, uint16_t capacity,
                             uint64_t epoch, uint32_t *out_fourcc, uint32_t *out_buf_len, uint64_t *key) {
    if (!out_fourcc || !out_buf_len) return CONFIG;
    return open_impl(uid, len, w, h, num, den, want_fourcc, out, true, capacity, epoch,
                     out_fourcc, out_buf_len, key);
}

int32_t blood_v4l2_open(const uint8_t *uid, size_t len, uint32_t w, uint32_t h, uint32_t num,
                        uint32_t den, uint32_t out, uint16_t capacity, uint64_t epoch, uint64_t *key) {
    /* Legacy open never selects MJPEG because blood_v4l2_poll only returns uncompressed frames. */
    return open_impl(uid, len, w, h, num, den, 0, out, false, capacity, epoch, NULL, NULL, key);
}

/* Imported buffers stay dequeued until release. Use a distinct bank for
 * copies so a failed export or import can fall back on any individual frame. */
static bool publish(Camera *c, unsigned index, unsigned slot, uint32_t serial) {
    Buffer *b = &c->buffers[index];
    Lease *l = &c->leases[slot];
    uint64_t bits = (uint64_t)slot << 32 | serial;
    uint32_t w = c->width, h = c->height, stride = c->stride;
    if (b->exported >= 0) {
        BloodDmaImport image = { .width = w, .height = h, .fourcc = BLOOD_DRM_NV12, .count = 2,
            .sync_fd = -1, .planes = { { .fd = b->exported, .stride = stride },
                                      { .fd = b->exported, .stride = stride, .offset = stride*h } } };
        uint64_t token = (uint64_t)(c->bank + 1) << 48 | bits;
        if (!blood_dmabuf_import_dmabuf(token, &image)) {
            c->imported = b->held = true;
            *l = (Lease){ token, (int)index };
            return true;
        }
    }
    bool color = output(c->fmt) == BGRA;
    if (!c->allocated) {
        if (blood_dmabuf_alloc_bank(c->bank, c->limit, w, h,
                                    color ? BLOOD_DRM_AR24 : BLOOD_DRM_NV12)) return false;
        c->allocated = true;
    }
    uint64_t token = (uint64_t)c->bank << 48 | bits;
    if (blood_dmabuf_activate(token)) return false;
    const uint8_t *src = b->addr;
    if (c->fmt == V4L2_PIX_FMT_YUYV) {
        yuyv(src, stride, c->converted, w, h);
        src = c->converted;
        stride = w;
    } else if (color) {
        bgra(src, stride, c->converted, w, h, c->fmt == V4L2_PIX_FMT_RGB24);
        src = c->converted;
        stride = 4*w;
    }
    size_t y = (size_t)stride*h;
    if (blood_dmabuf_write_plane(token, 0, src, y, stride) ||
        (!color && blood_dmabuf_write_plane(token, 1, src+y, y/2, stride))) {
        blood_dmabuf_deactivate(token);
        return false;
    }
    *l = (Lease){ token, -1 };
    return true;
}

static int disconnected(Camera *c) {
    if (c->notified) return 0;
    c->health.offline = 1;
    c->notified = true;
    return 2;
}

static int64_t buffer_pts(Camera *c, const struct v4l2_buffer *q) {
    int64_t pts = now();
    if ((q->flags & V4L2_BUF_FLAG_TIMESTAMP_MASK) == V4L2_BUF_FLAG_TIMESTAMP_MONOTONIC &&
        q->timestamp.tv_sec > 0 && q->timestamp.tv_sec < INT64_MAX/TICKS &&
        q->timestamp.tv_usec >= 0 && q->timestamp.tv_usec < 1000000)
        pts = q->timestamp.tv_sec*(int64_t)TICKS + q->timestamp.tv_usec*(int64_t)TICKS/1000000;
    if (pts <= c->health.last) { pts = c->health.last + 1; c->gap = true; }
    return pts;
}

static int next(Camera *c, Slot *s, Sample *out) {
    if (c->health.offline) return disconnected(c);
    if (c->paused || !c->streaming || is_mjpeg(c->fmt)) return 0;
    unsigned i = 0;
    while (i < c->limit && c->leases[i].token) ++i;
    if (i == c->limit) return 0;
    if (s->serial == UINT32_MAX) return OVERFLOW;
    struct v4l2_buffer q = { .type = TYPE, .memory = MEMORY };
    if (control(c->fd, VIDIOC_DQBUF, &q)) {
        if (errno == EAGAIN) return 0;
        if (errno == EIO) { c->health.dropped++; c->gap = true; return 0; }
        return disconnected(c);
    }
    if (q.index >= c->count || c->buffers[q.index].held) return disconnected(c);
    Buffer *b = &c->buffers[q.index];
    if (c->seen && q.sequence != c->last_sequence + 1) {
        uint32_t missed = q.sequence - c->last_sequence - 1;
        if (missed < INT32_MAX) c->health.dropped += missed;
        c->gap = true;
    }
    c->seen = true;
    c->last_sequence = q.sequence;
    size_t required = (size_t)c->stride * c->height;
    if (c->fmt == V4L2_PIX_FMT_NV12) required += required/2;
    bool bad = (q.flags & V4L2_BUF_FLAG_ERROR) || q.bytesused < required || q.bytesused > b->len;
    bool ok = !bad && publish(c, q.index, i, ++s->serial);
    if (!b->held) queue(c, q.index);
    if (!ok) {
        c->health.dropped++;
        c->gap = true;
        return bad ? 0 : OVERFLOW;
    }
    int64_t pts = buffer_pts(c, &q);
    *out = (Sample){ c->leases[i].token, c->epoch, pts, c->duration, c->width, c->height, c->gap };
    c->health.captured++;
    c->health.last = pts;
    c->gap = false;
    return 1;
}

int32_t blood_v4l2_poll(uint64_t key, Sample *out) {
    pthread_mutex_lock(&lock);
    Camera *c = lookup(key);
    int rc = c && out ? next(c, &slots[(uint32_t)key], out) : SOURCE;
    pthread_mutex_unlock(&lock);
    return rc;
}

int32_t blood_v4l2_poll_mjpeg(uint64_t key, Sample *out, uint8_t *buf, size_t cap, size_t *out_len) {
    pthread_mutex_lock(&lock);
    Camera *c = lookup(key);
    int rc = SOURCE;
    if (c && out && buf && out_len) {
        *out_len = 0;
        if (c->health.offline) rc = disconnected(c);
        else if (c->paused || !c->streaming || !is_mjpeg(c->fmt)) rc = 0;
        else {
            unsigned i = 0;
            while (i < c->limit && c->leases[i].token) ++i;
            if (i == c->limit) { rc = 0; }
            else {
                struct v4l2_buffer q = { .type = TYPE, .memory = MEMORY };
                if (control(c->fd, VIDIOC_DQBUF, &q)) {
                    if (errno == EAGAIN) rc = 0;
                    else if (errno == EIO) { c->health.dropped++; c->gap = true; rc = 0; }
                    else rc = disconnected(c);
                } else if (q.index >= c->count || c->buffers[q.index].held) {
                    rc = disconnected(c);
                } else {
                    Buffer *b = &c->buffers[q.index];
                    if (c->seen && q.sequence != c->last_sequence + 1) {
                        uint32_t missed = q.sequence - c->last_sequence - 1;
                        if (missed < INT32_MAX) c->health.dropped += missed;
                        c->gap = true;
                    }
                    c->seen = true;
                    c->last_sequence = q.sequence;
                    bool bad = (q.flags & V4L2_BUF_FLAG_ERROR) || !q.bytesused || q.bytesused > b->len || q.bytesused > cap;
                    if (!bad) {
                        memcpy(buf, b->addr, q.bytesused);
                        *out_len = q.bytesused;
                        int64_t pts = buffer_pts(c, &q);
                        if (pts <= c->last_dq_pts) { pts = c->last_dq_pts + 1; c->gap = true; }
                        c->last_dq_pts = pts;
                        /* Carry cut_gen in Sample.token so async decoders can fence against cuts. */
                        *out = (Sample){ c->cut_gen, c->epoch, pts, c->duration, c->width, c->height, c->gap };
                        rc = 3;
                    } else {
                        c->health.dropped++;
                        c->gap = true;
                        rc = 0;
                    }
                    queue(c, q.index);
                }
            }
        }
    }
    pthread_mutex_unlock(&lock);
    return rc;
}

int32_t blood_v4l2_publish_bgra(uint64_t key, const uint8_t *pixels, size_t len, uint32_t w, uint32_t h,
                                int64_t pts, int64_t duration, uint32_t disc, uint64_t expected_gen, Sample *out) {
    pthread_mutex_lock(&lock);
    Camera *c = lookup(key);
    int rc = SOURCE;
    if (c && pixels && out) {
        Slot *s = &slots[(uint32_t)key];
        unsigned i = 0;
        while (i < c->limit && c->leases[i].token) ++i;
        if (!is_mjpeg(c->fmt) || !w || !h || w > 16384 || h > 16384 ||
            (uint64_t)w * h > 67108864 || w != c->width || h != c->height ||
            len < (size_t)w * h * 4) {
            rc = CONFIG;
        } else if (c->paused || c->health.offline || c->cut_gen != expected_gen ||
                   (c->health.last > 0 && pts <= c->health.last)) {
            rc = 0;
        } else if (i == c->limit || s->serial == UINT32_MAX) {
            rc = OVERFLOW;
        } else {
            if (!c->allocated) {
                if (blood_dmabuf_alloc_bank(c->bank, c->limit, w, h, BLOOD_DRM_AR24)) {
                    pthread_mutex_unlock(&lock);
                    return OVERFLOW;
                }
                c->allocated = true;
            }
            uint64_t token = (uint64_t)c->bank << 48 | (uint64_t)i << 32 | ++s->serial;
            if (blood_dmabuf_activate(token)) {
                rc = OVERFLOW;
            } else if (blood_dmabuf_write_plane(token, 0, pixels, (size_t)w * h * 4, w * 4)) {
                blood_dmabuf_deactivate(token);
                rc = OVERFLOW;
            } else {
                c->leases[i] = (Lease){ token, -1 };
                *out = (Sample){ token, c->epoch, pts, duration, w, h, disc };
                c->health.captured++;
                c->health.last = pts;
                c->gap = false;
                rc = 1;
            }
        }
    }
    pthread_mutex_unlock(&lock);
    return rc;
}

int32_t blood_v4l2_note_drop(uint64_t key) {
    pthread_mutex_lock(&lock);
    Camera *c = lookup(key);
    if (!c) { pthread_mutex_unlock(&lock); return SOURCE; }
    c->health.dropped++;
    c->gap = true;
    pthread_mutex_unlock(&lock);
    return 0;
}

int32_t blood_v4l2_release(uint64_t key, uint64_t token) {
    pthread_mutex_lock(&lock);
    Camera *c = lookup(key);
    int rc = c ? CONFIG : SOURCE;
    unsigned i = (uint16_t)(token >> 32);
    if (c && token && i < c->limit && c->leases[i].token == token) {
        int index = c->leases[i].held_index;
        if (index >= 0) {
            blood_dmabuf_unbind(token);
            c->buffers[index].held = false;
            if (!c->health.offline && !c->paused) {
                if (c->streaming) queue(c, (unsigned)index);
                else start(c);
            }
        } else blood_dmabuf_deactivate(token);
        c->leases[i].token = 0;
        rc = 0;
    }
    pthread_mutex_unlock(&lock);
    return rc;
}

int32_t blood_v4l2_health(uint64_t key, Health *out) {
    pthread_mutex_lock(&lock);
    Camera *c = lookup(key);
    int rc = c && out ? 0 : SOURCE;
    if (!rc) {
        struct pollfd p = { .fd = c->fd, .events = POLLIN };
        struct v4l2_capability cap = {0};
        if ((poll(&p, 1, 0) > 0 && (p.revents & (POLLHUP | POLLNVAL))) ||
            (control(c->fd, VIDIOC_QUERYCAP, &cap) && (errno == ENODEV || errno == ENXIO)))
            c->health.offline = 1;
        *out = c->health;
        int64_t age = now() - out->last;
        if (out->last && age > 0) {
            int64_t ms = age / (TICKS/1000);
            out->stale = ms > UINT32_MAX ? UINT32_MAX : (uint32_t)ms;
        }
    }
    pthread_mutex_unlock(&lock);
    return rc;
}

/* STREAMOFF discards queued pre-cut frames. Held DMA-BUF leases never
 * reenter the driver queue until released, even across a pause or cut. */
static int change(uint64_t key, uint64_t value, bool pause) {
    pthread_mutex_lock(&lock);
    Camera *c = lookup(key);
    int rc = SOURCE;
    if (c) {
        if (pause ? c->paused != (value != 0) : c->epoch != value) {
            stop(c);
            if (pause) c->paused = value != 0;
            else c->epoch = value;
            ++c->cut_gen;
            if (!c->health.offline) start(c);
        }
        rc = c->health.offline ? DISABLED : 0;
    }
    pthread_mutex_unlock(&lock);
    return rc;
}

int32_t blood_v4l2_set_epoch(uint64_t key, uint64_t epoch) { return change(key, epoch, false); }
int32_t blood_v4l2_set_paused(uint64_t key, uint32_t paused) { return change(key, paused, true); }

void blood_v4l2_close(uint64_t key) {
    pthread_mutex_lock(&lock);
    Camera *c = lookup(key);
    if (c) {
        slots[(uint32_t)key].camera = NULL;
        dispose(c);
    }
    pthread_mutex_unlock(&lock);
}
