#define _GNU_SOURCE
#define PACKET_BANK 0x5641
#define LEAF(name) blood_vaapi_##name
#include "../../../frame/dmabuf/include/blood_video_queue.h"

#include <dlfcn.h>
#include <fcntl.h>
#include <stdio.h>
#include <sys/stat.h>
#include <sys/sysmacros.h>
#include <time.h>
#include <unistd.h>
#include <va/va.h>
#include <va/va_drm.h>
#include <va/va_drmcommon.h>
#include <va/va_enc_h264.h>
#include <va/va_enc_hevc.h>

/* Keep the installed libva ABI as the only declaration of each function. */
#define VA_FUNCTIONS(X) \
    X(Initialize) X(Terminate) X(MaxNumEntrypoints) X(QueryConfigEntrypoints) \
    X(GetConfigAttributes) X(CreateConfig) X(DestroyConfig) X(CreateContext) X(DestroyContext) \
    X(CreateSurfaces) X(DestroySurfaces) X(DeriveImage) X(CreateImage) X(DestroyImage) \
    X(MaxNumImageFormats) X(QueryImageFormats) X(PutImage) X(CreateBuffer) X(DestroyBuffer) \
    X(MapBuffer) X(UnmapBuffer) X(BeginPicture) X(RenderPicture) X(EndPicture) \
    X(QuerySurfaceStatus) X(SyncSurface) X(SetErrorCallback) X(SetInfoCallback)

static struct {
#define DECLARE(f) __typeof__(&va##f) f;
    VA_FUNCTIONS(DECLARE)
#undef DECLARE
    __typeof__(&vaQueryVendorString) QueryVendorString;
#if VA_CHECK_VERSION(1, 1, 0)
    __typeof__(&vaSetDriverName) SetDriverName;
#endif
#if VA_CHECK_VERSION(1, 10, 0)
    __typeof__(&vaGetDisplayAttributes) GetDisplayAttributes;
    __typeof__(&vaExportSurfaceHandle) ExportSurfaceHandle;
    __typeof__(&vaCopy) Copy;
#endif
    __typeof__(&vaGetDisplayDRM) GetDisplayDRM;
} va;
static pthread_once_t once = PTHREAD_ONCE_INIT;
static bool available;

static void *open_va_lib(const char *soname, const char *nix_path) {
    void *h = dlopen(soname, RTLD_NOW | RTLD_LOCAL);
    if (!h) h = dlopen(nix_path, RTLD_NOW | RTLD_LOCAL);
    return h;
}

static void load(void) {
    /* NixOS exposes graphics libraries under /run/opengl-driver/lib, which is
     * outside glibc's default search path unless added to LD_LIBRARY_PATH. */
    void *lib = open_va_lib("libva.so.2", "/run/opengl-driver/lib/libva.so.2");
    void *drm = open_va_lib("libva-drm.so.2", "/run/opengl-driver/lib/libva-drm.so.2");
    if (!lib || !drm) return;
#define LOAD(f) if (!(va.f = dlsym(lib, "va" #f))) return;
    VA_FUNCTIONS(LOAD)
#undef LOAD
    va.QueryVendorString = dlsym(lib, "vaQueryVendorString");
#if VA_CHECK_VERSION(1, 1, 0)
    va.SetDriverName = dlsym(lib, "vaSetDriverName");
#endif
#if VA_CHECK_VERSION(1, 10, 0)
    va.GetDisplayAttributes = dlsym(lib, "vaGetDisplayAttributes");
    va.ExportSurfaceHandle = dlsym(lib, "vaExportSurfaceHandle");
    va.Copy = dlsym(lib, "vaCopy");
#endif
    va.GetDisplayDRM = dlsym(drm, "vaGetDisplayDRM");
    available = va.GetDisplayDRM != NULL;
}

enum { RING = 4, RECON = RING + 1, PARAMS = 20 };
enum { AVC_BRC = 64, HEVC_BRC = 128 };
enum { SKIP_NONE = 0, SKIP_GEN8_IHD = 1 };
enum {
    STEP_NONE, STEP_IMPORT, STEP_UPLOAD, STEP_PARAMS, STEP_BEGIN, STEP_RENDER,
    STEP_END, STEP_QUERY, STEP_SYNC, STEP_MAP, STEP_CODED, STEP_ENQUEUE, STEP_UNMAP
};
enum {
    DIAG_HAS_CODED = 1u << 0, DIAG_HAS_SIZES = 1u << 1, DIAG_HAS_FEATURES = 1u << 2,
    DIAG_LOW_DELAY_B = 1u << 3, DIAG_AMP = 1u << 4, DIAG_SAO = 1u << 5,
    DIAG_CU_QP_DELTA = 1u << 6, DIAG_SMOOTHING = 1u << 7, DIAG_BAD_SEG = 1u << 8,
    DIAG_NALS_MORE = 1u << 9, DIAG_MAX_NALS = 16
};
typedef struct {
    uint32_t step, frame, entry, packed, ctu, flags;
    uint32_t coded_w, coded_h, segments, seg_status, bit_offset, coded_bytes;
    uint32_t nal_count;
} Diag;

enum { UPLOAD_NONE, UPLOAD_DERIVE, UPLOAD_PUT, UPLOAD_COPY, UPLOAD_PRIME };
typedef struct {
    uint64_t upload_ns, submit_ns, wait_ns;
    uint32_t submitted, retired, upload_mode, reserved;
} Timing;

static uint64_t now_ns(void) {
    struct timespec ts;
    if (clock_gettime(CLOCK_MONOTONIC, &ts)) return 0;
    return (uint64_t)ts.tv_sec * 1000000000u + (uint64_t)ts.tv_nsec;
}

static uint64_t elapsed_ns(uint64_t start) {
    uint64_t end = now_ns();
    return start && end > start ? end - start : 0;
}

typedef struct {
    VASurfaceID target;
    VABufferID coded;
    VABufferID buffers[PARAMS];
    unsigned count;
    bool external;
    Input in;
} Job;

typedef struct {
    int fd;
    VADisplay display;
    VAConfigID config;
    VAContextID context;
    VAProfile profile;
    VAEntrypoint entry;
    unsigned format, packed, frame_num, idr_id, head;
    unsigned width, height, ctu_log2, min_cb, min_tb, max_tb, depth_inter, depth_intra;
    bool amp, smoothing, sao, cu_qp_delta, low_delay_b;
    bool allocated, retune, no_copy, copy_verified;
    Diag diag;
    Timing timing;
    uint8_t first_nals[DIAG_MAX_NALS];
    VASurfaceID staging;
    VASurfaceID surfaces[RING + RECON];
    Job jobs[RING];
} Driver;

static VAProfile profile(const Settings *c) {
    if (c->codec == HEVC) return c->format == BLOOD_DRM_P010 ? VAProfileHEVCMain10 : VAProfileHEVCMain;
    if (c->profile == 66) return VAProfileH264ConstrainedBaseline;
    return c->profile == 77 ? VAProfileH264Main : VAProfileH264High;
}

static uint32_t attr(Driver *d, VAConfigAttribType type) {
    VAConfigAttrib a = { .type = type };
    if (va.GetConfigAttributes(d->display, d->profile, d->entry, &a, 1)) return VA_ATTRIB_NOT_SUPPORTED;
    return a.value;
}

static uint32_t rc_mode(const Settings *c) {
    return c->mode == CQP ? VA_RC_CQP : c->mode == VBR ? VA_RC_VBR : VA_RC_CBR;
}

static pthread_mutex_t info_lock = PTHREAD_MUTEX_INITIALIZER;
static char last_vendor[256];
static uint32_t last_skip_reason;
/* Per-process (codec, entrypoint) masks for CBR/VBR: drivers such as Intel iHD
 * on xe without HuC firmware advertise VA_RC_CBR | VA_RC_VBR on EncSliceLP and
 * then fail frame 0 with VA_STATUS_ERROR_ENCODING_ERROR (24). Once blocked,
 * discover() hides CBR/VBR for that pair while keeping CQP available. */
static uint32_t brc_blocked;
static uint32_t brc_verified;

static uint32_t brc_bit(uint32_t codec, VAEntrypoint entry) {
    if (codec != AVC && codec != HEVC) return 0;
    if (entry != VAEntrypointEncSlice && entry != VAEntrypointEncSliceLP) return 0;
    unsigned idx = (codec == HEVC ? 2u : 0u) | (entry == VAEntrypointEncSliceLP ? 1u : 0u);
    return 1u << idx;
}

static bool is_brc_blocked(uint32_t codec, VAEntrypoint entry) {
    uint32_t bit = brc_bit(codec, entry);
    if (!bit) return false;
    pthread_mutex_lock(&info_lock);
    bool hit = (brc_blocked & bit) != 0;
    pthread_mutex_unlock(&info_lock);
    return hit;
}

static void mark_brc_verified(uint32_t codec, VAEntrypoint entry) {
    uint32_t bit = brc_bit(codec, entry);
    if (!bit) return;
    pthread_mutex_lock(&info_lock);
    brc_verified |= bit;
    pthread_mutex_unlock(&info_lock);
}

static void mark_brc_blocked(uint32_t codec, VAEntrypoint entry) {
    uint32_t bit = brc_bit(codec, entry);
    if (!bit) return;
    pthread_mutex_lock(&info_lock);
    /* Never disable BRC once this pair has retired a valid CBR/VBR frame in
     * this process, so mid-stream recovery stays on VA-API. */
    if (!(brc_verified & bit)) brc_blocked |= bit;
    pthread_mutex_unlock(&info_lock);
}

static void copy_cstr(char *dst, size_t cap, const char *src) {
    if (!cap) return;
    if (!src) { dst[0] = '\0'; return; }
    size_t n = 0;
    while (n + 1 < cap && src[n]) { dst[n] = src[n]; ++n; }
    dst[n] = '\0';
}

static void set_last_info(const char *vendor, uint32_t reason) {
    pthread_mutex_lock(&info_lock);
    copy_cstr(last_vendor, sizeof(last_vendor), vendor);
    last_skip_reason = reason;
    pthread_mutex_unlock(&info_lock);
}

static bool parse_pci_hex(const char *buf, size_t len, uint16_t *out) {
    size_t i = 0;
    while (i < len && (buf[i] == ' ' || buf[i] == '\t')) ++i;
    if (i + 2 <= len && buf[i] == '0' && (buf[i + 1] == 'x' || buf[i + 1] == 'X')) i += 2;
    uint32_t v = 0, digits = 0;
    while (i < len) {
        char ch = buf[i];
        if (ch == '\n' || ch == '\r' || ch == ' ' || ch == '\t' || ch == '\0') break;
        uint32_t d;
        if (ch >= '0' && ch <= '9') d = (uint32_t)(ch - '0');
        else if (ch >= 'a' && ch <= 'f') d = (uint32_t)(ch - 'a' + 10);
        else if (ch >= 'A' && ch <= 'F') d = (uint32_t)(ch - 'A' + 10);
        else return false;
        if (++digits > 4) return false;
        v = (v << 4) | d;
        ++i;
    }
    if (!digits) return false;
    *out = (uint16_t)v;
    return true;
}

static bool read_sysfs_hex(unsigned maj, unsigned min, const char *leaf, uint16_t *out) {
    char p[96];
    int n = snprintf(p, sizeof(p), "/sys/dev/char/%u:%u/device/%s", maj, min, leaf);
    if (n <= 0 || (size_t)n >= sizeof(p)) return false;
    int sfd = open(p, O_RDONLY | O_CLOEXEC);
    if (sfd < 0) return false;
    char buf[32];
    ssize_t r = read(sfd, buf, sizeof(buf));
    close(sfd);
    return r > 0 && parse_pci_hex(buf, (size_t)r, out);
}

static bool read_pci_id(int fd, uint16_t *vendor, uint16_t *device) {
    struct stat st;
    if (fstat(fd, &st) || !S_ISCHR(st.st_mode)) return false;
    unsigned maj = (unsigned)major(st.st_rdev), min = (unsigned)minor(st.st_rdev);
    return read_sysfs_hex(maj, min, "vendor", vendor) && read_sysfs_hex(maj, min, "device", device);
}

/* Intel Gen8: Broadwell (0x1600..0x163f) and Cherryview/Braswell (0x22b0..0x22b3). */
static bool intel_is_gen8(uint16_t dev) {
    return (dev & 0xffc0u) == 0x1600u || (dev >= 0x22b0u && dev <= 0x22b3u);
}

/* Intel GPUs older than Gen12 (Gen5..Gen11): disjoint from all Gen12+ PCI ID
 * prefixes (0x02, 0x0b, 0x46, 0x49, 0x4c, 0x4f, 0x56, 0x64, 0x67, 0x7d, 0x9a,
 * 0xa7, 0xb0, 0xd7, 0xe2, 0xf2, 0xfd). Skip the vaCopy tiling probe and staging
 * path so older drivers keep the original upload call sequence. */
static bool intel_is_pre_gen12(uint16_t dev) {
    if (intel_is_gen8(dev)) return true;
    uint8_t hi = (uint8_t)(dev >> 8);
    switch (hi) {
        case 0x00: /* ILK (Gen5) */
        case 0x01: /* SNB/IVB (Gen6/7) */
        case 0x04: case 0x0a: case 0x0c: case 0x0d: /* HSW (Gen7.5), BXT 0x0a84 */
        case 0x0f: /* VLV/BYT (Gen7) */
        case 0x19: /* SKL (Gen9) */
        case 0x3e: /* CFL/WHL (Gen9.5) */
        case 0x59: /* KBL (Gen9.5) */
        case 0x5a: /* APL (Gen9), CNL (Gen10) */
        case 0x9b: /* CML (Gen9.5) */
        case 0x45: case 0x4e: case 0x8a: /* EHL/JSL/ICL (Gen11) */
            return true;
        default:
            return dev == 0x1a84u || dev == 0x1a85u || /* BXT/APL */
                   dev == 0x3184u || dev == 0x3185u || /* GLK */
                   dev == 0x87c0u || dev == 0x87cau || /* AML */
                   dev == 0xff05u;                     /* ICL */
    }
}

static bool parse_uint_dec(const char **pp, uint32_t *out) {
    const char *p = *pp;
    if (*p < '0' || *p > '9') return false;
    uint32_t v = 0;
    while (*p >= '0' && *p <= '9') {
        if (v > 100000u) return false;
        v = v * 10u + (uint32_t)(*p - '0');
        ++p;
    }
    *pp = p;
    *out = v;
    return true;
}

/* intel/media-driver #2128 (open PR #2129): CodechalEncoderState::FreeResources
 * frees pHEVCTileinfo read from GPU-mapped status memory, aborting Gen8 H.264
 * teardown with SIGABRT. Absent in 19.4.1; present in 20.1.pre1 / 20.1.0
 * through 26.4.6 and master with no fixed release yet. Add an upper bound once
 * a fixed release ships. Unparseable iHD versions fail closed on Gen8. */
static bool ihd_gen8_affected(const char *vendor) {
    if (!vendor || strncmp(vendor, "Intel iHD", 9)) return false;
    const char *sep = strstr(vendor, " - ");
    if (!sep) return true;
    const char *p = sep + 3;
    uint32_t maj = 0, min = 0;
    if (!parse_uint_dec(&p, &maj) || *p != '.') return true;
    ++p;
    if (!parse_uint_dec(&p, &min)) return true;
    return maj > 20u || (maj == 20u && min >= 1u);
}

/* Open a VADisplay, optionally selecting a driver per-display via
 * vaSetDriverName instead of mutating the process environment. */
static VADisplay open_display(int fd, const char *driver_name) {
    VADisplay display = va.GetDisplayDRM(fd);
    if (!display) return NULL;
    va.SetErrorCallback(display, NULL, NULL);
    va.SetInfoCallback(display, NULL, NULL);
    if (driver_name) {
#if VA_CHECK_VERSION(1, 1, 0)
        char name[16];
        size_t n = strlen(driver_name);
        if (!va.SetDriverName || n >= sizeof(name)) { va.Terminate(display); return NULL; }
        memcpy(name, driver_name, n + 1);
        if (va.SetDriverName(display, name)) { va.Terminate(display); return NULL; }
#else
        va.Terminate(display);
        return NULL;
#endif
    }
    int major = 0, minor = 0;
    if (va.Initialize(display, &major, &minor)) { va.Terminate(display); return NULL; }
    return display;
}

/* Choose the first node that can actually encode, then prefer the regular
 * entrypoint. A device override is exclusive; do not silently switch GPUs. */
static unsigned discover(Driver *d, const Settings *c, uint32_t *w, uint32_t *h) {
    pthread_once(&once, load);
    if (!available) { if (!c) set_last_info("", SKIP_NONE); return 0; }
    const char *override = getenv("BLOOD_VAAPI_DEVICE");
    const char *env_drv = getenv("LIBVA_DRIVER_NAME");
    bool user_drv = env_drv && env_drv[0] != '\0';
    char path[] = "/dev/dri/renderD128";
    char seen_vendor[256] = {0}, blocked_vendor[256] = {0};
    uint32_t blocked_reason = SKIP_NONE;
    const VAProfile profiles[] = { VAProfileH264High, VAProfileH264Main, VAProfileH264ConstrainedBaseline,
                                   VAProfileHEVCMain, VAProfileHEVCMain10 };
    for (unsigned i = 0; i < (override ? 1u : 8u); ++i) {
        path[sizeof(path)-3] = '0' + (128 + i) / 10 % 10;
        path[sizeof(path)-2] = '0' + (128 + i) % 10;
        int fd = open(override ? override : path, O_RDWR | O_CLOEXEC | O_NONBLOCK);
        if (fd < 0) continue;
        uint16_t pci_vendor = 0, pci_device = 0;
        bool is_intel = read_pci_id(fd, &pci_vendor, &pci_device) && pci_vendor == 0x8086u;
        bool gen8 = is_intel && intel_is_gen8(pci_device);
        bool pre_gen12 = is_intel && intel_is_pre_gen12(pci_device);
        VADisplay display = NULL;
        if (gen8 && !user_drv) display = open_display(fd, "i965");
        if (!display) display = open_display(fd, NULL);
        if (!display) { close(fd); continue; }
        /* vaQueryVendorString reads libva's cached str_vendor without calling the driver. */
        const char *vendor = va.QueryVendorString ? va.QueryVendorString(display) : NULL;
        if (gen8 && ihd_gen8_affected(vendor)) {
            copy_cstr(blocked_vendor, sizeof(blocked_vendor), vendor);
            blocked_reason = SKIP_GEN8_IHD;
            va.Terminate(display);
            close(fd);
            continue;
        }
        if (!seen_vendor[0] && vendor) copy_cstr(seen_vendor, sizeof(seen_vendor), vendor);
        int limit = va.MaxNumEntrypoints(display);
        VAEntrypoint *entries = limit > 0 && limit <= 4096 ? calloc(limit, sizeof(*entries)) : NULL;
        unsigned mask = 0;
        d->display = display;
        for (unsigned j = 0; entries && j < sizeof(profiles)/sizeof(profiles[0]); ++j) {
            if (c && profile(c) != profiles[j]) continue;
            d->profile = profiles[j];
            int n = 0;
            if (va.QueryConfigEntrypoints(display, d->profile, entries, &n) || n < 0 || n > limit) continue;
            for (unsigned low = 0; low < 2; ++low) {
                d->entry = low ? VAEntrypointEncSliceLP : VAEntrypointEncSlice;
                int k = 0;
                while (k < n && entries[k] != d->entry) ++k;
                if (k == n) continue;
                d->format = j == 4 ? VA_RT_FORMAT_YUV420_10 : VA_RT_FORMAT_YUV420;
                uint32_t rt = attr(d, VAConfigAttribRTFormat), rc = attr(d, VAConfigAttribRateControl);
                if (rc != VA_ATTRIB_NOT_SUPPORTED && is_brc_blocked(j < 3 ? AVC : HEVC, d->entry))
                    rc &= ~(uint32_t)(VA_RC_CBR | VA_RC_VBR);
                if (rt == VA_ATTRIB_NOT_SUPPORTED || !(rt & d->format) || rc == VA_ATTRIB_NOT_SUPPORTED ||
                    !(rc & (c ? rc_mode(c) : VA_RC_CBR | VA_RC_VBR | VA_RC_CQP))) continue;
                uint32_t width = attr(d, VAConfigAttribMaxPictureWidth);
                uint32_t height = attr(d, VAConfigAttribMaxPictureHeight);
                if (width == VA_ATTRIB_NOT_SUPPORTED) width = 0;
                if (height == VA_ATTRIB_NOT_SUPPORTED) height = 0;
                if (c && ((width && c->width > width) || (height && c->height > height))) continue;
                if (width > *w) *w = width;
                if (height > *h) *h = height;
                mask |= j < 3 ? AVC : HEVC;
                if (j == 4) mask |= TEN_BIT;
                if (rc & (VA_RC_CBR | VA_RC_VBR)) mask |= DYNAMIC | (j < 3 ? AVC_BRC : HEVC_BRC);
                if (c) break;
            }
        }
        free(entries);
        if (mask) {
            d->fd = fd;
            d->no_copy = pre_gen12;
            set_last_info(vendor, SKIP_NONE);
            return mask;
        }
        va.Terminate(display);
        d->display = NULL;
        close(fd);
    }
    if (blocked_reason != SKIP_NONE) set_last_info(blocked_vendor, blocked_reason);
    else if (!c) set_last_info(seen_vendor, SKIP_NONE);
    return 0;
}

uint32_t blood_vaapi_probe(uint32_t *width, uint32_t *height) {
    *width = *height = 0;
    Driver d = { .fd = -1 };
    unsigned mask = discover(&d, NULL, width, height);
    if (mask) { va.Terminate(d.display); close(d.fd); }
    return mask;
}

uint32_t blood_vaapi_info(uint8_t *vendor, size_t cap, uint32_t *reason) {
    pthread_mutex_lock(&info_lock);
    if (reason) *reason = last_skip_reason;
    size_t n = strlen(last_vendor);
    if (n > cap) n = cap;
    if (n && vendor) memcpy(vendor, last_vendor, n);
    pthread_mutex_unlock(&info_lock);
    return (uint32_t)n;
}

static bool hevc_feature(unsigned value) {
    return value == VA_FEATURE_SUPPORTED || value == VA_FEATURE_REQUIRED;
}

static bool hevc_setup(Driver *d, const Settings *c) {
    /* Drivers omitting VAConfigAttribEncHEVCBlockSizes (Intel iHD on Gen9/9.5)
     * accept only 32x32 CTUs on EncSlice; VDEnc (EncSliceLP) requires 64x64. */
    d->ctu_log2 = d->entry == VAEntrypointEncSliceLP ? 6 : 5;
    d->min_cb = 3;
    d->min_tb = 2;
    d->max_tb = 5;
    d->depth_inter = d->depth_intra = 2;
    uint32_t raw = attr(d, VAConfigAttribEncHEVCBlockSizes);
    bool has_sizes = raw != VA_ATTRIB_NOT_SUPPORTED && raw;
    if (has_sizes) {
        d->diag.flags |= DIAG_HAS_SIZES;
        VAConfigAttribValEncHEVCBlockSizes sizes = { .value = raw };
        d->ctu_log2 = 3 + sizes.bits.log2_max_coding_tree_block_size_minus3;
        d->min_cb = 3 + sizes.bits.log2_min_luma_coding_block_size_minus3;
        d->min_tb = 2 + sizes.bits.log2_min_luma_transform_block_size_minus2;
        d->max_tb = 2 + sizes.bits.log2_max_luma_transform_block_size_minus2;
        if (d->max_tb > d->ctu_log2) d->max_tb = d->ctu_log2;
        if (d->ctu_log2 < 4 || d->ctu_log2 < 3u + sizes.bits.log2_min_coding_tree_block_size_minus3 ||
            d->ctu_log2 < d->min_cb || d->min_tb >= d->min_cb || d->max_tb < d->min_tb) return false;
        unsigned depth = d->ctu_log2 - d->min_tb;
        d->depth_inter = sizes.bits.max_max_transform_hierarchy_depth_inter;
        d->depth_intra = sizes.bits.max_max_transform_hierarchy_depth_intra;
        if (d->depth_inter > depth) d->depth_inter = depth;
        if (d->depth_intra > depth) d->depth_intra = depth;
        if (d->depth_inter < sizes.bits.min_max_transform_hierarchy_depth_inter ||
            d->depth_intra < sizes.bits.min_max_transform_hierarchy_depth_intra) return false;
    }
    /* Gen9 iHD ENC kernels and walking-pattern setup assume 16-sample coded
     * dimensions. Keep min_cb alignment when the driver reports block sizes. */
    unsigned mask = (has_sizes ? (1u << d->min_cb) : 16u) - 1;
    d->width = (c->width + mask) & ~mask;
    d->height = (c->height + mask) & ~mask;
    raw = attr(d, VAConfigAttribEncHEVCFeatures);
    if (raw != VA_ATTRIB_NOT_SUPPORTED) {
        d->diag.flags |= DIAG_HAS_FEATURES;
        VAConfigAttribValEncHEVCFeatures f = { .value = raw };
        d->amp = hevc_feature(f.bits.amp);
        d->smoothing = hevc_feature(f.bits.strong_intra_smoothing);
        d->sao = hevc_feature(f.bits.sao);
        d->cu_qp_delta = f.bits.cu_qp_delta == VA_FEATURE_REQUIRED ||
                         (c->mode != CQP && f.bits.cu_qp_delta == VA_FEATURE_SUPPORTED);
    } else {
        /* Without feature caps (Gen9 iHD), allow AMP and enable CU QP delta
         * for BRC and VDEnc because packed slice headers fix slice_qp_delta=0.
         * Keep SAO and strong intra smoothing off (unsupported on Gen9). */
        d->amp = true;
        d->cu_qp_delta = c->mode != CQP || d->entry == VAEntrypointEncSliceLP;
    }
    raw = attr(d, VAConfigAttribPredictionDirection);
    d->low_delay_b = raw != VA_ATTRIB_NOT_SUPPORTED && (raw & VA_PREDICTION_DIRECTION_BI_NOT_EMPTY);
    return true;
}

static int start(Session *s) {
    const Settings *c = &s->c;
    if (c->num > UINT16_MAX || c->den > UINT16_MAX || c->bframes ||
        (c->format != BLOOD_DRM_NV12 && !(c->codec == HEVC && c->format == BLOOD_DRM_P010))) return INVALID;
    Driver *d = s->driver = calloc(1, sizeof(*d));
    if (!d) return FAULT;
    d->fd = -1;
    d->config = d->context = d->staging = VA_INVALID_ID;
    for (unsigned i = 0; i < RING; ++i) d->jobs[i].coded = VA_INVALID_ID;
    uint32_t w = 0, h = 0;
    if (!discover(d, c, &w, &h)) return DISABLED;
    uint32_t packed = attr(d, VAConfigAttribEncPackedHeaders);
    if (c->codec == AVC && packed != VA_ATTRIB_NOT_SUPPORTED)
        d->packed = packed & (VA_ENC_PACKED_HEADER_SEQUENCE | VA_ENC_PACKED_HEADER_PICTURE | VA_ENC_PACKED_HEADER_SLICE);
    d->width = c->width;
    d->height = c->height;
    if (c->codec == HEVC) {
        if (!hevc_setup(d, c) || (w && d->width > w) || (h && d->height > h)) return DISABLED;
        if (packed != VA_ATTRIB_NOT_SUPPORTED) {
            unsigned sets = VA_ENC_PACKED_HEADER_SEQUENCE | VA_ENC_PACKED_HEADER_PICTURE;
            d->packed = packed & sets;
            /* VCN needs a slice in the packed list to emit the preceding headers.
             * Its firmware builds the final slice from the parsed fields. */
            if (d->packed == sets) d->packed |= packed & VA_ENC_PACKED_HEADER_SLICE;
        }
    }
    VAConfigAttrib attrs[] = { {VAConfigAttribRTFormat, d->format}, {VAConfigAttribRateControl, rc_mode(c)},
                               {VAConfigAttribEncPackedHeaders, d->packed} };
    if (va.CreateConfig(d->display, d->profile, d->entry, attrs, packed == VA_ATTRIB_NOT_SUPPORTED ? 2 : 3,
                        &d->config)) { d->config = VA_INVALID_ID; return DISABLED; }
    VASurfaceAttrib pixel = { .type = VASurfaceAttribPixelFormat, .flags = VA_SURFACE_ATTRIB_SETTABLE,
        .value = { .type = VAGenericValueTypeInteger, .value.i = (int)c->format } };
    if (va.CreateSurfaces(d->display, d->format, d->width, d->height, d->surfaces, RING + RECON, &pixel, 1))
        return FAULT;
    d->allocated = true;
    if (va.CreateContext(d->display, d->config, d->width, d->height, VA_PROGRESSIVE,
                         d->surfaces, RING + RECON, &d->context)) { d->context = VA_INVALID_ID; return FAULT; }
    size_t bytes = (size_t)d->width * d->height * 3 + 65536;
    if (bytes > MAX_SAMPLE) bytes = MAX_SAMPLE;
    for (unsigned i = 0; i < RING; ++i) {
        if (va.CreateBuffer(d->display, d->context, VAEncCodedBufferType, bytes, 1, NULL, &d->jobs[i].coded)) {
            d->jobs[i].coded = VA_INVALID_ID;
            return FAULT;
        }
    }
    d->diag.entry = (uint32_t)d->entry;
    d->diag.packed = d->packed;
    d->diag.ctu = c->codec == HEVC ? (1u << d->ctu_log2) : 0;
    d->diag.coded_w = d->width;
    d->diag.coded_h = d->height;
    if (d->low_delay_b) d->diag.flags |= DIAG_LOW_DELAY_B;
    if (d->amp) d->diag.flags |= DIAG_AMP;
    if (d->sao) d->diag.flags |= DIAG_SAO;
    if (d->cu_qp_delta) d->diag.flags |= DIAG_CU_QP_DELTA;
    if (d->smoothing) d->diag.flags |= DIAG_SMOOTHING;
    return 0;
}

static void recycle(Driver *d, Job *j) {
    while (j->count) va.DestroyBuffer(d->display, j->buffers[--j->count]);
    if (j->external) { va.DestroySurfaces(d->display, &j->target, 1); j->external = false; }
}

/* Destroy context-owned buffers before vaDestroyContext (iHD's
 * DdiMedia_DestroyBuffer reads the buffer's owning encoder context), then
 * release any imported external surfaces only after the context is gone. */
static void destroy_context(Driver *d) {
    for (unsigned i = 0; i < RING; ++i) {
        Job *j = &d->jobs[i];
        while (j->count) va.DestroyBuffer(d->display, j->buffers[--j->count]);
        if (j->coded != VA_INVALID_ID) {
            va.DestroyBuffer(d->display, j->coded);
            j->coded = VA_INVALID_ID;
        }
    }
    if (d->context != VA_INVALID_ID) {
        va.DestroyContext(d->display, d->context);
        d->context = VA_INVALID_ID;
    }
    for (unsigned i = 0; i < RING; ++i) {
        Job *j = &d->jobs[i];
        if (j->external) { va.DestroySurfaces(d->display, &j->target, 1); j->external = false; }
    }
}

static void stop(Session *s) {
    Driver *d = s->driver;
    if (!d) return;
    if (d->display) {
        destroy_context(d);
        if (d->staging != VA_INVALID_ID) va.DestroySurfaces(d->display, &d->staging, 1);
        if (d->allocated) va.DestroySurfaces(d->display, d->surfaces, RING + RECON);
        if (d->config != VA_INVALID_ID) va.DestroyConfig(d->display, d->config);
        va.Terminate(d->display);
    }
    if (d->fd >= 0) close(d->fd);
    free(d);
    s->driver = NULL;
}

/* A composed layer can refer to the same object in multiple planes. Object
 * identity is independent of the descriptor numbers assigned during import. */
static VAStatus import_prime(Driver *d, Job *j, const BloodDmaSurface *v) {
    const BloodDmaImport *im = &v->image;
    VADRMPRIMESurfaceDescriptor desc = {
        .fourcc = im->fourcc, .width = im->width, .height = im->height, .num_layers = 1
    };
    desc.layers[0].drm_format = im->fourcc;
    desc.layers[0].num_planes = im->count;
    struct stat objects[4];
    for (unsigned i = 0; i < im->count; ++i) {
        BloodDmaPlane p = im->planes[i];
        struct stat st;
        if (p.opaque_size || v->sizes[i] > UINT32_MAX || fstat(p.fd, &st)) return VA_STATUS_ERROR_INVALID_PARAMETER;
        unsigned k = 0;
        while (k < desc.num_objects && (objects[k].st_dev != st.st_dev || objects[k].st_ino != st.st_ino)) ++k;
        if (k == desc.num_objects) {
            objects[k] = st;
            desc.objects[k].fd = p.fd;
            desc.objects[k].size = v->sizes[i];
            desc.objects[k].drm_format_modifier = p.modifier;
            ++desc.num_objects;
        } else if (desc.objects[k].drm_format_modifier != p.modifier) return VA_STATUS_ERROR_INVALID_PARAMETER;
        desc.layers[0].object_index[i] = k;
        desc.layers[0].offset[i] = p.offset;
        desc.layers[0].pitch[i] = p.stride;
    }
    VASurfaceAttrib attrs[] = {
        { .type = VASurfaceAttribMemoryType, .flags = VA_SURFACE_ATTRIB_SETTABLE,
          .value = { .type = VAGenericValueTypeInteger, .value.i = VA_SURFACE_ATTRIB_MEM_TYPE_DRM_PRIME_2 } },
        { .type = VASurfaceAttribExternalBufferDescriptor, .flags = VA_SURFACE_ATTRIB_SETTABLE,
          .value = { .type = VAGenericValueTypePointer, .value.p = &desc } }
    };
    VASurfaceID target;
    VAStatus rc = va.CreateSurfaces(d->display, d->format, im->width, im->height, &target, 1, attrs, 2);
    if (!rc) { j->target = target; j->external = true; }
    return rc;
}

static bool valid_image(const Driver *d, const VAImage *image, uint32_t fourcc) {
    if (image->format.fourcc != fourcc || image->num_planes < 2) return false;
    size_t pixel = fourcc == BLOOD_DRM_P010 ? 2 : 1;
    size_t row = d->width * pixel;
    for (unsigned p = 0; p < 2; ++p) {
        size_t lines = d->height >> p;
        if (!lines || image->pitches[p] < row ||
            image->offsets[p] + (lines - 1) * image->pitches[p] + row > image->data_size) return false;
    }
    return true;
}

static VAStatus upload_image(Driver *d, VASurfaceID target, const BloodDmaSurface *v, bool derive) {
    const BloodDmaImport *im = &v->image;
    VAImage image;
    VAStatus rc;
    if (derive) rc = va.DeriveImage(d->display, target, &image);
    else {
        int max = va.MaxNumImageFormats(d->display), n = 0;
        if (max <= 0 || max > 4096) return VA_STATUS_ERROR_INVALID_IMAGE_FORMAT;
        VAImageFormat *formats = calloc(max, sizeof(*formats));
        if (!formats) return VA_STATUS_ERROR_ALLOCATION_FAILED;
        rc = va.QueryImageFormats(d->display, formats, &n);
        if (!rc) {
            rc = VA_STATUS_ERROR_INVALID_IMAGE_FORMAT;
            for (int i = 0; i < n && i < max; ++i) {
                if (formats[i].fourcc == im->fourcc) {
                    rc = va.CreateImage(d->display, &formats[i], d->width, d->height, &image);
                    break;
                }
            }
        }
        free(formats);
    }
    if (rc) return rc;
    void *ptr = NULL;
    rc = VA_STATUS_ERROR_INVALID_IMAGE_FORMAT;
    if (!valid_image(d, &image, im->fourcc)) goto done;
    size_t pixel = im->fourcc == BLOOD_DRM_P010 ? 2 : 1;
    size_t visible = im->width * pixel, row = d->width * pixel;
    rc = va.MapBuffer(d->display, image.buf, &ptr);
    if (rc || !ptr) { if (!rc) rc = VA_STATUS_ERROR_OPERATION_FAILED; goto done; }
    /* The conformance window hides these samples, but the encoder still
     * reads them. Extend the last luma or interleaved chroma sample. */
    for (unsigned p = 0; p < 2; ++p) {
        BloodDmaPlane src = im->planes[p];
        size_t unit = pixel << p, lines = im->height >> p;
        for (size_t y = 0; y < (d->height >> p); ++y) {
            uint8_t *dst = (uint8_t *)ptr + image.offsets[p] + y * image.pitches[p];
            size_t sy = y < lines ? y : lines - 1;
            const uint8_t *line = v->mapping + src.offset + sy * src.stride;
            memcpy(dst, line, visible);
            for (size_t x = visible; x < row; x += unit) memcpy(dst + x, line + visible - unit, unit);
        }
    }
    rc = va.UnmapBuffer(d->display, image.buf);
    if (!derive && !rc)
        rc = va.PutImage(d->display, target, image.image_id, 0, 0, d->width, d->height,
                         0, 0, d->width, d->height);
done:
    va.DestroyImage(d->display, image.image_id);
    return rc;
}

#if VA_CHECK_VERSION(1, 10, 0)
/* Uncompressed Intel tiling modifiers (fourcc_mod_code(INTEL, val)). */
#define INTEL_MOD_Y_TILED UINT64_C(0x0100000000000002)
#define INTEL_MOD_4_TILED UINT64_C(0x0100000000000009)

static bool has_blt_copy_attr(VADisplay display) {
    if (!va.GetDisplayAttributes) return false;
    VADisplayAttribute a = { .type = VADisplayAttribCopy };
    if (va.GetDisplayAttributes(display, &a, 1)) return false;
    uint32_t v = (uint32_t)a.value;
    return (a.flags & VA_DISPLAY_ATTRIB_GETTABLE) && v != VA_ATTRIB_NOT_SUPPORTED &&
           (v & (1u << VA_EXEC_MODE_POWER_SAVING));
}

/* Probe a disposable surface with the same format and size as d->surfaces.
 * Exporting a live ring surface marks it is_exported on xe (forcing syncobj
 * export on every submit) and non-reusable on i915. Close fds only on success
 * because legacy iHD closes the exported fd itself on error paths.
 * Allow uncompressed Tile4 (DG2, MTL/ARL, Xe2, Xe3; softlet caps report 0 for
 * VADisplayAttribCopy) and uncompressed Tile-Y only when VADisplayAttribCopy
 * advertises POWER_SAVING (Gen12.0 TGL/ADL/RPL/DG1, excluding Gen9/Gen11). */
static bool probe_copy_tiling(Driver *d, uint32_t fourcc) {
    VASurfaceAttrib pixel = { .type = VASurfaceAttribPixelFormat, .flags = VA_SURFACE_ATTRIB_SETTABLE,
        .value = { .type = VAGenericValueTypeInteger, .value.i = (int)fourcc } };
    VASurfaceID probe = VA_INVALID_ID;
    if (va.CreateSurfaces(d->display, d->format, d->width, d->height, &probe, 1, &pixel, 1)) return false;
    VADRMPRIMESurfaceDescriptor desc = {0};
    VAStatus rc = va.ExportSurfaceHandle(d->display, probe, VA_SURFACE_ATTRIB_MEM_TYPE_DRM_PRIME_2,
                                         VA_EXPORT_SURFACE_READ_ONLY | VA_EXPORT_SURFACE_COMPOSED_LAYERS, &desc);
    bool ok = false;
    if (!rc) {
        uint32_t n = desc.num_objects <= 4 ? desc.num_objects : 4;
        for (uint32_t i = 0; i < n; ++i) if (desc.objects[i].fd >= 0) close(desc.objects[i].fd);
        if (desc.num_objects == 1) {
            uint64_t mod = desc.objects[0].drm_format_modifier;
            ok = mod == INTEL_MOD_4_TILED || (mod == INTEL_MOD_Y_TILED && has_blt_copy_attr(d->display));
        }
    }
    va.DestroySurfaces(d->display, &probe, 1);
    return ok;
}

/* Read back a few luma and chroma rows once on the first copied frame so any
 * driver pitch, tiling or chroma-offset mismatch falls back cleanly. */
static bool verify_copy(Driver *d, VASurfaceID target, const BloodDmaSurface *v) {
    const BloodDmaImport *im = &v->image;
    VAImage image;
    if (va.DeriveImage(d->display, target, &image)) return false;
    bool ok = false;
    void *ptr = NULL;
    if (valid_image(d, &image, im->fourcc) && !va.MapBuffer(d->display, image.buf, &ptr) && ptr) {
        size_t pixel = im->fourcc == BLOOD_DRM_P010 ? 2 : 1;
        size_t visible = im->width * pixel, row = d->width * pixel;
        ok = true;
        for (unsigned p = 0; p < 2 && ok; ++p) {
            BloodDmaPlane src = im->planes[p];
            size_t unit = pixel << p, lines = im->height >> p, coded = d->height >> p;
            if (!lines) { ok = false; break; }
            size_t picks[5] = { 0, lines > 1 ? 1 : 0, lines / 2, lines - 1, coded - 1 };
            for (unsigned k = 0; k < 5 && ok; ++k) {
                size_t y = picks[k];
                if (k && y == picks[k - 1]) continue;
                size_t sy = y < lines ? y : lines - 1;
                const uint8_t *line = v->mapping + src.offset + sy * src.stride;
                const uint8_t *got = (const uint8_t *)ptr + image.offsets[p] + y * image.pitches[p];
                if (memcmp(got, line, visible)) { ok = false; break; }
                for (size_t x = visible; x < row; x += unit) {
                    if (memcmp(got + x, line + visible - unit, unit)) { ok = false; break; }
                }
            }
        }
        if (va.UnmapBuffer(d->display, image.buf)) ok = false;
    }
    va.DestroyImage(d->display, image.image_id);
    return ok;
}
#endif

/* On Intel iHD Gen12+ GPUs (TGL/ADL/RPL/DG1, DG2, MTL/ARL, Xe2, Xe3), locking a
 * tiled surface
 * via vaDeriveImage or vaPutImage reads back and swizzles the entire frame.
 * Stage into one persistent linear (TILING_NONE) surface and blit one way with
 * vaCopy in POWER_SAVING mode (fixed-function BCS blitter; avoids DEFAULT
 * selecting RenderCopy, which lacks EU kernels on free iHD builds). Require
 * even coded height so gmmlib's __GMM_EVEN_ROW UV offset matches iHeight. */
static bool upload_copy(Driver *d, VASurfaceID target, const BloodDmaSurface *v, uint64_t *check_ns) {
#if VA_CHECK_VERSION(1, 10, 0)
    if (d->no_copy || (d->height & 1) || !va.Copy || !va.QueryVendorString || !va.ExportSurfaceHandle)
        return false;
    if (d->staging == VA_INVALID_ID) {
        const char *vendor = va.QueryVendorString(d->display);
        if (!vendor || strncmp(vendor, "Intel iHD", 9)) { d->no_copy = true; return false; }
        uint64_t tp = now_ns();
        bool supported = probe_copy_tiling(d, v->image.fourcc);
        *check_ns += elapsed_ns(tp);
        if (!supported) { d->no_copy = true; return false; }
        VASurfaceAttribExternalBuffers ext = {
            .pixel_format = v->image.fourcc, .width = d->width, .height = d->height
        };
        VASurfaceAttrib attrs[] = {
            { .type = VASurfaceAttribPixelFormat, .flags = VA_SURFACE_ATTRIB_SETTABLE,
              .value = { .type = VAGenericValueTypeInteger, .value.i = (int)v->image.fourcc } },
            { .type = VASurfaceAttribMemoryType, .flags = VA_SURFACE_ATTRIB_SETTABLE,
              .value = { .type = VAGenericValueTypeInteger, .value.i = VA_SURFACE_ATTRIB_MEM_TYPE_VA } },
            { .type = VASurfaceAttribExternalBufferDescriptor, .flags = VA_SURFACE_ATTRIB_SETTABLE,
              .value = { .type = VAGenericValueTypePointer, .value.p = &ext } }
        };
        if (va.CreateSurfaces(d->display, d->format, d->width, d->height, &d->staging, 1, attrs, 3)) {
            d->staging = VA_INVALID_ID;
            d->no_copy = true;
            return false;
        }
    }
    if (!upload_image(d, d->staging, v, true)) {
        VACopyObject src = { .obj_type = VACopyObjectSurface, .object.surface_id = d->staging };
        VACopyObject dst = { .obj_type = VACopyObjectSurface, .object.surface_id = target };
        VACopyOption opt = { .bits = { .va_copy_sync = VA_EXEC_SYNC, .va_copy_mode = VA_EXEC_MODE_POWER_SAVING } };
        if (!va.Copy(d->display, &dst, &src, opt)) {
            if (d->copy_verified) return true;
            uint64_t tv = now_ns();
            bool ok = verify_copy(d, target, v);
            *check_ns += elapsed_ns(tv);
            if (ok) { d->copy_verified = true; return true; }
        }
    }
    va.DestroySurfaces(d->display, &d->staging, 1);
    d->staging = VA_INVALID_ID;
    d->no_copy = true;
#else
    (void)d; (void)target; (void)v; (void)check_ns;
#endif
    return false;
}

static VAStatus parameter(Driver *d, Job *j, VABufferType type, void *data, unsigned size) {
    if (j->count >= PARAMS) return VA_STATUS_ERROR_MAX_NUM_EXCEEDED;
    VAStatus rc = va.CreateBuffer(d->display, d->context, type, size, 1, data, &j->buffers[j->count]);
    if (!rc) ++j->count;
    return rc;
}

#define TRY(expr) do { VAStatus error = (expr); if (error) return error; } while (0)
#define PARAM(type, obj) TRY(parameter(d, j, type, &(obj), sizeof(obj)))

static VAStatus rate_control(Driver *d, Job *j, const Settings *c) {
    struct { VAEncMiscParameterType type; VAEncMiscParameterFrameRate value; } fps = {
        .type = VAEncMiscParameterTypeFrameRate, .value.framerate = (c->den << 16) | c->num
    };
    PARAM(VAEncMiscParameterBufferType, fps);
    if (c->mode == CQP) return VA_STATUS_SUCCESS;
    uint32_t pct = (uint32_t)((uint64_t)c->kbps * 100 / c->peak);
    struct { VAEncMiscParameterType type; VAEncMiscParameterRateControl value; } rate = {
        .type = VAEncMiscParameterTypeRateControl,
        .value = { .bits_per_second = c->peak * 1000, .window_size = 1000, .initial_qp = 26,
                   .target_percentage = c->mode == CBR ? 100 : (pct ? pct : 1) }
    };
    rate.value.rc_flags.bits.reset = d->retune;
    rate.value.rc_flags.bits.disable_frame_skip = 1;
    rate.value.rc_flags.bits.disable_bit_stuffing = c->mode != CBR;
    PARAM(VAEncMiscParameterBufferType, rate);
    struct { VAEncMiscParameterType type; VAEncMiscParameterHRD value; } hrd = {
        .type = VAEncMiscParameterTypeHRD,
        .value = { .initial_buffer_fullness = c->mode == CBR ? c->peak * 900 : c->peak * 500,
                   .buffer_size = c->peak * 1000 }
    };
    PARAM(VAEncMiscParameterBufferType, hrd);
    return VA_STATUS_SUCCESS;
}

/* H.264 progressive 4:2:0, one short-term reference, POC type 0.
 * The slice is a bit prefix: libva appends coded data and inserts escapes. */
typedef struct { uint8_t bytes[256]; unsigned n; } Bits;

static void bits(Bits *b, unsigned n, unsigned v) {
    for (unsigned i = n; i; --i) {
        if (b->n < sizeof(b->bytes) * 8)
            b->bytes[b->n / 8] |= ((v >> (i - 1)) & 1) << (7 - b->n % 8);
        ++b->n;
    }
}
static void ue(Bits *b, unsigned v) {
    unsigned n = 0;
    for (unsigned u = v + 1; u > 1; u >>= 1) ++n;
    bits(b, n, 0);
    bits(b, n + 1, v + 1);
}
static void se(Bits *b, int v) { ue(b, v > 0 ? 2 * v - 1 : -2 * v); }
static Bits nal(unsigned header) {
    Bits b = {0};
    bits(&b, 32, 1);
    bits(&b, 8, header);
    return b;
}
static void end_rbsp(Bits *b) {
    bits(b, 1, 1);
    while (b->n % 8) bits(b, 1, 0);
}

static VAStatus packed(Driver *d, Job *j, unsigned type, Bits *b) {
    if (b->n > sizeof(b->bytes) * 8) return VA_STATUS_ERROR_INVALID_PARAMETER;
    VAEncPackedHeaderParameterBuffer p = { .type = type, .bit_length = b->n, .has_emulation_bytes = 0 };
    PARAM(VAEncPackedHeaderParameterBufferType, p);
    return parameter(d, j, VAEncPackedHeaderDataBufferType, b->bytes, (b->n + 7) / 8);
}

static VAStatus sps(Driver *d, Job *j, const Settings *c, const VAEncSequenceParameterBufferH264 *seq) {
    Bits b = nal(0x67);
    unsigned profile_idc = c->profile ? c->profile : 100;
    bits(&b, 8, profile_idc);
    bits(&b, 8, profile_idc == 66 ? 0xc0 : profile_idc == 77 ? 0x40 : 0);
    bits(&b, 8, seq->level_idc);
    ue(&b, 0);
    if (profile_idc == 100) {
        ue(&b, 1); ue(&b, 0); ue(&b, 0);
        bits(&b, 2, 0);
    }
    ue(&b, 12); ue(&b, 0); ue(&b, 12); /* 16-bit frame_num and POC */
    ue(&b, 1); bits(&b, 1, 0);
    ue(&b, seq->picture_width_in_mbs - 1);
    ue(&b, seq->picture_height_in_mbs - 1);
    bits(&b, 2, 3); /* frame_mbs_only, direct_8x8_inference */
    bits(&b, 1, seq->frame_cropping_flag);
    if (seq->frame_cropping_flag) {
        ue(&b, 0); ue(&b, seq->frame_crop_right_offset);
        ue(&b, 0); ue(&b, seq->frame_crop_bottom_offset);
    }
    bits(&b, 1, 1); /* VUI */
    bits(&b, 2, 0); /* no aspect ratio or overscan */
    bits(&b, 1, 1); bits(&b, 3, 5); bits(&b, 1, c->full); bits(&b, 1, 1);
    bits(&b, 8, c->primaries); bits(&b, 8, c->transfer); bits(&b, 8, c->matrix);
    bits(&b, 1, 0); bits(&b, 1, 1);
    bits(&b, 32, c->den); bits(&b, 32, c->num * 2); bits(&b, 1, 1);
    bits(&b, 4, 0); /* HRD, pic_struct and bitstream restrictions */
    end_rbsp(&b);
    return packed(d, j, VAEncPackedHeaderSequence, &b);
}

static VAStatus pps(Driver *d, Job *j, bool cabac) {
    Bits b = nal(0x68);
    ue(&b, 0); ue(&b, 0);
    bits(&b, 1, cabac); bits(&b, 1, 0);
    ue(&b, 0); ue(&b, 0); ue(&b, 0);
    bits(&b, 3, 0);
    se(&b, 0); se(&b, 0); se(&b, 0);
    bits(&b, 3, 4); /* deblocking control present */
    end_rbsp(&b);
    return packed(d, j, VAEncPackedHeaderPicture, &b);
}

static VAStatus slice_header(Driver *d, Job *j, const VAEncSliceParameterBufferH264 *slice, bool cabac) {
    bool idr = !d->frame_num;
    Bits b = nal(idr ? 0x65 : 0x41);
    ue(&b, 0); ue(&b, slice->slice_type); ue(&b, 0);
    bits(&b, 16, d->frame_num);
    if (idr) ue(&b, slice->idr_pic_id);
    bits(&b, 16, slice->pic_order_cnt_lsb);
    if (!idr) bits(&b, 2, 0); /* use PPS L0 count and default ordering */
    bits(&b, idr ? 2 : 1, 0); /* reference marking */
    if (cabac && !idr) ue(&b, 0);
    se(&b, slice->slice_qp_delta);
    ue(&b, 0); se(&b, 0); se(&b, 0);
    return packed(d, j, VAEncPackedHeaderSlice, &b);
}

static int qp_delta(const Settings *c, bool idr) {
    if (c->mode != CQP) return 0;
    return (int)(idr ? c->qp_i : c->qp_p) - 26;
}

static uint8_t avc_level(const Settings *c, unsigned mw, unsigned mh) {
    if (c->level) return (uint8_t)c->level;
    uint64_t mbs = (uint64_t)mw * mh;
    uint64_t mbps = 0;
    if (c->den && mbs) {
        mbps = c->num > (UINT64_MAX - (c->den - 1)) / mbs ? UINT64_MAX : (mbs * c->num + c->den - 1) / c->den;
    }
    uint32_t br = c->peak > c->kbps ? c->peak : c->kbps;
    if (mbs <= 8704 && mbps <= 522240 && br <= 50000) return 42;
    if (mbs <= 36864 && mbps <= 2073600 && br <= 240000) return 52;
    return 62;
}

static VAStatus avc_params(Driver *d, Job *j, const Settings *c, unsigned cur, unsigned prev) {
    bool idr = !d->frame_num, cabac = c->profile != 66;
    unsigned mw = (c->width + 15) / 16, mh = (c->height + 15) / 16;
    if (idr) {
        VAEncSequenceParameterBufferH264 seq = {
            .level_idc = avc_level(c, mw, mh),
            .intra_period = c->keyint, .intra_idr_period = c->keyint, .ip_period = 1,
            .bits_per_second = c->kbps * 1000, .max_num_ref_frames = 1,
            .picture_width_in_mbs = mw, .picture_height_in_mbs = mh,
            .seq_fields.bits = { .chroma_format_idc = 1, .frame_mbs_only_flag = 1,
                .direct_8x8_inference_flag = 1, .log2_max_frame_num_minus4 = 12,
                .log2_max_pic_order_cnt_lsb_minus4 = 12 },
            .frame_cropping_flag = mw * 16 != c->width || mh * 16 != c->height,
            .frame_crop_right_offset = (mw * 16 - c->width) / 2,
            .frame_crop_bottom_offset = (mh * 16 - c->height) / 2,
            .vui_parameters_present_flag = 1, .num_units_in_tick = c->den, .time_scale = 2 * c->num,
            .vui_fields.bits = { .timing_info_present_flag = 1, .fixed_frame_rate_flag = 1 }
        };
        PARAM(VAEncSequenceParameterBufferType, seq);
        if (d->packed & VA_ENC_PACKED_HEADER_SEQUENCE) TRY(sps(d, j, c, &seq));
    }
    if (idr || d->retune) TRY(rate_control(d, j, c));
    VAPictureH264 invalid = { .picture_id = VA_INVALID_SURFACE, .flags = VA_PICTURE_H264_INVALID };
    VAEncPictureParameterBufferH264 pic = {
        .CurrPic = { .picture_id = cur, .frame_idx = d->frame_num, .flags = VA_PICTURE_H264_SHORT_TERM_REFERENCE,
                     .TopFieldOrderCnt = 2 * d->frame_num, .BottomFieldOrderCnt = 2 * d->frame_num },
        .coded_buf = j->coded, .frame_num = d->frame_num, .pic_init_qp = 26,
        .pic_fields.bits = { .idr_pic_flag = idr, .reference_pic_flag = 1, .entropy_coding_mode_flag = cabac,
                             .deblocking_filter_control_present_flag = 1 }
    };
    VAEncSliceParameterBufferH264 slice = {
        .num_macroblocks = mw * mh, .macroblock_info = VA_INVALID_ID, .slice_type = idr ? 2 : 0,
        .idr_pic_id = d->idr_id, .pic_order_cnt_lsb = 2 * d->frame_num, .slice_qp_delta = qp_delta(c, idr)
    };
    for (unsigned i = 0; i < 16; ++i) pic.ReferenceFrames[i] = invalid;
    for (unsigned i = 0; i < 32; ++i) slice.RefPicList0[i] = slice.RefPicList1[i] = invalid;
    if (!idr) {
        unsigned n = d->frame_num - 1;
        pic.ReferenceFrames[0] = slice.RefPicList0[0] = (VAPictureH264){
            .picture_id = prev, .frame_idx = n, .flags = VA_PICTURE_H264_SHORT_TERM_REFERENCE,
            .TopFieldOrderCnt = 2 * n, .BottomFieldOrderCnt = 2 * n
        };
    }
    PARAM(VAEncPictureParameterBufferType, pic);
    if (d->packed & VA_ENC_PACKED_HEADER_PICTURE) TRY(pps(d, j, cabac));
    PARAM(VAEncSliceParameterBufferType, slice);
    if (d->packed & VA_ENC_PACKED_HEADER_SLICE) TRY(slice_header(d, j, &slice, cabac));
    return VA_STATUS_SUCCESS;
}

/* H.265 7.3.1: layer 0, temporal ID 0. Each libva buffer holds one Annex B NAL. */
static Bits hevc_nal(unsigned type) {
    Bits b = nal(type << 1);
    bits(&b, 8, 1);
    return b;
}

static VAStatus hevc_packed(Driver *d, Job *j, unsigned type, Bits *b) {
    end_rbsp(b); /* byte_alignment() has the same stop bit for a slice header */
    if (b->n > sizeof(b->bytes) * 8) return VA_STATUS_ERROR_INVALID_PARAMETER;
    uint8_t data[sizeof(b->bytes)];
    unsigned n = 6; /* leave the four-byte prefix and two-byte NAL header intact */
    memcpy(data, b->bytes, n);
    for (unsigned i = n; i < b->n / 8; ++i) {
        uint8_t byte = b->bytes[i];
        if (!data[n-2] && !data[n-1] && byte <= 3) {
            if (n == sizeof(data)) return VA_STATUS_ERROR_INVALID_PARAMETER;
            data[n++] = 3;
        }
        if (n == sizeof(data)) return VA_STATUS_ERROR_INVALID_PARAMETER;
        data[n++] = byte;
    }
    VAEncPackedHeaderParameterBuffer p = { .type = type, .bit_length = n * 8, .has_emulation_bytes = 1 };
    PARAM(VAEncPackedHeaderParameterBufferType, p);
    return parameter(d, j, VAEncPackedHeaderDataBufferType, data, n);
}

static void hevc_profile(Bits *b, const VAEncSequenceParameterBufferHEVC *seq) {
    bits(b, 2, 0); bits(b, 1, seq->general_tier_flag); bits(b, 5, seq->general_profile_idc);
    /* A.3.2: Main streams are also compatible with Main 10. */
    bits(b, 32, seq->general_profile_idc == 1 ? 0x60000000 : 0x20000000);
    bits(b, 4, 0xb); /* progressive, non-packed, frame-only */
    bits(b, 32, 0); bits(b, 12, 0);
    bits(b, 8, seq->general_level_idc);
}

static void hevc_ordering(Bits *b) {
    bits(b, 1, 0); /* one sub-layer */
    ue(b, 1); ue(b, 0); ue(b, 0); /* current + previous picture, no reordering */
}

static VAStatus hevc_vps(Driver *d, Job *j, const VAEncSequenceParameterBufferHEVC *seq) {
    Bits b = hevc_nal(32);
    bits(&b, 4, 0); bits(&b, 2, 3); /* VPS 0, internal base layer available */
    bits(&b, 6, 0); bits(&b, 3, 0); bits(&b, 1, 1); bits(&b, 16, 0xffff);
    hevc_profile(&b, seq);
    hevc_ordering(&b);
    bits(&b, 6, 0); ue(&b, 0); /* max layer ID, additional layer sets */
    bits(&b, 2, 0); /* timing lives in the SPS; no extension */
    return hevc_packed(d, j, VAEncPackedHeaderHEVC_VPS, &b);
}

enum { HEVC_POC_BITS = 16 };

static VAStatus hevc_sps(Driver *d, Job *j, const Settings *c, const VAEncSequenceParameterBufferHEVC *seq) {
    Bits b = hevc_nal(33);
    bits(&b, 4, 0); bits(&b, 3, 0); bits(&b, 1, 1);
    hevc_profile(&b, seq);
    ue(&b, 0); ue(&b, seq->seq_fields.bits.chroma_format_idc);
    unsigned w = seq->pic_width_in_luma_samples, h = seq->pic_height_in_luma_samples;
    ue(&b, w); ue(&b, h);
    bool crop = w != c->width || h != c->height;
    bits(&b, 1, crop);
    if (crop) {
        ue(&b, 0); ue(&b, (w - c->width) / 2);
        ue(&b, 0); ue(&b, (h - c->height) / 2);
    }
    ue(&b, seq->seq_fields.bits.bit_depth_luma_minus8);
    ue(&b, seq->seq_fields.bits.bit_depth_chroma_minus8);
    ue(&b, HEVC_POC_BITS - 4);
    hevc_ordering(&b);
    ue(&b, seq->log2_min_luma_coding_block_size_minus3);
    ue(&b, seq->log2_diff_max_min_luma_coding_block_size);
    ue(&b, seq->log2_min_transform_block_size_minus2);
    ue(&b, seq->log2_diff_max_min_transform_block_size);
    ue(&b, seq->max_transform_hierarchy_depth_inter);
    ue(&b, seq->max_transform_hierarchy_depth_intra);
    bits(&b, 1, 0); /* no scaling lists */
    bits(&b, 1, seq->seq_fields.bits.amp_enabled_flag);
    bits(&b, 1, seq->seq_fields.bits.sample_adaptive_offset_enabled_flag);
    bits(&b, 1, 0); /* no PCM */
    ue(&b, 1); /* one short-term RPS: use only POC - 1 */
    ue(&b, 1); ue(&b, 0); ue(&b, 0); bits(&b, 1, 1);
    bits(&b, 2, 0); /* no long-term references or temporal MVP */
    bits(&b, 1, seq->seq_fields.bits.strong_intra_smoothing_enabled_flag);
    bits(&b, 1, 1); /* VUI, Annex E */
    bits(&b, 2, 0); /* no aspect ratio or overscan */
    bits(&b, 1, 1); bits(&b, 3, 5); bits(&b, 1, c->full); bits(&b, 1, 1);
    bits(&b, 8, c->primaries); bits(&b, 8, c->transfer); bits(&b, 8, c->matrix);
    bits(&b, 5, 0); /* chroma location, neutral chroma, fields, frame info, display window */
    bits(&b, 1, 1); bits(&b, 32, seq->vui_num_units_in_tick); bits(&b, 32, seq->vui_time_scale);
    bits(&b, 4, 0); /* proportional timing, HRD, restrictions, SPS extension */
    return hevc_packed(d, j, VAEncPackedHeaderHEVC_SPS, &b);
}

static VAStatus hevc_pps(Driver *d, Job *j, const VAEncPictureParameterBufferHEVC *pic) {
    Bits b = hevc_nal(34);
    ue(&b, pic->slice_pic_parameter_set_id); ue(&b, 0);
    bits(&b, 7, 0); /* dependent slices, output, extra bits, sign hiding, CABAC init */
    ue(&b, pic->num_ref_idx_l0_default_active_minus1);
    ue(&b, pic->num_ref_idx_l1_default_active_minus1);
    se(&b, (int)pic->pic_init_qp - 26);
    bits(&b, 2, 0); /* constrained intra, transform skip */
    bits(&b, 1, pic->pic_fields.bits.cu_qp_delta_enabled_flag);
    if (pic->pic_fields.bits.cu_qp_delta_enabled_flag) ue(&b, pic->diff_cu_qp_delta_depth);
    se(&b, pic->pps_cb_qp_offset); se(&b, pic->pps_cr_qp_offset);
    bits(&b, 6, 0); /* slice chroma offsets, weighting, bypass, tiles, WPP */
    bits(&b, 1, pic->pic_fields.bits.pps_loop_filter_across_slices_enabled_flag);
    bits(&b, 3, 0); /* default deblocking, no scaling lists or list modifications */
    ue(&b, pic->log2_parallel_merge_level_minus2);
    bits(&b, 2, 0); /* no slice header or PPS extensions */
    return hevc_packed(d, j, VAEncPackedHeaderHEVC_PPS, &b);
}

static VAStatus hevc_slice(Driver *d, Job *j, const VAEncPictureParameterBufferHEVC *pic,
                           const VAEncSliceParameterBufferHEVC *slice) {
    Bits b = hevc_nal(pic->nal_unit_type);
    bool idr = pic->pic_fields.bits.idr_pic_flag;
    bits(&b, 1, 1); /* first and only slice */
    if (idr) bits(&b, 1, pic->pic_fields.bits.no_output_of_prior_pics_flag);
    ue(&b, slice->slice_pic_parameter_set_id); ue(&b, slice->slice_type);
    if (!idr) {
        bits(&b, HEVC_POC_BITS, pic->decoded_curr_pic.pic_order_cnt);
        bits(&b, 1, 1); /* use the SPS reference set */
    }
    if (d->sao) {
        bits(&b, 1, slice->slice_fields.bits.slice_sao_luma_flag);
        bits(&b, 1, slice->slice_fields.bits.slice_sao_chroma_flag);
    }
    if (!idr) {
        bits(&b, 1, 0); /* use the default L0 (and L1 for B) count */
        if (!slice->slice_type) bits(&b, 1, slice->slice_fields.bits.mvd_l1_zero_flag);
        ue(&b, 5 - slice->max_num_merge_cand);
    }
    se(&b, slice->slice_qp_delta);
    /* Send the slice header unescaped (has_emulation_bytes=0): iHD always turns
     * on hardware emulation insertion for packed slice headers and truncates
     * SkipEmulByteCnt to 4 bits when given has_emulation_bytes=1. */
    end_rbsp(&b);
    return packed(d, j, VAEncPackedHeaderHEVC_Slice, &b);
}

static VAStatus hevc_params(Driver *d, Job *j, const Settings *c, unsigned cur, unsigned prev) {
    bool idr = !d->frame_num, ldb = !idr && d->low_delay_b, ten = c->format == BLOOD_DRM_P010;
    unsigned ctu = 1u << d->ctu_log2;
    if (idr) {
        VAEncSequenceParameterBufferHEVC seq = {
            .general_profile_idc = ten ? 2 : 1,
            .general_level_idc = c->level ? c->level : d->width * d->height <= 2228224 ? 123 : 153,
            .intra_period = c->keyint, .intra_idr_period = c->keyint, .ip_period = 1,
            .bits_per_second = c->kbps * 1000, .pic_width_in_luma_samples = d->width,
            .pic_height_in_luma_samples = d->height,
            .seq_fields.bits = { .chroma_format_idc = 1, .bit_depth_luma_minus8 = ten ? 2 : 0,
                .bit_depth_chroma_minus8 = ten ? 2 : 0, .strong_intra_smoothing_enabled_flag = d->smoothing,
                .amp_enabled_flag = d->amp, .sample_adaptive_offset_enabled_flag = d->sao, .low_delay_seq = 1 },
            .log2_min_luma_coding_block_size_minus3 = d->min_cb - 3,
            .log2_diff_max_min_luma_coding_block_size = d->ctu_log2 - d->min_cb,
            .log2_min_transform_block_size_minus2 = d->min_tb - 2,
            .log2_diff_max_min_transform_block_size = d->max_tb - d->min_tb,
            .max_transform_hierarchy_depth_inter = d->depth_inter, .max_transform_hierarchy_depth_intra = d->depth_intra,
            .vui_parameters_present_flag = 1, .vui_fields.bits.vui_timing_info_present_flag = 1,
            .vui_num_units_in_tick = c->den, .vui_time_scale = c->num
        };
        PARAM(VAEncSequenceParameterBufferType, seq);
        if (d->packed & VA_ENC_PACKED_HEADER_SEQUENCE) {
            TRY(hevc_vps(d, j, &seq));
            TRY(hevc_sps(d, j, c, &seq));
        }
    }
    VAPictureHEVC invalid = { .picture_id = VA_INVALID_SURFACE, .flags = VA_PICTURE_HEVC_INVALID };
    VAEncPictureParameterBufferHEVC pic = {
        .decoded_curr_pic = { .picture_id = cur, .pic_order_cnt = d->frame_num },
        .coded_buf = j->coded, .collocated_ref_pic_index = 0xff, .pic_init_qp = 26,
        .nal_unit_type = idr ? 19 : 1,
        .pic_fields.bits = { .idr_pic_flag = idr, .coding_type = idr ? 1 : ldb ? 3 : 2, .reference_pic_flag = 1,
                             .cu_qp_delta_enabled_flag = d->cu_qp_delta }
    };
    VAEncSliceParameterBufferHEVC slice = {
        .num_ctu_in_slice = ((d->width + ctu - 1) / ctu) * ((d->height + ctu - 1) / ctu),
        .slice_type = idr ? 2 : ldb ? 0 : 1, .max_num_merge_cand = 5, .slice_qp_delta = qp_delta(c, idr),
        .slice_fields.bits = { .last_slice_of_pic_flag = 1, .slice_sao_luma_flag = d->sao,
                               .slice_sao_chroma_flag = d->sao }
    };
    for (unsigned i = 0; i < 15; ++i)
        pic.reference_frames[i] = slice.ref_pic_list0[i] = slice.ref_pic_list1[i] = invalid;
    if (!idr) {
        VAPictureHEVC ref = {
            .picture_id = prev, .pic_order_cnt = d->frame_num - 1, .flags = VA_PICTURE_HEVC_RPS_ST_CURR_BEFORE
        };
        pic.reference_frames[0] = slice.ref_pic_list0[0] = ref;
        if (ldb) slice.ref_pic_list1[0] = ref;
    }
    PARAM(VAEncPictureParameterBufferType, pic);
    /* iHD zeroes its picture struct in ParsePicParams, so send rate control
     * afterwards to keep VDEnc's default BRCMinQp/BRCMaxQp intact. */
    if (idr || d->retune) TRY(rate_control(d, j, c));
    if (idr && (d->packed & VA_ENC_PACKED_HEADER_PICTURE)) TRY(hevc_pps(d, j, &pic));
    PARAM(VAEncSliceParameterBufferType, slice);
    if (d->packed & VA_ENC_PACKED_HEADER_SLICE) TRY(hevc_slice(d, j, &pic, &slice));
    return VA_STATUS_SUCCESS;
}

static uint32_t frame_index(uint64_t serial) {
    uint64_t i = serial ? serial - 1 : 0;
    return i > UINT32_MAX ? UINT32_MAX : (uint32_t)i;
}

static VAStatus encode(Driver *d, Job *j, const Settings *c, const BloodDmaSurface *v, uint32_t *step) {
    uint64_t t0 = now_ns(), check_ns = 0;
    if (!v->mapping) {
        *step = STEP_IMPORT;
        TRY(import_prime(d, j, v));
        d->timing.upload_mode = UPLOAD_PRIME;
    } else if (upload_copy(d, j->target, v, &check_ns)) {
        d->timing.upload_mode = UPLOAD_COPY;
    } else if (!upload_image(d, j->target, v, true)) {
        d->timing.upload_mode = UPLOAD_DERIVE;
    } else {
        *step = STEP_UPLOAD;
        TRY(upload_image(d, j->target, v, false));
        d->timing.upload_mode = UPLOAD_PUT;
    }
    uint64_t up_ns = elapsed_ns(t0);
    up_ns = up_ns > check_ns ? up_ns - check_ns : 0;
    uint64_t t1 = now_ns();
    unsigned idx = (j->in.serial - 1) % RECON;
    unsigned cur = d->surfaces[RING + idx], prev = d->surfaces[RING + (idx + RECON - 1) % RECON];
    *step = STEP_PARAMS;
    if (c->codec == AVC) TRY(avc_params(d, j, c, cur, prev));
    else TRY(hevc_params(d, j, c, cur, prev));
    *step = STEP_BEGIN;
    TRY(va.BeginPicture(d->display, d->context, j->target));
    VAStatus rc = va.RenderPicture(d->display, d->context, j->buffers, j->count);
    VAStatus end = va.EndPicture(d->display, d->context);
    uint64_t sub_ns = elapsed_ns(t1);
    if (rc) { *step = STEP_RENDER; return rc; }
    if (end) { *step = STEP_END; return end; }
    d->timing.upload_ns += up_ns;
    d->timing.submit_ns += sub_ns;
    ++d->timing.submitted;
    return VA_STATUS_SUCCESS;
}

/* Record the first mapped coded buffer once per session, including when a
 * segment or enqueue check rejects it, so smoke reports show what arrived. */
static void inspect_coded(Session *s, VACodedBufferSegment *list) {
    Driver *d = s->driver;
    if (d->diag.flags & DIAG_HAS_CODED) return;
    d->diag.flags |= DIAG_HAS_CODED;
    bool avc = s->c.codec == AVC;
    unsigned state = 0; /* 0..2: consecutive zeros, 3: saw 00 00 01 */
    size_t total = 0, scanned = 0;
    const size_t scan_limit = 1024 * 1024;
    for (VACodedBufferSegment *p = list; p; p = p->next) {
        if (d->diag.segments >= 4096) { d->diag.flags |= DIAG_BAD_SEG; break; }
        ++d->diag.segments;
        d->diag.seg_status |= p->status;
        if (p->bit_offset && !d->diag.bit_offset) d->diag.bit_offset = p->bit_offset;
        if (!p->buf || p->bit_offset || total > MAX_SAMPLE || p->size > MAX_SAMPLE - total)
            d->diag.flags |= DIAG_BAD_SEG;
        total = p->size > UINT32_MAX - total ? UINT32_MAX : total + p->size;
        if (!p->buf || p->bit_offset || p->size > MAX_SAMPLE || s->c.codec == AV1 ||
            (p->status & (VA_CODED_BUF_STATUS_BAD_BITSTREAM | VA_CODED_BUF_STATUS_FRAME_SIZE_OVERFLOW |
                          VA_CODED_BUF_STATUS_SLICE_OVERFLOW_MASK)) ||
            scanned >= scan_limit || (d->diag.flags & DIAG_NALS_MORE)) { state = 0; continue; }
        const uint8_t *src = p->buf;
        size_t take = p->size < scan_limit - scanned ? p->size : scan_limit - scanned;
        for (size_t i = 0; i < take; ++i) {
            uint8_t b = src[i];
            if (state == 3) {
                if (d->diag.nal_count < DIAG_MAX_NALS)
                    d->first_nals[d->diag.nal_count++] = (uint8_t)(avc ? (b & 31) : ((b >> 1) & 63));
                else { d->diag.flags |= DIAG_NALS_MORE; break; }
                state = b == 0 ? 1 : 0;
            } else if (b == 0) {
                if (state < 2) ++state;
            } else if (b == 1 && state == 2) {
                state = 3;
            } else {
                state = 0;
            }
        }
        scanned += take;
    }
    d->diag.coded_bytes = (uint32_t)total;
}

static int copy_coded(Session *s, Job *j, VACodedBufferSegment *list, uint32_t *step) {
    *step = STEP_CODED;
    inspect_coded(s, list);
    size_t n = 0;
    unsigned count = 0;
    for (VACodedBufferSegment *p = list; p; p = p->next) {
        if (++count > 4096 || !p->buf || p->bit_offset || p->size > MAX_SAMPLE - n ||
            (p->status & (VA_CODED_BUF_STATUS_BAD_BITSTREAM | VA_CODED_BUF_STATUS_FRAME_SIZE_OVERFLOW |
                          VA_CODED_BUF_STATUS_SLICE_OVERFLOW_MASK))) return FAULT;
        n += p->size;
    }
    if (!n) return FAULT;
    if (!list->next) { *step = STEP_ENQUEUE; return enqueue(s, j->in.out, list->buf, n); }
    uint8_t *data = malloc(n);
    if (!data) return FAULT;
    size_t at = 0;
    for (VACodedBufferSegment *p = list; p; p = p->next) {
        memcpy(data + at, p->buf, p->size);
        at += p->size;
    }
    *step = STEP_ENQUEUE;
    int rc = enqueue(s, j->in.out, data, n);
    free(data);
    return rc;
}

/* A terminal driver error still returns each accepted input exactly once.
 * Destroy the context before allowing the owner to recycle an in-flight fd. */
static int failed(Session *s, VAStatus status, uint32_t step, uint32_t frame) {
    Driver *d = s->driver;
    s->status = status;
    s->failed = true;
    d->diag.step = step;
    d->diag.frame = frame;
    if ((s->c.mode == CBR || s->c.mode == VBR) && d->timing.retired == 0 && frame == 0 &&
        status == VA_STATUS_ERROR_ENCODING_ERROR &&
        step != STEP_ENQUEUE && step != STEP_IMPORT && step != STEP_UPLOAD) {
        mark_brc_blocked(s->c.codec, d->entry);
    }
    if (d->display) destroy_context(d);
    while (s->pending) {
        Job *j = &d->jobs[d->head++ % RING];
        complete(s, j->in.surface);
        cancel(j->in.out.token);
        --s->pending;
    }
    return FAULT;
}

static int retire(Session *s, bool wait) {
    Driver *d = s->driver;
    Job *j = &d->jobs[d->head % RING];
    uint32_t frame = frame_index(j->in.serial);
    uint64_t t0 = now_ns();
    VAStatus status;
    if (wait) {
        status = va.SyncSurface(d->display, j->target);
        if (status) return failed(s, status, STEP_SYNC, frame);
    } else {
        VASurfaceStatus state;
        status = va.QuerySurfaceStatus(d->display, j->target, &state);
        if (status) return failed(s, status, STEP_QUERY, frame);
        if (state != VASurfaceReady) { d->timing.wait_ns += elapsed_ns(t0); return 0; }
    }
    void *ptr = NULL;
    status = va.MapBuffer(d->display, j->coded, &ptr);
    if (status) return failed(s, status, STEP_MAP, frame);
    uint32_t step = STEP_CODED;
    int rc = copy_coded(s, j, ptr, &step);
    status = va.UnmapBuffer(d->display, j->coded);
    uint64_t wait_ns = elapsed_ns(t0);
    if (rc) return failed(s, VA_STATUS_ERROR_ENCODING_ERROR, step, frame);
    complete(s, j->in.surface);
    recycle(d, j);
    ++d->head;
    --s->pending;
    if (status) return failed(s, status, STEP_UNMAP, frame);
    d->timing.wait_ns += wait_ns;
    if (d->timing.retired == 0 && (s->c.mode == CBR || s->c.mode == VBR))
        mark_brc_verified(s->c.codec, d->entry);
    ++d->timing.retired;
    return 0;
}

static int drain(Session *s, bool flush) {
    while (s->pending) {
        int rc = retire(s, flush);
        if (rc || !flush) return rc;
    }
    return 0;
}

static int submit(Session *s, const BloodDmaSurface *v, Input in) {
    Driver *d = s->driver;
    if (s->pending == RING) {
        int rc = retire(s, true);
        if (rc) return rc;
    }
    unsigned i = (d->head + s->pending) % RING;
    Job *j = &d->jobs[i];
    j->target = d->surfaces[i];
    bool idr = in.force || d->frame_num >= s->c.keyint || d->frame_num >= 65535;
    if (idr) { d->frame_num = 0; d->idr_id ^= 1; }
    j->in = in;
    j->in.out.kind = idr ? 0 : 1;
    uint32_t step = STEP_NONE;
    VAStatus rc = encode(d, j, &s->c, v, &step);
    if (rc) return failed(s, rc, step, frame_index(in.serial));
    ++s->pending;
    ++d->frame_num;
    d->retune = false;
    return 0;
}

static int change(Session *s, uint32_t op, uint32_t value) {
    Driver *d = s->driver;
    if (op == 2) { s->c.constrained = !!value; return 0; }
    /* Reusable drain fence (unlike op 3, leaves eos false). Op 4 is reserved
     * for mark_aborted in blood_video_queue.h. */
    if (op == 5) return drain(s, true);
    if (op != 1) return INVALID;
    s->c.kbps = value;
    if (s->c.mode == CBR || s->c.peak < value) s->c.peak = value;
    d->retune = true;
    return 0;
}

uint32_t blood_vaapi_diag(uint64_t id, Diag *out, uint8_t *nals, size_t cap) {
    Session *s = get(id);
    if (!s) return 0;
    Driver *d = s->driver;
    if (!d || !out) return (uint32_t)put(s, 0);
    *out = d->diag;
    uint32_t n = d->diag.nal_count;
    if (n > cap) n = (uint32_t)cap;
    if (n && nals) memcpy(nals, d->first_nals, n);
    put(s, 0);
    return 1;
}

uint32_t blood_vaapi_timing(uint64_t id, Timing *out) {
    Session *s = get(id);
    if (!s) return 0;
    Driver *d = s->driver;
    if (!d || !out) return (uint32_t)put(s, 0);
    *out = d->timing;
    put(s, 0);
    return 1;
}
