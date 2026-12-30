#ifndef BLOOD_IOSURFACE_H
#define BLOOD_IOSURFACE_H

#include <stddef.h>
#include <stdint.h>

#ifdef __APPLE__
#include <CoreVideo/CoreVideo.h>
#include <IOSurface/IOSurface.h>
#endif

#ifdef __cplusplus
extern "C" {
#endif

enum {
    BLOOD_IOSURF_MAX_BANKS = 64,
    BLOOD_IOSURF_MAX_SLOTS = 64
};

enum {
    BLOOD_IOSURF_OK          =  0,
    BLOOD_IOSURF_ERR_INVALID = -1,
    BLOOD_IOSURF_ERR_IN_USE  = -2,
    BLOOD_IOSURF_ERR_STALE   = -3,
    BLOOD_IOSURF_ERR_ALLOC   = -4,
    BLOOD_IOSURF_ERR_RANGE   = -5
};

/* Bank allocation flags */
enum {
    BLOOD_IOSURF_FLAG_NONE        = 0u,
    BLOOD_IOSURF_FLAG_NO_METAL    = 1u << 0,
    BLOOD_IOSURF_FLAG_EXTERNAL    = 1u << 1
};

/* Color metadata codes matching frame.ColorInfo */
enum {
    BLOOD_COLOR_PRIMARIES_BT709      = 0u,
    BLOOD_COLOR_PRIMARIES_BT601      = 1u,
    BLOOD_COLOR_PRIMARIES_DISPLAY_P3 = 2u,
    BLOOD_COLOR_PRIMARIES_BT2020     = 3u
};

enum {
    BLOOD_COLOR_TRANSFER_SRGB   = 0u,
    BLOOD_COLOR_TRANSFER_BT709  = 1u,
    BLOOD_COLOR_TRANSFER_PQ     = 2u,
    BLOOD_COLOR_TRANSFER_HLG    = 3u,
    BLOOD_COLOR_TRANSFER_LINEAR = 4u
};

enum {
    BLOOD_COLOR_MATRIX_RGB       = 0u,
    BLOOD_COLOR_MATRIX_BT709     = 1u,
    BLOOD_COLOR_MATRIX_BT601     = 2u,
    BLOOD_COLOR_MATRIX_BT2020NCL = 3u
};

enum {
    BLOOD_COLOR_CHROMA_LEFT     = 0u,
    BLOOD_COLOR_CHROMA_CENTER   = 1u,
    BLOOD_COLOR_CHROMA_TOP_LEFT = 2u
};

/* Preallocate `slots` fixed IOSurface-backed CVPixelBuffers for `bank` (no pool rotation). */
int32_t blood_iosurf_alloc_bank(uint16_t bank, uint16_t slots,
                                uint32_t width, uint32_t height,
                                uint32_t cv_pix_fmt, uint32_t flags);

/* Release all CVPixelBuffers owned or retained in `bank` and free the bank entry. */
int32_t blood_iosurf_free_bank(uint16_t bank);

/* Activate a preallocated slot for the token's `(bank, slot, gen)` without reallocation. */
int32_t blood_iosurf_activate(uint64_t token_bits);

/* Deactivate a preallocated slot after checking generation equality. */
int32_t blood_iosurf_deactivate(uint64_t token_bits);

#ifdef __APPLE__
/* Retain an external CVPixelBufferRef (e.g. SCK / AVCapture) under `token_bits`. */
int32_t blood_iosurf_bind_external(uint64_t token_bits, CVPixelBufferRef pb);

/* Return a CFRetained CVPixelBufferRef for an active `token_bits`, or NULL if stale/unbound.
 * Caller owns the returned reference and must call CFRelease(). */
CVPixelBufferRef blood_iosurf_copy_pixel_buffer(uint64_t token_bits);

/* Attach CoreVideo primaries, transfer, YCbCr matrix, and chroma location keys to `pb`. */
void blood_iosurf_apply_color_attachments(CVPixelBufferRef pb,
                                          uint32_t primaries,
                                          uint32_t transfer,
                                          uint32_t matrix,
                                          uint32_t chroma_site);
#endif

/* Safe alias helper for binding an existing active token's buffer into an external slot. */
int32_t blood_iosurf_alias_external(uint64_t dst_token_bits, uint64_t src_token_bits);

/* Unbind and release an external CVPixelBufferRef after verifying generation. */
int32_t blood_iosurf_unbind(uint64_t token_bits);

/* Apply CoreVideo color attachments to the active buffer identified by `token_bits`. */
int32_t blood_iosurf_set_color_attachments(uint64_t token_bits,
                                           uint32_t primaries,
                                           uint32_t transfer,
                                           uint32_t matrix,
                                           uint32_t chroma_site);

/* Return the kernel IOSurfaceID for an active `token_bits`, or 0 if stale/unbound. */
uint32_t blood_iosurf_get_id(uint64_t token_bits);

/* Create a Mach send right for the active IOSurface (0 on failure). Caller must deallocate. */
uint32_t blood_iosurf_create_mach_port(uint64_t token_bits);

/* Deallocate a Mach port returned by blood_iosurf_create_mach_port. */
int32_t blood_iosurf_deallocate_mach_port(uint32_t port);

/* Lookup an IOSurface via Mach port and return its IOSurfaceID (0 on failure). */
uint32_t blood_iosurf_lookup_mach_port(uint32_t port);

/* Query plane dimensions and bytes-per-row for an active token (plane 0 for chunky formats). */
int32_t blood_iosurf_plane_info(uint64_t token_bits, uint32_t plane,
                                uint32_t *out_w, uint32_t *out_h, uint32_t *out_bpr);

/* CPU readback of a single plane (tests / verification / snapshots). */
int32_t blood_iosurf_read_plane(uint64_t token_bits, uint32_t plane,
                                uint8_t *dst, size_t dst_len,
                                uint32_t *out_bpr, uint32_t *out_height);

/* CPU upload to a single plane (tests / verification). */
int32_t blood_iosurf_write_plane(uint64_t token_bits, uint32_t plane,
                                 const uint8_t *src, size_t src_len,
                                 uint32_t src_bpr);

/* Monotonic counter incremented on bank free, for downstream texture-cache invalidation. */
uint64_t blood_iosurf_bank_version(void);

#ifdef __cplusplus
}
#endif

#endif /* BLOOD_IOSURFACE_H */
