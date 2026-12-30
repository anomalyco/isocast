#define _GNU_SOURCE
#include "blood_dmabuf.h"

#include <errno.h>
#include <fcntl.h>
#include <linux/dma-buf.h>
#include <poll.h>
#include <pthread.h>
#include <stdlib.h>
#include <string.h>
#include <sys/ioctl.h>
#include <sys/mman.h>
#include <sys/stat.h>
#include <unistd.h>

enum { INVALID = -1, BUSY = -2, STALE = -3, ALLOC = -4, RANGE = -5, IO = -6 };
typedef struct {
    BloodDmaSurface view;
    uint32_t refs;
} Storage;
typedef struct {
    Storage *storage;
    uint32_t generation;
    bool active;
} Slot;
typedef struct {
    uint16_t id, capacity;
    bool external;
    Slot slots[BLOOD_DMABUF_SLOTS];
} Bank;

static Bank banks[BLOOD_DMABUF_BANKS];
static pthread_mutex_t lock = PTHREAD_MUTEX_INITIALIZER;

static Bank *find_bank(uint16_t id, bool create) {
    Bank *empty = NULL;
    for (unsigned i = 0; i < BLOOD_DMABUF_BANKS; ++i) {
        if (!banks[i].capacity) empty = &banks[i];
        else if (banks[i].id == id) return &banks[i];
    }
    return create ? empty : NULL;
}

static Slot *lookup(uint64_t token, bool active) {
    Bank *b = find_bank(token >> 48, false);
    uint16_t index = token >> 32;
    if (!b || index >= b->capacity || !(uint32_t)token) return NULL;
    Slot *slot = &b->slots[index];
    if (active && (!slot->active || slot->generation != (uint32_t)token)) return NULL;
    return slot;
}

/* One shared, size-sealed allocation for software planes; independent owned
 * fd duplicates for imported planes, even when they alias one object. */
static void drop(Storage *s) {
    if (!s || --s->refs) return;
    BloodDmaImport *im = &s->view.image;
    if (s->view.mapping) {
        munmap((void *)s->view.mapping, s->view.sizes[0]);
        close(im->planes[0].fd);
    } else {
        for (unsigned i = 0; i < im->count; ++i) close(im->planes[i].fd);
    }
    if (im->sync_fd >= 0) close(im->sync_fd);
    free(s);
}

static unsigned planes(uint32_t format) {
    switch (format) {
    case BLOOD_DRM_AR24: case BLOOD_DRM_AB4H: return 1;
    case BLOOD_DRM_NV12: case BLOOD_DRM_P010: return 2;
    case BLOOD_DRM_YU12: return 3;
    default: return 0;
    }
}

static bool valid_size(uint32_t w, uint32_t h, uint32_t fmt) {
    unsigned n = planes(fmt);
    return w && h && w <= 16384 && h <= 16384 && n && (n == 1 || !((w | h) & 1));
}

static uint32_t row_bytes(const BloodDmaImport *im, unsigned p) {
    switch (im->fourcc) {
    case BLOOD_DRM_AR24: return im->width * 4;
    case BLOOD_DRM_AB4H: return im->width * 8;
    case BLOOD_DRM_P010: return im->width * 2;
    case BLOOD_DRM_YU12: return p ? im->width / 2 : im->width;
    default: return im->width;
    }
}

static Storage *allocate(uint32_t w, uint32_t h, uint32_t fmt) {
    Storage *s = calloc(1, sizeof(*s));
    if (!s) return NULL;
    s->refs = 1;
    BloodDmaImport *im = &s->view.image;
    *im = (BloodDmaImport){ w, h, fmt, planes(fmt), -1, {{0}} };
    size_t bytes = 0;
    for (unsigned p = 0; p < im->count; ++p) {
        uint32_t pitch = (row_bytes(im, p) + 63) & ~63u;
        im->planes[p] = (BloodDmaPlane){ -1, bytes, pitch, 0, 0 };
        bytes += (size_t)pitch * (p ? h / 2 : h);
    }
    int fd = memfd_create("frame", MFD_CLOEXEC | MFD_ALLOW_SEALING);
    if (fd < 0 || ftruncate(fd, bytes) ||
        fcntl(fd, F_ADD_SEALS, F_SEAL_GROW | F_SEAL_SHRINK | F_SEAL_SEAL) < 0) goto fail;
    void *map = mmap(NULL, bytes, PROT_READ | PROT_WRITE, MAP_SHARED, fd, 0);
    if (map == MAP_FAILED) goto fail;
    s->view.mapping = map;
    for (unsigned p = 0; p < im->count; ++p) {
        im->planes[p].fd = fd;
        s->view.sizes[p] = bytes;
    }
    return s;
fail:
    if (fd >= 0) close(fd);
    free(s);
    return NULL;
}

static void clear(Bank *b) {
    for (unsigned i = 0; i < b->capacity; ++i) drop(b->slots[i].storage);
    *b = (Bank){0};
}

int32_t blood_dmabuf_alloc_bank(uint16_t id, uint16_t n, uint32_t w, uint32_t h, uint32_t fmt) {
    if (!n || n > BLOOD_DMABUF_SLOTS || !valid_size(w, h, fmt)) return INVALID;
    pthread_mutex_lock(&lock);
    Bank *b = find_bank(id, true);
    int rc = !b ? ALLOC : b->capacity ? BUSY : 0;
    if (!rc) {
        b->id = id;
        b->capacity = n;
        for (unsigned i = 0; i < n; ++i) {
            b->slots[i].storage = allocate(w, h, fmt);
            if (!b->slots[i].storage) { clear(b); rc = ALLOC; break; }
        }
    }
    pthread_mutex_unlock(&lock);
    return rc;
}

int32_t blood_dmabuf_free_bank(uint16_t id) {
    pthread_mutex_lock(&lock);
    Bank *b = find_bank(id, false);
    if (b) clear(b);
    pthread_mutex_unlock(&lock);
    return b ? 0 : STALE;
}

static int transition(uint64_t token, bool activate, bool external) {
    pthread_mutex_lock(&lock);
    Slot *slot = lookup(token, !activate);
    int rc = STALE;
    if (slot && find_bank(token >> 48, false)->external == external) {
        if (activate && slot->active) rc = BUSY;
        else if (!activate || (uint32_t)token > slot->generation) {
            slot->active = activate;
            slot->generation = token;
            if (external) { drop(slot->storage); slot->storage = NULL; }
            rc = 0;
        }
    }
    pthread_mutex_unlock(&lock);
    return rc;
}

int32_t blood_dmabuf_activate(uint64_t t) { return transition(t, true, false); }
int32_t blood_dmabuf_deactivate(uint64_t t) { return transition(t, false, false); }
int32_t blood_dmabuf_unbind(uint64_t t) { return transition(t, false, true); }

static int duplicate(int fd) { return fcntl(fd, F_DUPFD_CLOEXEC, 0); }

int32_t blood_dmabuf_import_dmabuf(uint64_t token, const BloodDmaImport *im) {
    uint16_t id = token >> 48, index = token >> 32;
    if (!im || !valid_size(im->width, im->height, im->fourcc) ||
        im->count < planes(im->fourcc) || im->count > 4 || im->sync_fd < -1 ||
        index >= BLOOD_DMABUF_SLOTS || !(uint32_t)token) return INVALID;
    Storage *s = calloc(1, sizeof(*s));
    if (!s) return ALLOC;
    s->refs = 1;
    s->view.image = *im;
    s->view.image.count = 0;
    s->view.image.sync_fd = -1;
    int rc = INVALID;
    for (unsigned i = 0; i < im->count; ++i) {
        BloodDmaPlane p = im->planes[i];
        struct stat st;
        if (!p.stride || fstat(p.fd, &st)) goto fail;
        uint64_t size = p.opaque_size ? p.opaque_size : (st.st_size > 0 ? (uint64_t)st.st_size : 0);
        if (size <= p.offset || (p.opaque_size && p.modifier)) goto fail;
        if (i < planes(im->fourcc) && !p.modifier) {
            uint32_t rows = i ? im->height / 2 : im->height;
            if (p.stride < row_bytes(im, i) ||
                (uint64_t)p.stride * (rows - 1) + row_bytes(im, i) + p.offset > size)
                goto fail;
        }
        int fd = duplicate(p.fd);
        if (fd < 0) goto fail;
        s->view.image.planes[i].fd = fd;
        s->view.sizes[i] = size;
        s->view.image.count++;
    }
    if (im->sync_fd >= 0 && (s->view.image.sync_fd = duplicate(im->sync_fd)) < 0) goto fail;
    pthread_mutex_lock(&lock);
    Bank *b = find_bank(id, true);
    if (!b) rc = ALLOC;
    else {
        if (!b->capacity) { b->capacity = BLOOD_DMABUF_SLOTS; b->id = id; b->external = true; }
        Slot *slot = &b->slots[index];
        if (!b->external || slot->active) rc = BUSY;
        else if ((uint32_t)token <= slot->generation) rc = STALE;
        else { *slot = (Slot){ s, (uint32_t)token, true }; rc = 0; }
    }
    pthread_mutex_unlock(&lock);
    if (!rc) return 0;
fail:
    drop(s);
    return rc;
}

const BloodDmaSurface *blood_dmabuf_acquire(uint64_t token) {
    pthread_mutex_lock(&lock);
    Slot *slot = lookup(token, true);
    Storage *s = slot ? slot->storage : NULL;
    if (s && s->refs == UINT32_MAX) s = NULL;
    if (s) ++s->refs;
    pthread_mutex_unlock(&lock);
    if (!s) return NULL;
    if (s->view.image.sync_fd >= 0) {
        struct pollfd fence = { s->view.image.sync_fd, POLLIN, 0 };
        int rc;
        do { rc = poll(&fence, 1, 1000); } while (rc < 0 && errno == EINTR);
        if (rc <= 0 || !(fence.revents & POLLIN) || (fence.revents & (POLLERR | POLLNVAL))) {
            blood_dmabuf_release(&s->view);
            return NULL;
        }
    }
    return &s->view;
}

void blood_dmabuf_release(const BloodDmaSurface *view) {
    pthread_mutex_lock(&lock);
    drop((Storage *)view);
    pthread_mutex_unlock(&lock);
}

int32_t blood_dmabuf_dup_fd(uint64_t token, uint32_t plane) {
    const BloodDmaSurface *v = blood_dmabuf_acquire(token);
    if (!v) return STALE;
    int fd = plane >= v->image.count ? INVALID : duplicate(v->image.planes[plane].fd);
    blood_dmabuf_release(v);
    return fd;
}

int32_t blood_dmabuf_close_fd(int32_t fd) { return close(fd) ? IO : 0; }

static void describe(const BloodDmaImport *im, unsigned i, BloodDmaInfo *info) {
    BloodDmaPlane p = im->planes[i];
    *info = (BloodDmaInfo){ im->width >> (i != 0), im->height >> (i != 0),
                            p.stride, p.offset, p.modifier };
}

int32_t blood_dmabuf_plane_info(uint64_t token, uint32_t plane, BloodDmaInfo *info) {
    pthread_mutex_lock(&lock);
    Slot *slot = lookup(token, true);
    int rc = STALE;
    if (slot) {
        const BloodDmaImport *im = &slot->storage->view.image;
        rc = plane < im->count && info ? 0 : INVALID;
        if (!rc) describe(im, plane, info);
    }
    pthread_mutex_unlock(&lock);
    return rc;
}

static int dma_sync(int fd, uint64_t flags) {
    struct dma_buf_sync sync = { .flags = flags };
    int rc;
    do { rc = ioctl(fd, DMA_BUF_IOCTL_SYNC, &sync); } while (rc && (errno == EINTR || errno == EAGAIN));
    return rc;
}

const uint8_t *blood_dmabuf_map_read(const BloodDmaSurface *v, unsigned i) {
    if (!v || i >= v->image.count) return NULL;
    BloodDmaPlane p = v->image.planes[i];
    if (p.opaque_size || p.modifier) return NULL;
    if (v->mapping) return v->mapping;
    void *ptr = mmap(NULL, v->sizes[i], PROT_READ, MAP_SHARED, p.fd, 0);
    if (ptr == MAP_FAILED) return NULL;
    if (!dma_sync(p.fd, DMA_BUF_SYNC_START | DMA_BUF_SYNC_READ)) return ptr;
    munmap(ptr, v->sizes[i]);
    return NULL;
}

int32_t blood_dmabuf_unmap_read(const BloodDmaSurface *v, unsigned i, const uint8_t *ptr) {
    if (!v || i >= v->image.count || !ptr) return INVALID;
    if (v->mapping) return 0;
    int rc = dma_sync(v->image.planes[i].fd, DMA_BUF_SYNC_END | DMA_BUF_SYNC_READ);
    munmap((void *)ptr, v->sizes[i]);
    return rc ? IO : 0;
}

static int transfer(uint64_t token, unsigned i, void *data, size_t len, uint32_t stride,
                    BloodDmaInfo *info, bool write) {
    const BloodDmaSurface *v = blood_dmabuf_acquire(token);
    if (!v) return STALE;
    const BloodDmaImport *im = &v->image;
    int rc = INVALID;
    if (!data || !info || i >= planes(im->fourcc) || im->planes[i].modifier || im->planes[i].opaque_size) goto done;
    describe(im, i, info);
    if (!write) stride = info->stride;
    size_t row = row_bytes(im, i);
    rc = RANGE;
    if (stride < row || len < (uint64_t)stride * info->height) goto done;
    uint8_t *map = (uint8_t *)v->mapping;
    int fd = im->planes[i].fd;
    uint64_t flags = write ? DMA_BUF_SYNC_WRITE : DMA_BUF_SYNC_READ;
    rc = IO;
    if (!map) {
        map = mmap(NULL, v->sizes[i], write ? PROT_WRITE : PROT_READ, MAP_SHARED, fd, 0);
        if (map == MAP_FAILED) goto done;
        if (dma_sync(fd, flags | DMA_BUF_SYNC_START)) { munmap(map, v->sizes[i]); goto done; }
    }
    for (size_t y = 0; y < info->height; ++y) {
        uint8_t *a = map + info->offset + y * info->stride;
        uint8_t *b = (uint8_t *)data + y * stride;
        if (write) memcpy(a, b, row);
        else { memcpy(b, a, row); memset(b + row, 0, stride - row); }
    }
    rc = 0;
    if (!v->mapping) {
        if (dma_sync(fd, flags | DMA_BUF_SYNC_END)) rc = IO;
        munmap(map, v->sizes[i]);
    }
done:
    blood_dmabuf_release(v);
    return rc;
}

int32_t blood_dmabuf_read_plane(uint64_t t, uint32_t i, uint8_t *dst, size_t len, BloodDmaInfo *info) {
    return transfer(t, i, dst, len, 0, info, false);
}

int32_t blood_dmabuf_write_plane(uint64_t t, uint32_t i, const uint8_t *src, size_t len, uint32_t stride) {
    BloodDmaInfo info;
    return transfer(t, i, (void *)src, len, stride, &info, true);
}
