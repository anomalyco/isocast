#define _GNU_SOURCE
#include "../../../pkg/frame/dmabuf/include/blood_dmabuf.h"
#include <fcntl.h>
#include <string.h>
#include <sys/mman.h>
#include <sys/stat.h>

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

bool iso_free_bank(uint16_t bank) {
    Bank *b = lookup(bank);
    int rc = blood_dmabuf_free_bank(bank);
    if (!b) return rc == 0;
    for (unsigned i = 0; i < b->count; ++i)
        if (b->row[i].storage) blood_dmabuf_release(b->row[i].storage);
    memset(b, 0, sizeof *b);
    return true; // A never-rendered bank has no registry entry.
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

// Capture aliases own separate banks. Retain PRIME fds in the registry.
// A memfd is not a DMA-BUF: snapshot its mapped bytes before capture can
// overwrite them, and never submit it to a driver as a PRIME descriptor.
typedef struct { uint16_t id; bool mapped; } Alias;
static _Thread_local Alias aliases[BLOOD_DMABUF_BANKS];

static Alias *alias_for(uint16_t id) {
    for (unsigned i = 0; i < BLOOD_DMABUF_BANKS; i++)
        if (aliases[i].id == id) return &aliases[i];
    return NULL;
}

void iso_clear_aliases(void) {
    for (unsigned i = 0; i < BLOOD_DMABUF_BANKS; i++) {
        if (aliases[i].id) blood_dmabuf_free_bank(aliases[i].id);
        aliases[i].id = 0;
    }
}

bool iso_unbind(uint64_t token) {
    Alias *a = alias_for(token >> 48);
    return a && !(a->mapped ? blood_dmabuf_deactivate(token) : blood_dmabuf_unbind(token));
}

static bool retain(uint64_t dst, const BloodDmaSurface *v) {
    const BloodDmaImport *im = &v->image;
    uint16_t id = dst >> 48;
    Alias *a = alias_for(id);
    if (!id || (a && a->mapped != (v->mapping != NULL))) return false;
    if (!a) {
        a = alias_for(0);
        if (!a) return false;
        // The core uses ten leased targets per encoder (SURFACES = 10). Clip decoding is disabled.
        if (v->mapping && blood_dmabuf_alloc_bank(id, 10, im->width, im->height, im->fourcc)) return false;
        if (!v->mapping && blood_dmabuf_import_dmabuf(dst, im)) return false;
        *a = (Alias){id, v->mapping != NULL};
        if (!a->mapped) return true;
    }
    if (!a->mapped) return !blood_dmabuf_import_dmabuf(dst, im);
    if (blood_dmabuf_activate(dst)) return false;
    for (unsigned i = 0; i < im->count; ++i) {
        BloodDmaPlane p = im->planes[i];
        if (blood_dmabuf_write_plane(dst, i, v->mapping + p.offset, v->sizes[i] - p.offset, p.stride)) {
            blood_dmabuf_deactivate(dst);
            return false;
        }
    }
    return true;
}

bool iso_alias(uint64_t dst, uint64_t src) {
    const BloodDmaSurface *v = blood_dmabuf_acquire(src);
    if (!v) return false;
    BloodDmaSurface view = *v;
    const BloodDmaPlane *p = &v->image.planes[0];
    void *map = NULL;
    // Sealed single-memfd NV12 frames (such as decoded ingress) are not PRIME
    // DMA-BUFs; snapshot their bytes through the mapped alias path instead.
    if (!v->mapping && v->image.fourcc == BLOOD_DRM_NV12 && v->image.count == 2 &&
        !p->opaque_size && v->sizes[0] > 0 && v->sizes[1] <= v->sizes[0] &&
        fcntl(p->fd, F_GET_SEALS) >= 0) {
        struct stat a, b;
        if (fstat(p->fd, &a) || fstat(v->image.planes[1].fd, &b) ||
            a.st_dev != b.st_dev || a.st_ino != b.st_ino) {
            blood_dmabuf_release(v);
            return false;
        }
        map = mmap(NULL, v->sizes[0], PROT_READ, MAP_PRIVATE, p->fd, 0);
        if (map == MAP_FAILED) { blood_dmabuf_release(v); return false; }
        view.mapping = map;
    }
    bool ok = retain(dst, &view);
    if (map) munmap(map, v->sizes[0]);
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
