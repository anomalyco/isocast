#define _GNU_SOURCE
#include "../../../pkg/frame/dmabuf/include/blood_dmabuf.h"
#include <errno.h>
#include <fcntl.h>
#include <pthread.h>
#include <string.h>
#include <sys/mman.h>
#include <sys/stat.h>
#include <unistd.h>

// Worker-local cache of the original opaque allocations, held until bank
// destruction. The registry still validates each new, short-lived token.
typedef struct {
    const BloodDmaSurface *storage;
    uint32_t generation;
    bool active;
} Slot;
typedef struct {
    uint16_t id, count;
    Slot row[BLOOD_DMABUF_SLOTS];
} Bank;
static _Thread_local Bank banks[BLOOD_DMABUF_BANKS];

static Bank *lookup(uint16_t bank) {
    for (unsigned i = 0; i < BLOOD_DMABUF_BANKS; ++i)
        if (banks[i].count && banks[i].id == bank) return &banks[i];
    return NULL;
}

bool iso_reserve(uint16_t bank, uint16_t count) {
    if (!count || count > BLOOD_DMABUF_SLOTS || lookup(bank)) return false;
    for (unsigned i = 0; i < BLOOD_DMABUF_BANKS; ++i) {
        if (banks[i].count) continue;
        banks[i].id = bank;
        banks[i].count = count;
        return true;
    }
    return false;
}

static bool try_free_alias_bank(uint16_t bank, bool *ok);

bool iso_free_bank(uint16_t bank) {
    bool alias_ok = false;
    if (try_free_alias_bank(bank, &alias_ok)) return alias_ok;
    Bank *b = lookup(bank);
    int rc = blood_dmabuf_free_bank(bank);
    if (!b) return rc == 0;
    for (unsigned i = 0; i < b->count; ++i)
        if (b->row[i].storage) blood_dmabuf_release(b->row[i].storage);
    memset(b, 0, sizeof *b);
    return true; // A never-rendered bank has no registry entry.
}

// Drop cached Vulkan opaque-FD allocations after device loss while keeping
// bank reservations and per-slot generation counters so the next render
// re-exports fresh memory from the replacement VkDevice.
bool iso_reset_opaque(void) {
    bool any = false;
    for (unsigned i = 0; i < BLOOD_DMABUF_BANKS; ++i) {
        Bank *b = &banks[i];
        if (!b->count) continue;
        any = true;
        (void)blood_dmabuf_free_bank(b->id);
        for (unsigned j = 0; j < b->count; ++j) {
            if (b->row[j].storage) {
                blood_dmabuf_release(b->row[j].storage);
                b->row[j].storage = NULL;
            }
        }
    }
    return any;
}

bool iso_activate(uint64_t token) {
    Bank *b = lookup(token >> 48);
    if (!b) return blood_dmabuf_activate(token) == 0;
    uint16_t i = token >> 32;
    if (i >= b->count) return false;
    Slot *s = &b->row[i];
    if (s->active || (uint32_t)token <= s->generation) return false;
    if (s->storage && blood_dmabuf_import_dmabuf(token, &s->storage->image)) return false;
    s->active = true;
    s->generation = token;
    return true;
}

bool iso_deactivate(uint64_t token) {
    Bank *b = lookup(token >> 48);
    if (!b) return blood_dmabuf_deactivate(token) == 0;
    uint16_t i = token >> 32;
    if (i >= b->count) return false;
    Slot *s = &b->row[i];
    if (!s->active || s->generation != (uint32_t)token) return false;
    if (!s->storage) s->storage = blood_dmabuf_acquire(token);
    // A passthrough plan can release a target before it was ever rendered.
    if (s->storage && blood_dmabuf_unbind(token)) return false;
    s->active = false;
    return true;
}

// Aliases live in a mutex-protected table so Cover snapshot workers and the
// media thread never race. General alias banks use blood_dmabuf_import_dmabuf
// so every slot (0..63) carries its own size, format and kind: mapped or
// mutable memfds are snapshotted into immutable sealed memfds; immutable
// memfds and PRIME/opaque DMA-BUFs are imported directly. Encoder passthrough
// banks (17100..17899) retain mapped storage when the encoder requires a CPU
// mapping (VA-API/NVENC/OpenH264 software/memfd inputs) and reallocate when
// idle if size, format or kind changes.
typedef struct {
    uint16_t id;
    bool mapped;
    uint32_t width, height, fourcc;
    uint64_t active_mask;
    pthread_t owner;
} Alias;

static pthread_mutex_t alias_lock = PTHREAD_MUTEX_INITIALIZER;
static Alias aliases[BLOOD_DMABUF_BANKS];

static Alias *alias_for_locked(uint16_t id) {
    for (unsigned i = 0; i < BLOOD_DMABUF_BANKS; ++i)
        if (aliases[i].id == id) return &aliases[i];
    return NULL;
}

static bool try_free_alias_bank(uint16_t bank, bool *ok) {
    bool passthrough = bank >= 17100u && bank < 17900u;
    pthread_mutex_lock(&alias_lock);
    Alias *a = bank ? alias_for_locked(bank) : NULL;
    if (!a && !passthrough) {
        pthread_mutex_unlock(&alias_lock);
        return false;
    }
    int rc = blood_dmabuf_free_bank(bank);
    if (a) memset(a, 0, sizeof *a);
    pthread_mutex_unlock(&alias_lock);
    *ok = rc == 0 || a != NULL;
    return true;
}

static bool is_passthrough_bank(uint16_t id) {
    return id >= 17100u && id < 17900u;
}

static unsigned format_planes(uint32_t fourcc) {
    switch (fourcc) {
    case BLOOD_DRM_AR24: case BLOOD_DRM_AB4H: return 1;
    case BLOOD_DRM_NV12: case BLOOD_DRM_P010: return 2;
    case BLOOD_DRM_YU12: return 3;
    default: return 0;
    }
}

static uint32_t plane_row_bytes(const BloodDmaImport *im, unsigned p) {
    switch (im->fourcc) {
    case BLOOD_DRM_AR24: return im->width * 4u;
    case BLOOD_DRM_AB4H: return im->width * 8u;
    case BLOOD_DRM_P010: return im->width * 2u;
    case BLOOD_DRM_YU12: return p ? im->width / 2u : im->width;
    default: return im->width;
    }
}

static bool pread_exact(int fd, uint8_t *dst, size_t len, off_t off) {
    size_t done = 0;
    while (done < len) {
        ssize_t n = pread(fd, dst + done, len - done, off + (off_t)done);
        if (n < 0 && errno == EINTR) continue;
        if (n <= 0) return false;
        done += (size_t)n;
    }
    return true;
}

static bool validate_copy_layout(const BloodDmaSurface *v) {
    const BloodDmaImport *im = &v->image;
    unsigned np = format_planes(im->fourcc);
    if (!np || im->count != np || !im->width || !im->height ||
        im->width > 16384u || im->height > 16384u) return false;
    if (np > 1 && ((im->width | im->height) & 1u)) return false;
    for (unsigned i = 0; i < np; ++i) {
        const BloodDmaPlane *p = &im->planes[i];
        uint32_t row = plane_row_bytes(im, i);
        uint32_t rows = i ? im->height / 2u : im->height;
        if (p->modifier || p->opaque_size || p->stride < row || !rows) return false;
        if ((uint64_t)p->offset > v->sizes[i]) return false;
        uint64_t need = (uint64_t)p->stride * (rows - 1u) + row;
        if (need > v->sizes[i] - p->offset) return false;
    }
    return true;
}

static int snapshot_memfd(const BloodDmaSurface *v, BloodDmaImport *out) {
    if (!validate_copy_layout(v)) return -1;
    const BloodDmaImport *im = &v->image;
    unsigned np = im->count;
    BloodDmaImport snap = { im->width, im->height, im->fourcc, np, -1, {{0}} };
    size_t total = 0;
    for (unsigned i = 0; i < np; ++i) {
        uint32_t row = plane_row_bytes(im, i);
        uint32_t rows = i ? im->height / 2u : im->height;
        size_t bytes = (size_t)row * rows;
        if (total > SIZE_MAX - bytes || total + bytes > (size_t)UINT32_MAX) return -1;
        snap.planes[i] = (BloodDmaPlane){ -1, (uint32_t)total, row, 0, 0 };
        total += bytes;
    }
    if (!total) return -1;
    int fd = memfd_create("iso-alias", MFD_CLOEXEC | MFD_ALLOW_SEALING);
    if (fd < 0) return -1;
    int rc;
    do { rc = ftruncate(fd, (off_t)total); } while (rc < 0 && errno == EINTR);
    if (rc < 0) { close(fd); return -1; }
    uint8_t *dst = mmap(NULL, total, PROT_READ | PROT_WRITE, MAP_SHARED, fd, 0);
    if (dst == MAP_FAILED) { close(fd); return -1; }
    bool ok = true;
    for (unsigned i = 0; ok && i < np; ++i) {
        const BloodDmaPlane *p = &im->planes[i];
        uint32_t row = snap.planes[i].stride;
        uint32_t rows = i ? im->height / 2u : im->height;
        for (uint32_t y = 0; y < rows; ++y) {
            uint8_t *to = dst + snap.planes[i].offset + (size_t)y * row;
            size_t from = (size_t)p->offset + (size_t)y * p->stride;
            if (v->mapping) memcpy(to, v->mapping + from, row);
            else if (!pread_exact(p->fd, to, row, (off_t)from)) { ok = false; break; }
        }
    }
    if (munmap(dst, total) != 0) ok = false;
    const int seals = F_SEAL_WRITE | F_SEAL_GROW | F_SEAL_SHRINK | F_SEAL_SEAL;
    if (!ok || fcntl(fd, F_ADD_SEALS, seals) < 0) { close(fd); return -1; }
    for (unsigned i = 0; i < np; ++i) snap.planes[i].fd = fd;
    *out = snap;
    return fd;
}

static void classify_source(const BloodDmaSurface *v, bool *is_memfd, bool *immutable_memfd) {
    const BloodDmaImport *im = &v->image;
    if (v->mapping) {
        *is_memfd = true;
        *immutable_memfd = false;
        return;
    }
    bool any = false, imm = true;
    const int need = F_SEAL_WRITE | F_SEAL_GROW | F_SEAL_SHRINK;
    for (unsigned i = 0; i < im->count; ++i) {
        const BloodDmaPlane *p = &im->planes[i];
        if (!p->opaque_size && p->fd >= 0) {
            int seals = fcntl(p->fd, F_GET_SEALS);
            if (seals >= 0) {
                any = true;
                if ((seals & need) != need) imm = false;
            }
        }
    }
    *is_memfd = any;
    *immutable_memfd = any && imm;
}

void iso_clear_aliases(void) {
    pthread_t self = pthread_self();
    pthread_mutex_lock(&alias_lock);
    for (unsigned i = 0; i < BLOOD_DMABUF_BANKS; ++i) {
        if (!aliases[i].id || !pthread_equal(aliases[i].owner, self)) continue;
        blood_dmabuf_free_bank(aliases[i].id);
        memset(&aliases[i], 0, sizeof aliases[i]);
    }
    pthread_mutex_unlock(&alias_lock);
}

bool iso_unbind(uint64_t token) {
    uint16_t id = token >> 48;
    uint16_t slot = token >> 32;
    if (!id || slot >= BLOOD_DMABUF_SLOTS) return false;
    pthread_mutex_lock(&alias_lock);
    Alias *a = alias_for_locked(id);
    bool ok = false;
    if (a) {
        int rc = a->mapped ? blood_dmabuf_deactivate(token) : blood_dmabuf_unbind(token);
        if (rc == 0) {
            a->active_mask &= ~(UINT64_C(1) << slot);
            ok = true;
        }
    }
    pthread_mutex_unlock(&alias_lock);
    return ok;
}

static bool write_mapped_slot(uint64_t dst, const BloodDmaSurface *v) {
    if (!validate_copy_layout(v)) return false;
    const BloodDmaImport *im = &v->image;
    if (blood_dmabuf_activate(dst)) return false;
    bool ok = true;
    for (unsigned i = 0; ok && i < im->count; ++i) {
        const BloodDmaPlane *p = &im->planes[i];
        uint32_t rows = i ? im->height / 2u : im->height;
        size_t len = (size_t)p->stride * rows;
        if (v->mapping) {
            ok = !blood_dmabuf_write_plane(dst, i, v->mapping + p->offset,
                                           v->sizes[i] - p->offset, p->stride);
        } else {
            uint8_t *map = mmap(NULL, v->sizes[i], PROT_READ, MAP_PRIVATE, p->fd, 0);
            if (map == MAP_FAILED) { ok = false; break; }
            ok = len <= v->sizes[i] - p->offset &&
                 !blood_dmabuf_write_plane(dst, i, map + p->offset,
                                           v->sizes[i] - p->offset, p->stride);
            munmap(map, v->sizes[i]);
        }
    }
    if (!ok) blood_dmabuf_deactivate(dst);
    return ok;
}

bool iso_alias(uint64_t dst, uint64_t src) {
    uint16_t id = dst >> 48;
    uint16_t slot = dst >> 32;
    if (!id || slot >= BLOOD_DMABUF_SLOTS || !(uint32_t)dst) return false;
    const BloodDmaSurface *v = blood_dmabuf_acquire(src);
    if (!v) return false;
    const BloodDmaImport *im = &v->image;
    bool is_memfd = false, immutable = false;
    classify_source(v, &is_memfd, &immutable);
    bool want_mapped = is_passthrough_bank(id) && is_memfd;

    BloodDmaImport snap = {0};
    int snap_fd = -1;
    const BloodDmaImport *import_im = im;
    if (!want_mapped && is_memfd && !immutable) {
        snap_fd = snapshot_memfd(v, &snap);
        if (snap_fd < 0) { blood_dmabuf_release(v); return false; }
        import_im = &snap;
    }

    bool ok = false;
    pthread_t self = pthread_self();
    pthread_mutex_lock(&alias_lock);
    Alias *a = alias_for_locked(id);
    if (a) {
        bool incompatible = a->mapped != want_mapped ||
            (want_mapped && (a->width != im->width || a->height != im->height || a->fourcc != im->fourcc));
        if (incompatible) {
            if (a->active_mask != 0) goto done;
            blood_dmabuf_free_bank(id);
            memset(a, 0, sizeof *a);
            a = NULL;
        }
    }
    if (!a) {
        a = alias_for_locked(0);
        if (!a) goto done;
        if (want_mapped) {
            if (slot >= 10u || blood_dmabuf_alloc_bank(id, 10, im->width, im->height, im->fourcc)) goto done;
            *a = (Alias){ id, true, im->width, im->height, im->fourcc, 0, self };
        } else {
            *a = (Alias){ id, false, 0, 0, 0, 0, self };
        }
    } else if (a->active_mask == 0) {
        a->owner = self;
    }
    if (want_mapped) {
        if (slot < 10u && write_mapped_slot(dst, v)) {
            a->active_mask |= UINT64_C(1) << slot;
            ok = true;
        }
    } else {
        if (blood_dmabuf_import_dmabuf(dst, import_im) == 0) {
            a->active_mask |= UINT64_C(1) << slot;
            ok = true;
        }
    }
done:
    pthread_mutex_unlock(&alias_lock);
    if (snap_fd >= 0) close(snap_fd);
    blood_dmabuf_release(v);
    return ok;
}

// OpenH264 takes tightly packed NV12. Strip row padding only on that path.
bool iso_image(uint64_t token, uint8_t *dst, size_t n) {
    const BloodDmaSurface *v = blood_dmabuf_acquire(token);
    if (!v) return false;
    const BloodDmaImport *im = &v->image;
    bool ok = im->fourcc == BLOOD_DRM_NV12 && im->count == 2 &&
              n == (size_t)im->width * im->height * 3 / 2;
    for (unsigned i = 0; ok && i < 2; ++i) {
        const uint8_t *base = blood_dmabuf_map_read(v, i);
        if (!base) { ok = false; break; }
        const BloodDmaPlane *p = &im->planes[i];
        for (unsigned y = 0; y < (im->height >> i); ++y) {
            memcpy(dst, base + p->offset + (size_t)y * p->stride, im->width);
            dst += im->width;
        }
        ok = !blood_dmabuf_unmap_read(v, i, base);
    }
    blood_dmabuf_release(v);
    return ok;
}