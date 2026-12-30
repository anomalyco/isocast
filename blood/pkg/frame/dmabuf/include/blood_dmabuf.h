#ifndef BLOOD_DMABUF_H
#define BLOOD_DMABUF_H

#include <stdbool.h>
#include <stddef.h>
#include <stdint.h>

/* Linux DRM fourcc codes. No libdrm dependency. */
enum {
    BLOOD_DRM_NV12 = 0x3231564e, BLOOD_DRM_P010 = 0x30313050,
    BLOOD_DRM_AR24 = 0x34325241, BLOOD_DRM_AB4H = 0x48344241,
    BLOOD_DRM_YU12 = 0x32315559,
    BLOOD_DMABUF_BANKS = 64, BLOOD_DMABUF_SLOTS = 64
};

typedef struct {
    int32_t fd;
    uint32_t offset, stride;
    uint64_t modifier;
    /* Nonzero only for a Vulkan OPAQUE_FD (fstat reports size zero).
     * Pass its exact allocationSize, never a PRIME plane's byte count. */
    uint64_t opaque_size;
} BloodDmaPlane;

typedef struct {
    uint32_t width, height, fourcc, count;
    int32_t sync_fd;
    BloodDmaPlane planes[4];
} BloodDmaImport;

typedef struct {
    uint32_t width, height, stride, offset;
    uint64_t modifier;
} BloodDmaInfo;

/* Native consumers hold a reference until the GPU has finished reading.
 * All pointers and descriptors are borrowed for exactly that lifetime.
 * A null mapping identifies an imported DMA-BUF. Acquire waits on sync_fd. */
typedef struct {
    BloodDmaImport image;
    uint64_t sizes[4];
    const uint8_t *mapping;
} BloodDmaSurface;

const BloodDmaSurface *blood_dmabuf_acquire(uint64_t token);
void blood_dmabuf_release(const BloodDmaSurface *surface);
/* Borrow a linear, synchronized mapping for the lifetime of one acquire. */
const uint8_t *blood_dmabuf_map_read(const BloodDmaSurface *v, unsigned plane);
int32_t blood_dmabuf_unmap_read(const BloodDmaSurface *v, unsigned plane, const uint8_t *ptr);
int32_t blood_dmabuf_alloc_bank(uint16_t bank, uint16_t slots, uint32_t width,
                                uint32_t height, uint32_t fourcc);
int32_t blood_dmabuf_free_bank(uint16_t bank);
int32_t blood_dmabuf_activate(uint64_t token);
int32_t blood_dmabuf_deactivate(uint64_t token);
int32_t blood_dmabuf_import_dmabuf(uint64_t token, const BloodDmaImport *image);
int32_t blood_dmabuf_unbind(uint64_t token);
int32_t blood_dmabuf_dup_fd(uint64_t token, uint32_t plane);
int32_t blood_dmabuf_close_fd(int32_t fd);
int32_t blood_dmabuf_plane_info(uint64_t token, uint32_t plane, BloodDmaInfo *info);
int32_t blood_dmabuf_read_plane(uint64_t token, uint32_t plane, uint8_t *dst,
                               size_t len, BloodDmaInfo *info);
int32_t blood_dmabuf_write_plane(uint64_t token, uint32_t plane, const uint8_t *src,
                                size_t len, uint32_t stride);
#endif
