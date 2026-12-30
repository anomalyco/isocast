#include "blood_iosurface.h"

#include <CoreFoundation/CoreFoundation.h>
#include <CoreVideo/CoreVideo.h>
#include <IOSurface/IOSurface.h>
#include <mach/mach.h>
#include <os/lock.h>
#include <stdbool.h>
#include <stdatomic.h>
#include <string.h>

typedef struct {
    CVPixelBufferRef pb;
    uint32_t active_gen;
    uint8_t  owned_prealloc;
    uint8_t  external_bound;
} SlotEntry;

typedef struct {
    uint8_t   in_use;
    uint8_t   is_external;
    uint16_t  bank_id;
    uint16_t  slot_count;
    uint32_t  width;
    uint32_t  height;
    uint32_t  cv_pix_fmt;
    SlotEntry slots[BLOOD_IOSURF_MAX_SLOTS];
} BankEntry;

static os_unfair_lock g_lock = OS_UNFAIR_LOCK_INIT;
static BankEntry      g_banks[BLOOD_IOSURF_MAX_BANKS];
static atomic_uint_fast64_t g_bank_version = 1;

static inline uint16_t token_bank(uint64_t bits) {
    return (uint16_t)(bits >> 48);
}

static inline uint16_t token_slot(uint64_t bits) {
    return (uint16_t)((bits >> 32) & 0xFFFFu);
}

static inline uint32_t token_gen(uint64_t bits) {
    return (uint32_t)(bits & 0xFFFFFFFFu);
}

static BankEntry *find_bank_locked(uint16_t bank_id) {
    for (size_t i = 0; i < BLOOD_IOSURF_MAX_BANKS; i++) {
        if (g_banks[i].in_use && g_banks[i].bank_id == bank_id) {
            return &g_banks[i];
        }
    }
    return NULL;
}

static BankEntry *alloc_bank_entry_locked(uint16_t bank_id) {
    for (size_t i = 0; i < BLOOD_IOSURF_MAX_BANKS; i++) {
        if (!g_banks[i].in_use) {
            memset(&g_banks[i], 0, sizeof(BankEntry));
            g_banks[i].in_use = 1;
            g_banks[i].bank_id = bank_id;
            return &g_banks[i];
        }
    }
    return NULL;
}

static bool format_supports_metal(uint32_t cv_pix_fmt) {
    switch (cv_pix_fmt) {
        case kCVPixelFormatType_32BGRA:
        case kCVPixelFormatType_32RGBA:
        case kCVPixelFormatType_64RGBAHalf:
        case kCVPixelFormatType_ARGB2101010LEPacked:
        case kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange:
        case kCVPixelFormatType_420YpCbCr8BiPlanarFullRange:
        case kCVPixelFormatType_420YpCbCr10BiPlanarVideoRange:
        case kCVPixelFormatType_420YpCbCr10BiPlanarFullRange:
        case kCVPixelFormatType_422YpCbCr10BiPlanarVideoRange:
        case kCVPixelFormatType_422YpCbCr10BiPlanarFullRange:
        case kCVPixelFormatType_OneComponent8:
            return true;
        default:
            return false;
    }
}

static CFDictionaryRef create_pb_attrs(uint32_t cv_pix_fmt, uint32_t flags) {
    CFDictionaryRef empty_iosurf = CFDictionaryCreate(
        kCFAllocatorDefault, NULL, NULL, 0,
        &kCFTypeDictionaryKeyCallBacks, &kCFTypeDictionaryValueCallBacks);
    if (!empty_iosurf) return NULL;

    const void *keys[2];
    const void *vals[2];
    CFIndex count = 0;
    keys[count] = kCVPixelBufferIOSurfacePropertiesKey;
    vals[count] = empty_iosurf;
    count++;

    if ((flags & BLOOD_IOSURF_FLAG_NO_METAL) == 0u && format_supports_metal(cv_pix_fmt)) {
        keys[count] = kCVPixelBufferMetalCompatibilityKey;
        vals[count] = kCFBooleanTrue;
        count++;
    }

    CFDictionaryRef attrs = CFDictionaryCreate(
        kCFAllocatorDefault, keys, vals, count,
        &kCFTypeDictionaryKeyCallBacks, &kCFTypeDictionaryValueCallBacks);
    CFRelease(empty_iosurf);
    return attrs;
}

void blood_iosurf_apply_color_attachments(CVPixelBufferRef pb,
                                          uint32_t primaries,
                                          uint32_t transfer,
                                          uint32_t matrix,
                                          uint32_t chroma_site) {
    if (!pb) return;

    CFStringRef p_val = kCVImageBufferColorPrimaries_ITU_R_709_2;
    switch (primaries) {
        case BLOOD_COLOR_PRIMARIES_BT601:      p_val = kCVImageBufferColorPrimaries_SMPTE_C; break;
        case BLOOD_COLOR_PRIMARIES_DISPLAY_P3: p_val = kCVImageBufferColorPrimaries_P3_D65; break;
        case BLOOD_COLOR_PRIMARIES_BT2020:     p_val = kCVImageBufferColorPrimaries_ITU_R_2020; break;
        default:                               p_val = kCVImageBufferColorPrimaries_ITU_R_709_2; break;
    }
    CVBufferSetAttachment(pb, kCVImageBufferColorPrimariesKey, p_val, kCVAttachmentMode_ShouldPropagate);

    CFStringRef t_val = kCVImageBufferTransferFunction_ITU_R_709_2;
    switch (transfer) {
        case BLOOD_COLOR_TRANSFER_SRGB:   t_val = kCVImageBufferTransferFunction_sRGB; break;
        case BLOOD_COLOR_TRANSFER_PQ:     t_val = kCVImageBufferTransferFunction_SMPTE_ST_2084_PQ; break;
        case BLOOD_COLOR_TRANSFER_HLG:    t_val = kCVImageBufferTransferFunction_ITU_R_2100_HLG; break;
        case BLOOD_COLOR_TRANSFER_LINEAR: t_val = kCVImageBufferTransferFunction_Linear; break;
        default:                          t_val = kCVImageBufferTransferFunction_ITU_R_709_2; break;
    }
    CVBufferSetAttachment(pb, kCVImageBufferTransferFunctionKey, t_val, kCVAttachmentMode_ShouldPropagate);

    if (matrix != BLOOD_COLOR_MATRIX_RGB) {
        CFStringRef m_val = kCVImageBufferYCbCrMatrix_ITU_R_709_2;
        switch (matrix) {
            case BLOOD_COLOR_MATRIX_BT601:     m_val = kCVImageBufferYCbCrMatrix_ITU_R_601_4; break;
            case BLOOD_COLOR_MATRIX_BT2020NCL: m_val = kCVImageBufferYCbCrMatrix_ITU_R_2020; break;
            default:                           m_val = kCVImageBufferYCbCrMatrix_ITU_R_709_2; break;
        }
        CVBufferSetAttachment(pb, kCVImageBufferYCbCrMatrixKey, m_val, kCVAttachmentMode_ShouldPropagate);

        CFStringRef c_val = kCVImageBufferChromaLocation_Left;
        switch (chroma_site) {
            case BLOOD_COLOR_CHROMA_CENTER:   c_val = kCVImageBufferChromaLocation_Center; break;
            case BLOOD_COLOR_CHROMA_TOP_LEFT: c_val = kCVImageBufferChromaLocation_TopLeft; break;
            default:                          c_val = kCVImageBufferChromaLocation_Left; break;
        }
        CVBufferSetAttachment(pb, kCVImageBufferChromaLocationTopFieldKey, c_val, kCVAttachmentMode_ShouldPropagate);
        CVBufferSetAttachment(pb, kCVImageBufferChromaLocationBottomFieldKey, c_val, kCVAttachmentMode_ShouldPropagate);
    }
}

int32_t blood_iosurf_alloc_bank(uint16_t bank, uint16_t slots,
                                uint32_t width, uint32_t height,
                                uint32_t cv_pix_fmt, uint32_t flags) {
    if (slots == 0 || slots > BLOOD_IOSURF_MAX_SLOTS) return BLOOD_IOSURF_ERR_INVALID;

    bool external_only = (flags & BLOOD_IOSURF_FLAG_EXTERNAL) != 0u;
    if (!external_only && (width == 0 || height == 0 || cv_pix_fmt == 0)) {
        return BLOOD_IOSURF_ERR_INVALID;
    }

    CVPixelBufferRef allocated[BLOOD_IOSURF_MAX_SLOTS];
    memset(allocated, 0, sizeof(allocated));

    if (!external_only) {
        CFDictionaryRef attrs = create_pb_attrs(cv_pix_fmt, flags);
        if (!attrs) return BLOOD_IOSURF_ERR_ALLOC;

        for (uint16_t i = 0; i < slots; i++) {
            CVReturn rc = CVPixelBufferCreate(
                kCFAllocatorDefault, width, height, cv_pix_fmt, attrs, &allocated[i]);
            if (rc != kCVReturnSuccess || !allocated[i] || !CVPixelBufferGetIOSurface(allocated[i])) {
                if (allocated[i]) {
                    CVPixelBufferRelease(allocated[i]);
                    allocated[i] = NULL;
                }
                for (uint16_t j = 0; j < i; j++) {
                    if (allocated[j]) CVPixelBufferRelease(allocated[j]);
                }
                CFRelease(attrs);
                return BLOOD_IOSURF_ERR_ALLOC;
            }
        }
        CFRelease(attrs);
    }

    os_unfair_lock_lock(&g_lock);
    if (find_bank_locked(bank) != NULL) {
        os_unfair_lock_unlock(&g_lock);
        for (uint16_t i = 0; i < slots; i++) {
            if (allocated[i]) CVPixelBufferRelease(allocated[i]);
        }
        return BLOOD_IOSURF_ERR_IN_USE;
    }

    BankEntry *entry = alloc_bank_entry_locked(bank);
    if (!entry) {
        os_unfair_lock_unlock(&g_lock);
        for (uint16_t i = 0; i < slots; i++) {
            if (allocated[i]) CVPixelBufferRelease(allocated[i]);
        }
        return BLOOD_IOSURF_ERR_ALLOC;
    }

    entry->is_external = external_only ? 1 : 0;
    entry->slot_count = slots;
    entry->width = width;
    entry->height = height;
    entry->cv_pix_fmt = cv_pix_fmt;
    for (uint16_t i = 0; i < slots; i++) {
        entry->slots[i].pb = allocated[i];
        entry->slots[i].active_gen = 0;
        entry->slots[i].owned_prealloc = external_only ? 0 : 1;
        entry->slots[i].external_bound = 0;
    }
    os_unfair_lock_unlock(&g_lock);
    return BLOOD_IOSURF_OK;
}

int32_t blood_iosurf_free_bank(uint16_t bank) {
    CVPixelBufferRef to_release[BLOOD_IOSURF_MAX_SLOTS];
    memset(to_release, 0, sizeof(to_release));
    uint16_t count = 0;

    os_unfair_lock_lock(&g_lock);
    BankEntry *entry = find_bank_locked(bank);
    if (!entry) {
        os_unfair_lock_unlock(&g_lock);
        return BLOOD_IOSURF_ERR_STALE;
    }
    count = entry->slot_count;
    if (count > BLOOD_IOSURF_MAX_SLOTS) count = BLOOD_IOSURF_MAX_SLOTS;
    for (uint16_t i = 0; i < count; i++) {
        to_release[i] = entry->slots[i].pb;
    }
    memset(entry, 0, sizeof(BankEntry));
    atomic_fetch_add_explicit(&g_bank_version, 1, memory_order_release);
    os_unfair_lock_unlock(&g_lock);

    for (uint16_t i = 0; i < count; i++) {
        if (to_release[i]) CVPixelBufferRelease(to_release[i]);
    }
    return BLOOD_IOSURF_OK;
}

int32_t blood_iosurf_activate(uint64_t token_bits) {
    uint16_t bank = token_bank(token_bits);
    uint16_t slot = token_slot(token_bits);
    uint32_t gen  = token_gen(token_bits);
    if (gen == 0 || slot >= BLOOD_IOSURF_MAX_SLOTS) return BLOOD_IOSURF_ERR_INVALID;

    os_unfair_lock_lock(&g_lock);
    BankEntry *entry = find_bank_locked(bank);
    if (!entry || entry->is_external || slot >= entry->slot_count || !entry->slots[slot].pb) {
        os_unfair_lock_unlock(&g_lock);
        return BLOOD_IOSURF_ERR_STALE;
    }
    if (entry->slots[slot].active_gen != 0) {
        os_unfair_lock_unlock(&g_lock);
        return BLOOD_IOSURF_ERR_IN_USE;
    }
    entry->slots[slot].active_gen = gen;
    os_unfair_lock_unlock(&g_lock);
    return BLOOD_IOSURF_OK;
}

int32_t blood_iosurf_deactivate(uint64_t token_bits) {
    uint16_t bank = token_bank(token_bits);
    uint16_t slot = token_slot(token_bits);
    uint32_t gen  = token_gen(token_bits);
    if (gen == 0 || slot >= BLOOD_IOSURF_MAX_SLOTS) return BLOOD_IOSURF_ERR_INVALID;

    os_unfair_lock_lock(&g_lock);
    BankEntry *entry = find_bank_locked(bank);
    if (!entry || entry->is_external || slot >= entry->slot_count ||
        entry->slots[slot].active_gen != gen) {
        os_unfair_lock_unlock(&g_lock);
        return BLOOD_IOSURF_ERR_STALE;
    }
    entry->slots[slot].active_gen = 0;
    os_unfair_lock_unlock(&g_lock);
    return BLOOD_IOSURF_OK;
}

int32_t blood_iosurf_bind_external(uint64_t token_bits, CVPixelBufferRef pb) {
    uint16_t bank = token_bank(token_bits);
    uint16_t slot = token_slot(token_bits);
    uint32_t gen  = token_gen(token_bits);
    if (gen == 0 || slot >= BLOOD_IOSURF_MAX_SLOTS || !pb) return BLOOD_IOSURF_ERR_INVALID;

    CVPixelBufferRetain(pb);
    CVPixelBufferRef prev = NULL;

    os_unfair_lock_lock(&g_lock);
    BankEntry *entry = find_bank_locked(bank);
    if (!entry) {
        entry = alloc_bank_entry_locked(bank);
        if (!entry) {
            os_unfair_lock_unlock(&g_lock);
            CVPixelBufferRelease(pb);
            return BLOOD_IOSURF_ERR_ALLOC;
        }
        entry->is_external = 1;
        entry->slot_count = BLOOD_IOSURF_MAX_SLOTS;
    }
    if (!entry->is_external || slot >= entry->slot_count) {
        os_unfair_lock_unlock(&g_lock);
        CVPixelBufferRelease(pb);
        return BLOOD_IOSURF_ERR_IN_USE;
    }
    prev = entry->slots[slot].pb;
    entry->slots[slot].pb = pb;
    entry->slots[slot].active_gen = gen;
    entry->slots[slot].owned_prealloc = 0;
    entry->slots[slot].external_bound = 1;
    os_unfair_lock_unlock(&g_lock);

    if (prev) CVPixelBufferRelease(prev);
    return BLOOD_IOSURF_OK;
}

int32_t blood_iosurf_alias_external(uint64_t dst_token_bits, uint64_t src_token_bits) {
    CVPixelBufferRef pb = blood_iosurf_copy_pixel_buffer(src_token_bits);
    if (!pb) return BLOOD_IOSURF_ERR_STALE;
    int32_t rc = blood_iosurf_bind_external(dst_token_bits, pb);
    CVPixelBufferRelease(pb);
    return rc;
}

int32_t blood_iosurf_unbind(uint64_t token_bits) {
    uint16_t bank = token_bank(token_bits);
    uint16_t slot = token_slot(token_bits);
    uint32_t gen  = token_gen(token_bits);
    if (gen == 0 || slot >= BLOOD_IOSURF_MAX_SLOTS) return BLOOD_IOSURF_ERR_INVALID;

    CVPixelBufferRef prev = NULL;
    os_unfair_lock_lock(&g_lock);
    BankEntry *entry = find_bank_locked(bank);
    if (!entry || !entry->is_external || slot >= entry->slot_count ||
        !entry->slots[slot].external_bound || entry->slots[slot].active_gen != gen) {
        os_unfair_lock_unlock(&g_lock);
        return BLOOD_IOSURF_ERR_STALE;
    }
    prev = entry->slots[slot].pb;
    entry->slots[slot].pb = NULL;
    entry->slots[slot].active_gen = 0;
    entry->slots[slot].external_bound = 0;
    os_unfair_lock_unlock(&g_lock);

    if (prev) CVPixelBufferRelease(prev);
    return BLOOD_IOSURF_OK;
}

CVPixelBufferRef blood_iosurf_copy_pixel_buffer(uint64_t token_bits) {
    uint16_t bank = token_bank(token_bits);
    uint16_t slot = token_slot(token_bits);
    uint32_t gen  = token_gen(token_bits);
    if (gen == 0 || slot >= BLOOD_IOSURF_MAX_SLOTS) return NULL;

    CVPixelBufferRef out = NULL;
    os_unfair_lock_lock(&g_lock);
    BankEntry *entry = find_bank_locked(bank);
    if (entry && slot < entry->slot_count &&
        entry->slots[slot].active_gen == gen &&
        entry->slots[slot].pb != NULL) {
        out = entry->slots[slot].pb;
        CVPixelBufferRetain(out);
    }
    os_unfair_lock_unlock(&g_lock);
    return out;
}

int32_t blood_iosurf_set_color_attachments(uint64_t token_bits,
                                           uint32_t primaries,
                                           uint32_t transfer,
                                           uint32_t matrix,
                                           uint32_t chroma_site) {
    CVPixelBufferRef pb = blood_iosurf_copy_pixel_buffer(token_bits);
    if (!pb) return BLOOD_IOSURF_ERR_STALE;
    blood_iosurf_apply_color_attachments(pb, primaries, transfer, matrix, chroma_site);
    CVPixelBufferRelease(pb);
    return BLOOD_IOSURF_OK;
}

uint32_t blood_iosurf_get_id(uint64_t token_bits) {
    CVPixelBufferRef pb = blood_iosurf_copy_pixel_buffer(token_bits);
    if (!pb) return 0u;
    IOSurfaceRef surf = CVPixelBufferGetIOSurface(pb);
    uint32_t id = surf ? (uint32_t)IOSurfaceGetID(surf) : 0u;
    CVPixelBufferRelease(pb);
    return id;
}

uint32_t blood_iosurf_create_mach_port(uint64_t token_bits) {
    CVPixelBufferRef pb = blood_iosurf_copy_pixel_buffer(token_bits);
    if (!pb) return 0u;
    IOSurfaceRef surf = CVPixelBufferGetIOSurface(pb);
    mach_port_t port = surf ? IOSurfaceCreateMachPort(surf) : MACH_PORT_NULL;
    CVPixelBufferRelease(pb);
    return (uint32_t)port;
}

int32_t blood_iosurf_deallocate_mach_port(uint32_t port) {
    if (port == 0u) return BLOOD_IOSURF_ERR_INVALID;
    kern_return_t kr = mach_port_deallocate(mach_task_self(), (mach_port_t)port);
    return (kr == KERN_SUCCESS) ? BLOOD_IOSURF_OK : BLOOD_IOSURF_ERR_INVALID;
}

uint32_t blood_iosurf_lookup_mach_port(uint32_t port) {
    if (port == 0u) return 0u;
    IOSurfaceRef surf = IOSurfaceLookupFromMachPort((mach_port_t)port);
    if (!surf) return 0u;
    uint32_t id = (uint32_t)IOSurfaceGetID(surf);
    CFRelease(surf);
    return id;
}

static bool query_plane_geom(CVPixelBufferRef pb, uint32_t plane,
                             size_t *out_w, size_t *out_h, size_t *out_bpr) {
    size_t planes = CVPixelBufferGetPlaneCount(pb);
    if (planes == 0) {
        if (plane != 0) return false;
        *out_w = CVPixelBufferGetWidth(pb);
        *out_h = CVPixelBufferGetHeight(pb);
        *out_bpr = CVPixelBufferGetBytesPerRow(pb);
        return true;
    }
    if ((size_t)plane >= planes) return false;
    *out_w = CVPixelBufferGetWidthOfPlane(pb, plane);
    *out_h = CVPixelBufferGetHeightOfPlane(pb, plane);
    *out_bpr = CVPixelBufferGetBytesPerRowOfPlane(pb, plane);
    return true;
}

int32_t blood_iosurf_plane_info(uint64_t token_bits, uint32_t plane,
                                uint32_t *out_w, uint32_t *out_h, uint32_t *out_bpr) {
    if (!out_w || !out_h || !out_bpr) return BLOOD_IOSURF_ERR_INVALID;
    CVPixelBufferRef pb = blood_iosurf_copy_pixel_buffer(token_bits);
    if (!pb) return BLOOD_IOSURF_ERR_STALE;
    size_t w = 0, h = 0, bpr = 0;
    bool ok = query_plane_geom(pb, plane, &w, &h, &bpr);
    CVPixelBufferRelease(pb);
    if (!ok) return BLOOD_IOSURF_ERR_RANGE;
    *out_w = (uint32_t)w;
    *out_h = (uint32_t)h;
    *out_bpr = (uint32_t)bpr;
    return BLOOD_IOSURF_OK;
}

int32_t blood_iosurf_read_plane(uint64_t token_bits, uint32_t plane,
                                uint8_t *dst, size_t dst_len,
                                uint32_t *out_bpr, uint32_t *out_height) {
    if (!out_bpr || !out_height) return BLOOD_IOSURF_ERR_INVALID;
    CVPixelBufferRef pb = blood_iosurf_copy_pixel_buffer(token_bits);
    if (!pb) return BLOOD_IOSURF_ERR_STALE;

    size_t w = 0, h = 0, bpr = 0;
    if (!query_plane_geom(pb, plane, &w, &h, &bpr)) {
        CVPixelBufferRelease(pb);
        return BLOOD_IOSURF_ERR_RANGE;
    }
    if (h > 0 && bpr > SIZE_MAX / h) {
        CVPixelBufferRelease(pb);
        return BLOOD_IOSURF_ERR_RANGE;
    }
    size_t total = bpr * h;
    if (total > dst_len || (total > 0 && !dst)) {
        *out_bpr = (uint32_t)bpr;
        *out_height = (uint32_t)h;
        CVPixelBufferRelease(pb);
        return BLOOD_IOSURF_ERR_RANGE;
    }

    if (CVPixelBufferLockBaseAddress(pb, kCVPixelBufferLock_ReadOnly) != kCVReturnSuccess) {
        CVPixelBufferRelease(pb);
        return BLOOD_IOSURF_ERR_ALLOC;
    }
    const uint8_t *src = (CVPixelBufferGetPlaneCount(pb) == 0)
        ? (const uint8_t *)CVPixelBufferGetBaseAddress(pb)
        : (const uint8_t *)CVPixelBufferGetBaseAddressOfPlane(pb, plane);
    int32_t rc = BLOOD_IOSURF_OK;
    if (!src && total > 0) {
        rc = BLOOD_IOSURF_ERR_ALLOC;
    } else if (total > 0) {
        memcpy(dst, src, total);
    }
    CVPixelBufferUnlockBaseAddress(pb, kCVPixelBufferLock_ReadOnly);
    CVPixelBufferRelease(pb);
    *out_bpr = (uint32_t)bpr;
    *out_height = (uint32_t)h;
    return rc;
}

int32_t blood_iosurf_write_plane(uint64_t token_bits, uint32_t plane,
                                 const uint8_t *src, size_t src_len,
                                 uint32_t src_bpr) {
    if (src_bpr == 0) return BLOOD_IOSURF_ERR_INVALID;
    CVPixelBufferRef pb = blood_iosurf_copy_pixel_buffer(token_bits);
    if (!pb) return BLOOD_IOSURF_ERR_STALE;

    size_t w = 0, h = 0, dst_bpr = 0;
    if (!query_plane_geom(pb, plane, &w, &h, &dst_bpr)) {
        CVPixelBufferRelease(pb);
        return BLOOD_IOSURF_ERR_RANGE;
    }
    size_t sbpr = (size_t)src_bpr;
    if ((h > 0 && sbpr > SIZE_MAX / h) || sbpr * h > src_len || (h > 0 && !src)) {
        CVPixelBufferRelease(pb);
        return BLOOD_IOSURF_ERR_RANGE;
    }

    if (CVPixelBufferLockBaseAddress(pb, 0) != kCVReturnSuccess) {
        CVPixelBufferRelease(pb);
        return BLOOD_IOSURF_ERR_ALLOC;
    }
    uint8_t *dst = (CVPixelBufferGetPlaneCount(pb) == 0)
        ? (uint8_t *)CVPixelBufferGetBaseAddress(pb)
        : (uint8_t *)CVPixelBufferGetBaseAddressOfPlane(pb, plane);
    int32_t rc = BLOOD_IOSURF_OK;
    if (!dst && h > 0) {
        rc = BLOOD_IOSURF_ERR_ALLOC;
    } else {
        size_t copy_w = (sbpr < dst_bpr) ? sbpr : dst_bpr;
        for (size_t row = 0; row < h; row++) {
            memcpy(dst + row * dst_bpr, src + row * sbpr, copy_w);
        }
    }
    CVPixelBufferUnlockBaseAddress(pb, 0);
    CVPixelBufferRelease(pb);
    return rc;
}

uint64_t blood_iosurf_bank_version(void) {
    return (uint64_t)atomic_load_explicit(&g_bank_version, memory_order_acquire);
}
