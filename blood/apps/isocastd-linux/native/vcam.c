#define _GNU_SOURCE
#include "../../../pkg/frame/dmabuf/include/blood_dmabuf.h"
#include <dirent.h>
#include <errno.h>
#include <fcntl.h>
#include <limits.h>
#include <linux/videodev2.h>
#include <pthread.h>
#include <stdbool.h>
#include <stddef.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/file.h>
#include <sys/ioctl.h>
#include <sys/mman.h>
#include <time.h>
#include <unistd.h>

// Single-planar YUYV virtual camera output to a user-supplied v4l2loopback node.
// Matches crates/isocast-platform-linux/src/camera/output.rs discovery, ioctl
// negotiation, BT.601 studio-range packing, and actionable error messages.
enum {
    VCAM_BANK = 19804,
    VCAM_MAX_BUFFER = 64 * 1024 * 1024,
    VCAM_LAT_RING = 256,
};

static const char VCAM_LABEL[] = "Isocast Camera";
static const char VCAM_DRIVER[] = "v4l2 loopback";
static const char VCAM_SETUP[] =
    "No v4l2loopback camera device. Install v4l2loopback for your kernel "
    "(Debian/Ubuntu: v4l2loopback-dkms and matching kernel headers), then run: "
    "sudo modprobe v4l2loopback exclusive_caps=1 card_label=\"Isocast Camera\"";

static pthread_mutex_t vcam_lock = PTHREAD_MUTEX_INITIALIZER;
static struct {
    bool running;
    bool stream_on;
    int fd;
    int memfd;
    uint8_t *bgra;
    size_t bgra_size;
    uint8_t *yuyv;
    size_t yuyv_size;
    uint32_t width;
    uint32_t height;
    uint32_t fps;
    uint32_t stride;
    uint64_t generation;
    uint64_t frames_sent;
    uint64_t frames_dropped;
    uint64_t lats[VCAM_LAT_RING];
    uint32_t lat_n;
    uint32_t lat_pos;
    char destination[256];
    char last_error[256];
} vcam = { .fd = -1, .memfd = -1 };

static uint64_t vcam_now_us(void) {
    struct timespec ts;
    if (clock_gettime(CLOCK_MONOTONIC, &ts) != 0) return 0;
    return (uint64_t)ts.tv_sec * 1000000u + (uint64_t)ts.tv_nsec / 1000u;
}

static int xioctl(int fd, unsigned long req, void *arg) {
    int rc;
    do { rc = ioctl(fd, req, arg); } while (rc < 0 && errno == EINTR);
    return rc;
}

static bool json_u64(const char *s, size_t n, const char *key, uint64_t *out) {
    char pat[64];
    int pl = snprintf(pat, sizeof pat, "\"%s\"", key);
    if (pl <= 0 || (size_t)pl >= sizeof pat) return false;
    const char *p = s, *end = s + n;
    while (p + pl < end) {
        const char *hit = memmem(p, (size_t)(end - p), pat, (size_t)pl);
        if (!hit) return false;
        const char *q = hit + pl;
        while (q < end && (*q == ' ' || *q == '\t')) ++q;
        if (q < end && *q == ':') {
            ++q;
            while (q < end && (*q == ' ' || *q == '\t')) ++q;
            if (q < end && *q >= '0' && *q <= '9') {
                uint64_t v = 0;
                while (q < end && *q >= '0' && *q <= '9') {
                    if (v > (UINT64_MAX - 9u) / 10u) return false;
                    v = v * 10u + (uint64_t)(*q - '0');
                    ++q;
                }
                *out = v;
                return true;
            }
        }
        p = hit + 1;
    }
    return false;
}

static size_t json_escape(const char *src, char *dst, size_t cap) {
    size_t j = 0;
    for (size_t i = 0; src && src[i] && j + 2 < cap; ++i) {
        unsigned char c = (unsigned char)src[i];
        if (c == '"' || c == '\\') {
            dst[j++] = '\\';
            dst[j++] = (char)c;
        } else if (c >= 0x20 && c < 0x7f) {
            dst[j++] = (char)c;
        }
    }
    dst[j] = '\0';
    return j;
}

static int find_loopback_device(char *dev_out, size_t dev_cap, char *reason, size_t reason_cap) {
    DIR *dir = opendir("/dev");
    if (!dir) {
        snprintf(reason, reason_cap, "%s", VCAM_SETUP);
        return 0;
    }
    char single_dev[64] = {0}, named_dev[64] = {0};
    unsigned total = 0, named = 0;
    struct dirent *e;
    while ((e = readdir(dir))) {
        const char *n = e->d_name;
        if (strncmp(n, "video", 5) != 0 || !n[5] || strspn(n + 5, "0123456789") != strlen(n + 5)) continue;
        if (strlen(n) > 32) continue;
        char base[128], path[160];
        snprintf(base, sizeof base, "/sys/class/video4linux/%s", n);
        snprintf(path, sizeof path, "%s/max_openers", base);
        if (access(path, F_OK) != 0) continue;
        snprintf(path, sizeof path, "%s/format", base);
        if (access(path, F_OK) != 0) continue;
        total++;
        if (total == 1) snprintf(single_dev, sizeof single_dev, "/dev/%s", n);
        snprintf(path, sizeof path, "%s/name", base);
        FILE *f = fopen(path, "r");
        if (f) {
            char name[128];
            if (fgets(name, sizeof name, f)) {
                name[strcspn(name, "\r\n")] = '\0';
                if (strcmp(name, VCAM_LABEL) == 0) {
                    named++;
                    if (named == 1) snprintf(named_dev, sizeof named_dev, "/dev/%s", n);
                }
            }
            fclose(f);
        }
    }
    closedir(dir);

    const char *chosen = NULL;
    if (named == 1) chosen = named_dev;
    else if (named > 1 || (named == 0 && total > 1)) {
        snprintf(reason, reason_cap,
            "Multiple v4l2loopback cameras; give exactly one the card label '%s' so Isocast never feeds the wrong device",
            VCAM_LABEL);
        return 3;
    } else if (total == 1) {
        chosen = single_dev;
    } else {
        snprintf(reason, reason_cap, "%s", VCAM_SETUP);
        return 0;
    }

    if (access(chosen, R_OK | W_OK) != 0) {
        snprintf(reason, reason_cap,
            "Cannot access %s: %s. Give your user read/write access (usually the video group, then log in again); do not run Isocast as root",
            chosen, strerror(errno));
        return 2;
    }
    snprintf(dev_out, dev_cap, "%s", chosen);
    return 1;
}

static void vcam_stop_locked(void) {
    if (vcam.fd >= 0) {
        if (vcam.stream_on) {
            int type = V4L2_BUF_TYPE_VIDEO_OUTPUT;
            (void)xioctl(vcam.fd, VIDIOC_STREAMOFF, &type);
        }
        close(vcam.fd);
        vcam.fd = -1;
    }
    if (vcam.bgra) {
        munmap(vcam.bgra, vcam.bgra_size);
        vcam.bgra = NULL;
        vcam.bgra_size = 0;
    }
    if (vcam.memfd >= 0) {
        close(vcam.memfd);
        vcam.memfd = -1;
    }
    free(vcam.yuyv);
    vcam.yuyv = NULL;
    vcam.yuyv_size = 0;
    vcam.running = false;
    vcam.stream_on = false;
    vcam.generation = 0;
    vcam.destination[0] = '\0';
}

static int cmp_u64(const void *a, const void *b) {
    uint64_t x = *(const uint64_t *)a, y = *(const uint64_t *)b;
    return (x > y) - (x < y);
}

static void lat_quantiles_locked(uint64_t *p50, uint64_t *p99) {
    if (vcam.lat_n == 0) { *p50 = 0; *p99 = 0; return; }
    uint64_t tmp[VCAM_LAT_RING];
    uint32_t n = vcam.lat_n;
    memcpy(tmp, vcam.lats, n * sizeof(uint64_t));
    qsort(tmp, n, sizeof(uint64_t), cmp_u64);
    *p50 = tmp[n / 2u];
    uint32_t i99 = (n * 99u) / 100u;
    if (i99 >= n) i99 = n - 1u;
    *p99 = tmp[i99];
}

static size_t write_err(uint8_t *out, size_t cap, int code, const char *msg) {
    char esc[512];
    json_escape(msg, esc, sizeof esc);
    int n = snprintf((char *)out, cap, "{\"code\":%d,\"message\":\"%s\"}", code, esc);
    return (n > 0 && (size_t)n < cap) ? (size_t)n : 0;
}

static size_t write_status_locked(uint8_t *out, size_t cap, const char *unavail) {
    uint64_t p50 = 0, p99 = 0;
    lat_quantiles_locked(&p50, &p99);
    char dest_esc[512], err_esc[512], unavail_esc[512];
    json_escape(vcam.destination, dest_esc, sizeof dest_esc);
    json_escape(vcam.last_error, err_esc, sizeof err_esc);
    json_escape(unavail ? unavail : "", unavail_esc, sizeof unavail_esc);
    int n;
    if (vcam.running) {
        n = snprintf((char *)out, cap,
            "{\"state\":\"running\",\"transport\":\"v4l2loopback\",\"destination\":\"%s\","
            "\"frames_sent\":%llu,\"frames_repeated\":0,\"frames_dropped\":%llu,"
            "\"enqueue_latency_us\":{\"p50\":%llu,\"p99\":%llu},\"last_error\":%s%s%s}",
            dest_esc, (unsigned long long)vcam.frames_sent, (unsigned long long)vcam.frames_dropped,
            (unsigned long long)p50, (unsigned long long)p99,
            vcam.last_error[0] ? "\"" : "null",
            vcam.last_error[0] ? err_esc : "",
            vcam.last_error[0] ? "\"" : "");
    } else if (unavail && unavail[0]) {
        n = snprintf((char *)out, cap,
            "{\"state\":\"stopped\",\"transport\":\"v4l2loopback\",\"unavailable_reason\":\"%s\","
            "\"frames_sent\":0,\"frames_repeated\":0,\"frames_dropped\":0,"
            "\"enqueue_latency_us\":{\"p50\":0,\"p99\":0},\"last_error\":null}",
            unavail_esc);
    } else {
        n = snprintf((char *)out, cap,
            "{\"state\":\"stopped\",\"transport\":\"v4l2loopback\","
            "\"frames_sent\":0,\"frames_repeated\":0,\"frames_dropped\":0,"
            "\"enqueue_latency_us\":{\"p50\":0,\"p99\":0},\"last_error\":null}");
    }
    return (n > 0 && (size_t)n < cap) ? (size_t)n : 0;
}

uint64_t iso_vcam_rpc(const uint8_t *method, size_t mlen, const uint8_t *args, size_t alen,
                      uint8_t *out, size_t cap) {
    if (!method || !out || cap < 128) return 0;
    pthread_mutex_lock(&vcam_lock);
    if (mlen == 19 && memcmp(method, "virtual_camera_stop", 19) == 0) {
        vcam_stop_locked();
        (void)blood_dmabuf_free_bank(VCAM_BANK);
        size_t n = write_status_locked(out, cap, NULL);
        pthread_mutex_unlock(&vcam_lock);
        return n;
    }
    if (mlen == 21 && memcmp(method, "virtual_camera_status", 21) == 0) {
        if (vcam.running) {
            size_t n = write_status_locked(out, cap, NULL);
            pthread_mutex_unlock(&vcam_lock);
            return n;
        }
        char dev[64], reason[512];
        int rc = find_loopback_device(dev, sizeof dev, reason, sizeof reason);
        size_t n = write_status_locked(out, cap, rc == 1 ? NULL : reason);
        pthread_mutex_unlock(&vcam_lock);
        return n;
    }
    if (mlen == 20 && memcmp(method, "virtual_camera_start", 20) == 0) {
        if (vcam.running) {
            size_t n = write_status_locked(out, cap, NULL);
            pthread_mutex_unlock(&vcam_lock);
            return n;
        }
        uint64_t w = 0, h = 0, fps = 30, gen = 1;
        (void)json_u64((const char *)args, alen, "width", &w);
        (void)json_u64((const char *)args, alen, "height", &h);
        (void)json_u64((const char *)args, alen, "fps", &fps);
        (void)json_u64((const char *)args, alen, "generation", &gen);
        if (w == 0 || (w & 1u) != 0 || h == 0 || w > 8192 || h > 8192) {
            size_t n = write_err(out, cap, -32602,
                "virtual_camera.width: YUYV needs a positive even width and a positive height");
            pthread_mutex_unlock(&vcam_lock);
            return n;
        }
        if (fps == 0 || fps > 240) {
            size_t n = write_err(out, cap, -32602, "virtual_camera.fps: expected a positive frame rate");
            pthread_mutex_unlock(&vcam_lock);
            return n;
        }
        char dev[64], reason[512];
        if (find_loopback_device(dev, sizeof dev, reason, sizeof reason) != 1) {
            size_t n = write_err(out, cap, -32001, reason);
            pthread_mutex_unlock(&vcam_lock);
            return n;
        }
        int fd = open(dev, O_RDWR | O_NONBLOCK | O_CLOEXEC);
        if (fd < 0) {
            snprintf(reason, sizeof reason, "virtual_camera: cannot open %s: %s", dev, strerror(errno));
            size_t n = write_err(out, cap, -32001, reason);
            pthread_mutex_unlock(&vcam_lock);
            return n;
        }
        if (flock(fd, LOCK_EX | LOCK_NB) != 0) {
            close(fd);
            size_t n = write_err(out, cap, -32001, "virtual_camera: another producer has the camera open");
            pthread_mutex_unlock(&vcam_lock);
            return n;
        }
        struct v4l2_capability cap_info;
        memset(&cap_info, 0, sizeof cap_info);
        if (xioctl(fd, VIDIOC_QUERYCAP, &cap_info) != 0 ||
            strcmp((const char *)cap_info.driver, VCAM_DRIVER) != 0) {
            close(fd);
            snprintf(reason, sizeof reason, "virtual_camera: %s is not a v4l2loopback device", dev);
            size_t n = write_err(out, cap, -32001, reason);
            pthread_mutex_unlock(&vcam_lock);
            return n;
        }
        uint32_t caps = (cap_info.capabilities & V4L2_CAP_DEVICE_CAPS)
            ? cap_info.device_caps : cap_info.capabilities;
        if (!(caps & V4L2_CAP_VIDEO_OUTPUT) || !(caps & V4L2_CAP_READWRITE)) {
            close(fd);
            snprintf(reason, sizeof reason,
                "virtual_camera: %s is not accepting a producer; stop its other producer and try again", dev);
            size_t n = write_err(out, cap, -32001, reason);
            pthread_mutex_unlock(&vcam_lock);
            return n;
        }
        if (caps & V4L2_CAP_VIDEO_CAPTURE) {
            const char *base_name = strrchr(dev, '/');
            char fpath[128];
            snprintf(fpath, sizeof fpath, "/sys/class/video4linux/%s/format", base_name ? base_name + 1 : dev);
            FILE *ff = fopen(fpath, "r");
            if (ff) {
                char fbuf[64] = {0};
                if (fgets(fbuf, sizeof fbuf, ff)) {
                    fbuf[strcspn(fbuf, " \t\r\n")] = '\0';
                    if (fbuf[0] != '\0') {
                        fclose(ff);
                        close(fd);
                        snprintf(reason, sizeof reason,
                            "virtual_camera: %s already has a picture format; stop its producer or use a separate exclusive_caps=1 device",
                            dev);
                        size_t n = write_err(out, cap, -32001, reason);
                        pthread_mutex_unlock(&vcam_lock);
                        return n;
                    }
                }
                fclose(ff);
            }
        }
        struct v4l2_format fmt;
        memset(&fmt, 0, sizeof fmt);
        fmt.type = V4L2_BUF_TYPE_VIDEO_OUTPUT;
        fmt.fmt.pix.width = (uint32_t)w;
        fmt.fmt.pix.height = (uint32_t)h;
        fmt.fmt.pix.pixelformat = V4L2_PIX_FMT_YUYV;
        fmt.fmt.pix.field = V4L2_FIELD_NONE;
        fmt.fmt.pix.colorspace = V4L2_COLORSPACE_SRGB;
        if (xioctl(fd, VIDIOC_S_FMT, &fmt) != 0 ||
            fmt.fmt.pix.width != (uint32_t)w || fmt.fmt.pix.height != (uint32_t)h ||
            fmt.fmt.pix.pixelformat != V4L2_PIX_FMT_YUYV ||
            fmt.fmt.pix.bytesperline < (uint32_t)w * 2u ||
            fmt.fmt.pix.sizeimage < fmt.fmt.pix.bytesperline * (uint32_t)h ||
            fmt.fmt.pix.sizeimage > VCAM_MAX_BUFFER) {
            close(fd);
            snprintf(reason, sizeof reason,
                "virtual_camera: %s refused %llux%llu YUYV; stop other users of the device or choose a supported size",
                dev, (unsigned long long)w, (unsigned long long)h);
            size_t n = write_err(out, cap, -32001, reason);
            pthread_mutex_unlock(&vcam_lock);
            return n;
        }
        struct v4l2_streamparm parm;
        memset(&parm, 0, sizeof parm);
        parm.type = V4L2_BUF_TYPE_VIDEO_OUTPUT;
        parm.parm.output.timeperframe.numerator = 1;
        parm.parm.output.timeperframe.denominator = (uint32_t)fps;
        if (xioctl(fd, VIDIOC_S_PARM, &parm) != 0) {
            close(fd);
            size_t n = write_err(out, cap, -32001, "virtual_camera.fps: negotiating v4l2loopback rate failed");
            pthread_mutex_unlock(&vcam_lock);
            return n;
        }
        int stype = V4L2_BUF_TYPE_VIDEO_OUTPUT;
        bool stream_on = false;
        if (xioctl(fd, VIDIOC_STREAMON, &stype) == 0) {
            stream_on = true;
        } else if (errno != EINVAL) {
            close(fd);
            snprintf(reason, sizeof reason, "virtual_camera: starting the v4l2loopback output stream: %s", strerror(errno));
            size_t n = write_err(out, cap, -32001, reason);
            pthread_mutex_unlock(&vcam_lock);
            return n;
        }
        size_t bgra_bytes = (size_t)w * (size_t)h * 4u;
        int mfd = memfd_create("isocast-vcam", MFD_CLOEXEC | MFD_ALLOW_SEALING);
        if (mfd < 0 || ftruncate(mfd, (off_t)bgra_bytes) != 0 ||
            fcntl(mfd, F_ADD_SEALS, F_SEAL_SHRINK | F_SEAL_GROW | F_SEAL_SEAL) < 0) {
            if (mfd >= 0) close(mfd);
            if (stream_on) (void)xioctl(fd, VIDIOC_STREAMOFF, &stype);
            close(fd);
            size_t n = write_err(out, cap, -32000, "virtual_camera: cannot allocate staging surface");
            pthread_mutex_unlock(&vcam_lock);
            return n;
        }
        void *bgra_map = mmap(NULL, bgra_bytes, PROT_READ | PROT_WRITE, MAP_SHARED, mfd, 0);
        size_t yuyv_bytes = (size_t)fmt.fmt.pix.bytesperline * (size_t)h;
        uint8_t *yuyv_buf = calloc(1, yuyv_bytes);
        if (bgra_map == MAP_FAILED || !yuyv_buf) {
            if (bgra_map != MAP_FAILED) munmap(bgra_map, bgra_bytes);
            free(yuyv_buf);
            close(mfd);
            if (stream_on) (void)xioctl(fd, VIDIOC_STREAMOFF, &stype);
            close(fd);
            size_t n = write_err(out, cap, -32000, "virtual_camera: out of memory");
            pthread_mutex_unlock(&vcam_lock);
            return n;
        }
        vcam.fd = fd;
        vcam.memfd = mfd;
        vcam.bgra = bgra_map;
        vcam.bgra_size = bgra_bytes;
        vcam.yuyv = yuyv_buf;
        vcam.yuyv_size = yuyv_bytes;
        vcam.width = (uint32_t)w;
        vcam.height = (uint32_t)h;
        vcam.fps = (uint32_t)fps;
        vcam.stride = fmt.fmt.pix.bytesperline;
        vcam.generation = gen;
        vcam.frames_sent = 0;
        vcam.frames_dropped = 0;
        vcam.lat_n = 0;
        vcam.lat_pos = 0;
        vcam.stream_on = stream_on;
        vcam.running = true;
        vcam.last_error[0] = '\0';
        snprintf(vcam.destination, sizeof vcam.destination, "%s (%s)", (const char *)cap_info.card, dev);
        size_t n = write_status_locked(out, cap, NULL);
        pthread_mutex_unlock(&vcam_lock);
        return n;
    }
    pthread_mutex_unlock(&vcam_lock);
    return 0;
}

// BT.601 studio range, packed BGRA8 pairs -> Y0 Cb Y1 Cr (matches Rust camera/output.rs).
static void pack_bgra_to_yuyv(const uint8_t *src, uint32_t w, uint32_t h, uint8_t *dst, uint32_t dst_stride) {
    size_t src_stride = (size_t)w * 4u;
    for (uint32_t y = 0; y < h; ++y) {
        const uint8_t *s = src + (size_t)y * src_stride;
        uint8_t *d = dst + (size_t)y * dst_stride;
        for (uint32_t x = 0; x < w; x += 2u) {
            uint16_t b0 = s[0], g0 = s[1], r0 = s[2];
            uint16_t b1 = s[4], g1 = s[5], r1 = s[6];
            uint16_t b = (uint16_t)(b0 + b1), g = (uint16_t)(g0 + g1), r = (uint16_t)(r0 + r1);
            d[0] = (uint8_t)(((66u * r0 + 129u * g0 + 25u * b0 + 128u) >> 8) + 16u);
            d[1] = (uint8_t)((32896u + 56u * b - 37u * g - 19u * r) >> 8);
            d[2] = (uint8_t)(((66u * r1 + 129u * g1 + 25u * b1 + 128u) >> 8) + 16u);
            d[3] = (uint8_t)((32896u + 56u * r - 47u * g - 9u * b) >> 8);
            s += 8;
            d += 4;
        }
    }
}

bool iso_camera_frame(uint64_t generation, uint64_t token, int64_t pts) {
    pthread_mutex_lock(&vcam_lock);
    if (!vcam.running || vcam.generation != generation || vcam.fd < 0 || vcam.memfd < 0) {
        pthread_mutex_unlock(&vcam_lock);
        return false;
    }
    if (pts < 0) {
        BloodDmaImport im;
        memset(&im, 0, sizeof im);
        im.width = vcam.width;
        im.height = vcam.height;
        im.fourcc = BLOOD_DRM_AR24;
        im.count = 1;
        im.sync_fd = -1;
        im.planes[0].fd = vcam.memfd;
        im.planes[0].offset = 0;
        im.planes[0].stride = vcam.width * 4u;
        int32_t rc = blood_dmabuf_import_dmabuf(token, &im);
        pthread_mutex_unlock(&vcam_lock);
        return rc == 0;
    }
    uint64_t t0 = vcam_now_us();
    pack_bgra_to_yuyv(vcam.bgra, vcam.width, vcam.height, vcam.yuyv, vcam.stride);
    ssize_t wrote = write(vcam.fd, vcam.yuyv, vcam.yuyv_size);
    uint64_t dt = vcam_now_us() - t0;
    if (wrote == (ssize_t)vcam.yuyv_size) {
        vcam.frames_sent++;
        vcam.lats[vcam.lat_pos] = dt;
        vcam.lat_pos = (vcam.lat_pos + 1u) % VCAM_LAT_RING;
        if (vcam.lat_n < VCAM_LAT_RING) vcam.lat_n++;
        pthread_mutex_unlock(&vcam_lock);
        return true;
    }
    vcam.frames_dropped++;
    if (wrote < 0 && errno != EAGAIN && errno != EWOULDBLOCK && errno != EINTR) {
        snprintf(vcam.last_error, sizeof vcam.last_error,
            "virtual_camera: writing v4l2loopback frame (%s); check the device then restart the camera",
            strerror(errno));
    }
    pthread_mutex_unlock(&vcam_lock);
    return false;
}

bool iso_vcam_unbind(uint64_t token) {
    (void)blood_dmabuf_unbind(token);
    (void)blood_dmabuf_free_bank(VCAM_BANK);
    return true;
}