// Mach-port IOSurface ring fetch and generational surface handle table.
// Matches crates/isocast-surfaces/src/mac.rs wire format with strict
// msgh_size and descriptor validation, zero port leaks, and once-per-surface
// color-space tagging.
#if !__has_feature(objc_arc)
#error "surface_mac.m requires -fobjc-arc"
#endif

#include "projector_mac.h"

#import <CoreFoundation/CoreFoundation.h>
#import <CoreGraphics/CoreGraphics.h>
#import <CoreVideo/CoreVideo.h>
#include <mach/mach.h>
#include <servers/bootstrap.h>
#include <string.h>

enum {
    ISOPROJ_MSG_REQUEST = 0x1500ca51,
    ISOPROJ_MSG_REPLY = 0x1500ca52,
    ISOPROJ_MSG_REFUSED = 0x1500ca53,
};

enum {
    FMT_RGBA = 0x52474241u, // 'RGBA'
    FMT_BGRA = 0x42475241u, // 'BGRA'
    FMT_420V = 0x34323076u, // '420v'
    FMT_420F = 0x34323066u, // '420f'
    FMT_X420 = 0x78343230u, // 'x420'
};

typedef struct {
    mach_msg_header_t header;
    uint8_t token[16];
} IsoRequest;

typedef struct {
    mach_msg_header_t header;
    mach_msg_body_t body;
    mach_msg_port_descriptor_t ports[ISOPROJ_MAX_SLOTS];
} IsoReply;

typedef struct {
    IsoReply reply;
    mach_msg_trailer_t trailer;
    uint8_t spare[64];
} IsoReplyBuf;

_Static_assert(sizeof(IsoRequest) == sizeof(mach_msg_header_t) + 16, "IsoRequest layout");
_Static_assert(offsetof(IsoReply, ports) == sizeof(mach_msg_header_t) + sizeof(mach_msg_body_t), "IsoReply layout");

typedef struct {
    IOSurfaceRef ref;
    uint32_t gen;
} SurfaceSlot;

static SurfaceSlot g_slots[ISOPROJ_MAX_SURFACES];
static uint32_t g_live_count = 0;
static uint32_t g_next_scan = 0;

static char g_svc_name[256];
static mach_port_t g_svc_port = MACH_PORT_NULL;

static CFPropertyListRef g_srgb_plist = NULL;
static CFPropertyListRef g_p3_plist = NULL;
static CFDictionaryRef g_ycbcr_709 = NULL;
static CFDictionaryRef g_ycbcr_p3 = NULL;

static CFPropertyListRef rgb_colorspace_plist(uint32_t cs) {
    CFPropertyListRef *slot = (cs == ISOPROJ_CS_P3) ? &g_p3_plist : &g_srgb_plist;
    if (*slot != NULL) return *slot;
    CFStringRef name = (cs == ISOPROJ_CS_P3) ? kCGColorSpaceDisplayP3 : kCGColorSpaceSRGB;
    CGColorSpaceRef space = CGColorSpaceCreateWithName(name);
    if (!space) return NULL;
    *slot = CGColorSpaceCopyPropertyList(space);
    CGColorSpaceRelease(space);
    return *slot;
}

static CFDictionaryRef ycbcr_tags(uint32_t cs) {
    CFDictionaryRef *slot = (cs == ISOPROJ_CS_P3) ? &g_ycbcr_p3 : &g_ycbcr_709;
    if (*slot != NULL) return *slot;
    const void *keys[3] = {
        kCVImageBufferColorPrimariesKey,
        kCVImageBufferTransferFunctionKey,
        kCVImageBufferYCbCrMatrixKey,
    };
    const void *vals[3] = {
        (cs == ISOPROJ_CS_P3) ? kCVImageBufferColorPrimaries_P3_D65 : kCVImageBufferColorPrimaries_ITU_R_709_2,
        kCVImageBufferTransferFunction_ITU_R_709_2,
        kCVImageBufferYCbCrMatrix_ITU_R_709_2,
    };
    *slot = CFDictionaryCreate(kCFAllocatorDefault, keys, vals, 3,
                               &kCFTypeDictionaryKeyCallBacks,
                               &kCFTypeDictionaryValueCallBacks);
    return *slot;
}

static bool validate_and_tag(IOSurfaceRef s, uint32_t cs, uint32_t *out_w, uint32_t *out_h, uint32_t *out_fmt) {
    size_t w = IOSurfaceGetWidth(s);
    size_t h = IOSurfaceGetHeight(s);
    if (w == 0 || h == 0 || w > ISOPROJ_MAX_SIDE || h > ISOPROJ_MAX_SIDE) return false;
    OSType fmt = IOSurfaceGetPixelFormat(s);
    size_t planes = IOSurfaceGetPlaneCount(s);
    bool is_rgb = (fmt == FMT_RGBA || fmt == FMT_BGRA);
    bool is_yuv = (fmt == FMT_420V || fmt == FMT_420F || fmt == FMT_X420);
    if (is_rgb) {
        if (planes > 1) return false;
        CFTypeRef existing = IOSurfaceCopyValue(s, kIOSurfaceColorSpace);
        if (existing) {
            CFRelease(existing);
        } else {
            CFTypeRef icc = IOSurfaceCopyValue(s, kIOSurfaceICCProfile);
            if (icc) {
                CFRelease(icc);
            } else {
                CFPropertyListRef pl = rgb_colorspace_plist(cs);
                if (pl) IOSurfaceSetValue(s, kIOSurfaceColorSpace, pl);
            }
        }
    } else if (is_yuv) {
        if (planes != 2) return false;
        CFTypeRef existing = IOSurfaceCopyValue(s, kCVImageBufferYCbCrMatrixKey);
        if (existing) {
            CFRelease(existing);
        } else {
            CFDictionaryRef tags = ycbcr_tags(cs);
            if (tags) IOSurfaceSetValues(s, tags);
        }
    } else {
        return false;
    }
    *out_w = (uint32_t)w;
    *out_h = (uint32_t)h;
    *out_fmt = (uint32_t)fmt;
    return true;
}

void isoproj_surface_invalidate_service(void) {
    if (g_svc_port != MACH_PORT_NULL) {
        mach_port_deallocate(mach_task_self(), g_svc_port);
        g_svc_port = MACH_PORT_NULL;
    }
    g_svc_name[0] = '\0';
}

static bool lookup_service(const char *svc, bool *was_cached) {
    if (g_svc_port != MACH_PORT_NULL && strcmp(g_svc_name, svc) == 0) {
        *was_cached = true;
        return true;
    }
    isoproj_surface_invalidate_service();
    *was_cached = false;
    mach_port_t port = MACH_PORT_NULL;
    kern_return_t kr = bootstrap_look_up(bootstrap_port, svc, &port);
    if (kr != KERN_SUCCESS || !MACH_PORT_VALID(port)) {
        if (port != MACH_PORT_NULL) mach_port_deallocate(mach_task_self(), port);
        return false;
    }
    size_t n = strlen(svc);
    memcpy(g_svc_name, svc, n + 1);
    g_svc_port = port;
    return true;
}

static uint32_t alloc_handle(IOSurfaceRef ref) {
    for (uint32_t i = 0; i < ISOPROJ_MAX_SURFACES; i++) {
        uint32_t idx = (g_next_scan + i) % ISOPROJ_MAX_SURFACES;
        if (g_slots[idx].ref == NULL) {
            uint32_t gen = (g_slots[idx].gen + 1u) & 0xFFFFu;
            if (gen == 0) gen = 1;
            g_slots[idx].gen = gen;
            g_slots[idx].ref = ref;
            g_live_count++;
            g_next_scan = (idx + 1u) % ISOPROJ_MAX_SURFACES;
            return (gen << 16) | (idx + 1u);
        }
    }
    return 0;
}

IOSurfaceRef isoproj_surface_borrow(uint32_t handle) {
    if (handle == 0) return NULL;
    uint32_t idx1 = handle & 0xFFFFu;
    uint32_t gen = handle >> 16;
    if (idx1 == 0 || idx1 > ISOPROJ_MAX_SURFACES) return NULL;
    SurfaceSlot *s = &g_slots[idx1 - 1u];
    return (s->ref != NULL && s->gen == gen) ? s->ref : NULL;
}

uint32_t isoproj_surface_in_use(uint32_t handle) {
    IOSurfaceRef ref = isoproj_surface_borrow(handle);
    if (!ref) return 0;
    return IOSurfaceIsInUse(ref) ? 1u : 0u;
}

void isoproj_surface_release(uint32_t handle) {
    if (handle == 0) return;
    uint32_t idx1 = handle & 0xFFFFu;
    uint32_t gen = handle >> 16;
    if (idx1 == 0 || idx1 > ISOPROJ_MAX_SURFACES) return;
    SurfaceSlot *s = &g_slots[idx1 - 1u];
    if (s->ref != NULL && s->gen == gen) {
        IOSurfaceRef ref = s->ref;
        s->ref = NULL;
        g_live_count--;
        CFRelease(ref);
    }
}

uint32_t isoproj_surface_live_count(void) {
    return g_live_count;
}

void isoproj_surface_shutdown(void) {
    for (uint32_t i = 0; i < ISOPROJ_MAX_SURFACES; i++) {
        if (g_slots[i].ref != NULL) {
            CFRelease(g_slots[i].ref);
            g_slots[i].ref = NULL;
        }
    }
    g_live_count = 0;
    isoproj_surface_invalidate_service();
    if (g_srgb_plist) { CFRelease(g_srgb_plist); g_srgb_plist = NULL; }
    if (g_p3_plist) { CFRelease(g_p3_plist); g_p3_plist = NULL; }
    if (g_ycbcr_709) { CFRelease(g_ycbcr_709); g_ycbcr_709 = NULL; }
    if (g_ycbcr_p3) { CFRelease(g_ycbcr_p3); g_ycbcr_p3 = NULL; }
}

static mach_msg_return_t send_request(mach_port_t server, mach_port_t reply_port,
                                      const uint8_t *token, uint32_t timeout_ms) {
    IsoRequest req;
    memset(&req, 0, sizeof(req));
    req.header.msgh_bits = MACH_MSGH_BITS(MACH_MSG_TYPE_COPY_SEND, MACH_MSG_TYPE_MAKE_SEND_ONCE);
    req.header.msgh_size = (mach_msg_size_t)sizeof(req);
    req.header.msgh_remote_port = server;
    req.header.msgh_local_port = reply_port;
    req.header.msgh_voucher_port = MACH_PORT_NULL;
    req.header.msgh_id = ISOPROJ_MSG_REQUEST;
    memcpy(req.token, token, 16);
    return mach_msg(&req.header, MACH_SEND_MSG | MACH_SEND_TIMEOUT,
                    (mach_msg_size_t)sizeof(req), 0, MACH_PORT_NULL,
                    timeout_ms, MACH_PORT_NULL);
}

int32_t isoproj_surface_fetch_ring(
    const uint8_t *service, size_t service_len,
    const uint8_t *token, size_t token_len,
    uint32_t expected_slots,
    uint32_t color_space,
    uint32_t timeout_ms,
    uint32_t *out_handles, size_t out_handles_len,
    uint32_t *out_meta, size_t out_meta_len)
{
    if (!service || service_len == 0 || service_len >= sizeof(g_svc_name)) return ISOPROJ_FETCH_IO;
    if (memchr(service, '\0', service_len) != NULL) return ISOPROJ_FETCH_IO;
    if (!token || token_len != 16) return ISOPROJ_FETCH_IO;
    if (expected_slots == 0 || expected_slots > ISOPROJ_MAX_SLOTS) return ISOPROJ_FETCH_IO;
    if (!out_handles || out_handles_len < expected_slots) return ISOPROJ_FETCH_IO;
    if (!out_meta || out_meta_len < 3) return ISOPROJ_FETCH_IO;
    if (ISOPROJ_MAX_SURFACES - g_live_count < expected_slots) return ISOPROJ_FETCH_TABLE_FULL;
    if (timeout_ms == 0) timeout_ms = 1;

    char svc[256];
    memcpy(svc, service, service_len);
    svc[service_len] = '\0';

    bool was_cached = false;
    if (!lookup_service(svc, &was_cached)) return ISOPROJ_FETCH_LOOKUP;

    mach_port_t reply_port = MACH_PORT_NULL;
    if (mach_port_allocate(mach_task_self(), MACH_PORT_RIGHT_RECEIVE, &reply_port) != KERN_SUCCESS) {
        return ISOPROJ_FETCH_IO;
    }

    int32_t rc = ISOPROJ_FETCH_OK;
    mach_msg_return_t mr = send_request(g_svc_port, reply_port, token, timeout_ms);
    if (mr == MACH_SEND_INVALID_DEST && was_cached) {
        isoproj_surface_invalidate_service();
        if (!lookup_service(svc, &was_cached)) {
            rc = ISOPROJ_FETCH_LOOKUP;
            goto done_port;
        }
        mr = send_request(g_svc_port, reply_port, token, timeout_ms);
    }
    if (mr == MACH_SEND_TIMED_OUT) { rc = ISOPROJ_FETCH_TIMEOUT; goto done_port; }
    if (mr != MACH_MSG_SUCCESS) {
        if (mr == MACH_SEND_INVALID_DEST) isoproj_surface_invalidate_service();
        rc = ISOPROJ_FETCH_IO;
        goto done_port;
    }

    IsoReplyBuf buf;
    memset(&buf, 0, sizeof(buf));
    mr = mach_msg(&buf.reply.header, MACH_RCV_MSG | MACH_RCV_TIMEOUT,
                  0, (mach_msg_size_t)sizeof(buf), reply_port,
                  timeout_ms, MACH_PORT_NULL);
    if (mr == MACH_RCV_TIMED_OUT) { rc = ISOPROJ_FETCH_TIMEOUT; goto done_port; }
    if (mr != MACH_MSG_SUCCESS) { rc = ISOPROJ_FETCH_IO; goto done_port; }

    mach_msg_header_t hdr = buf.reply.header;
    bool complex = (hdr.msgh_bits & MACH_MSGH_BITS_COMPLEX) != 0;
    if (hdr.msgh_id == ISOPROJ_MSG_REFUSED) {
        if (complex || hdr.msgh_remote_port != MACH_PORT_NULL) {
            mach_msg_destroy(&buf.reply.header);
        }
        rc = ISOPROJ_FETCH_REFUSED;
        goto done_port;
    }

    const size_t min_size = sizeof(mach_msg_header_t) + sizeof(mach_msg_body_t);
    if (hdr.msgh_id != ISOPROJ_MSG_REPLY || !complex || (size_t)hdr.msgh_size < min_size) {
        mach_msg_destroy(&buf.reply.header);
        rc = ISOPROJ_FETCH_BAD_REPLY;
        goto done_port;
    }

    uint32_t count = buf.reply.body.msgh_descriptor_count;
    if (count != expected_slots || count > ISOPROJ_MAX_SLOTS) {
        mach_msg_destroy(&buf.reply.header);
        rc = ISOPROJ_FETCH_BAD_REPLY;
        goto done_port;
    }

    size_t want_size = min_size + (size_t)count * sizeof(mach_msg_port_descriptor_t);
    if ((size_t)hdr.msgh_size != want_size) {
        mach_msg_destroy(&buf.reply.header);
        rc = ISOPROJ_FETCH_BAD_REPLY;
        goto done_port;
    }

    // Validate every descriptor in order before consuming any right so a
    // non-port descriptor (different stride) is never misread.
    for (uint32_t i = 0; i < count; i++) {
        mach_msg_port_descriptor_t d = buf.reply.ports[i];
        if (d.type != MACH_MSG_PORT_DESCRIPTOR ||
            d.disposition != MACH_MSG_TYPE_PORT_SEND ||
            !MACH_PORT_VALID(d.name)) {
            mach_msg_destroy(&buf.reply.header);
            rc = ISOPROJ_FETCH_BAD_REPLY;
            goto done_port;
        }
    }

    IOSurfaceRef refs[ISOPROJ_MAX_SLOTS] = { NULL };
    uint32_t w0 = 0, h0 = 0, fmt0 = 0;
    for (uint32_t i = 0; i < count; i++) {
        IOSurfaceRef s = IOSurfaceLookupFromMachPort(buf.reply.ports[i].name);
        if (!s) { rc = ISOPROJ_FETCH_OPEN_FAIL; break; }
        refs[i] = s;
        uint32_t w = 0, h = 0, fmt = 0;
        if (!validate_and_tag(s, color_space, &w, &h, &fmt)) {
            rc = ISOPROJ_FETCH_BAD_FORMAT;
            break;
        }
        if (i == 0) { w0 = w; h0 = h; fmt0 = fmt; }
        else if (w != w0 || h != h0 || fmt != fmt0) { rc = ISOPROJ_FETCH_BAD_FORMAT; break; }
    }

    // Releases every received send right and any unexpected remote port,
    // without touching msgh_local_port (reply_port).
    mach_msg_destroy(&buf.reply.header);

    if (rc != ISOPROJ_FETCH_OK) {
        for (uint32_t i = 0; i < count; i++) {
            if (refs[i]) CFRelease(refs[i]);
        }
        goto done_port;
    }

    for (uint32_t i = 0; i < count; i++) {
        out_handles[i] = alloc_handle(refs[i]);
    }
    out_meta[0] = w0;
    out_meta[1] = h0;
    out_meta[2] = fmt0;

done_port:
    mach_port_mod_refs(mach_task_self(), reply_port, MACH_PORT_RIGHT_RECEIVE, -1);
    return rc;
}
