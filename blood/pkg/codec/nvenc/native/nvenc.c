#define _GNU_SOURCE
#define PACKET_BANK 0x4e56
#define LEAF(name) blood_nvenc_##name
#include "../../../frame/dmabuf/include/blood_video_queue.h"
#include "nvEncodeAPI.h"

#include <dlfcn.h>
#include <fcntl.h>
#include <unistd.h>

/* CUDA Driver API, Linux LP64. The v2 entry points use size_t and 64-bit
 * device pointers. Driver libraries are process-wide, contexts per session. */
typedef uint64_t CUdeviceptr;
typedef struct {
    size_t srcXInBytes, srcY;
    int srcMemoryType;
    const void *srcHost;
    CUdeviceptr srcDevice;
    void *srcArray;
    size_t srcPitch, dstXInBytes, dstY;
    int dstMemoryType;
    void *dstHost;
    CUdeviceptr dstDevice;
    void *dstArray;
    size_t dstPitch, WidthInBytes, Height;
} Copy2D;

typedef struct {
    int type;
    union { int fd; void *win32[2]; } handle;
    uint64_t size;
    uint32_t flags, reserved[16];
} External;
typedef struct { uint64_t offset, size; uint32_t flags, reserved[16]; } Region;
enum { CU_EXTERNAL_MEMORY_HANDLE_TYPE_OPAQUE_FD = 1, HOST = 1, DEVICE = 2 };

static struct {
    int (*init)(unsigned);
    int (*device)(int *, int);
    int (*create)(void **, unsigned, int);
    int (*destroy)(void *);
    int (*push)(void *);
    int (*pop)(void **);
    int (*alloc)(CUdeviceptr *, size_t);
    int (*free)(CUdeviceptr);
    int (*copy)(const Copy2D *);
    int (*import)(void **, const External *);
    int (*map)(CUdeviceptr *, void *, const Region *);
    int (*release)(void *);
} cu;
static NV_ENCODE_API_FUNCTION_LIST api;
static pthread_once_t once = PTHREAD_ONCE_INIT;
static bool available;

static void load(void) {
    void *cuda = dlopen("libcuda.so.1", RTLD_NOW | RTLD_LOCAL);
    void *enc = dlopen("libnvidia-encode.so.1", RTLD_NOW | RTLD_LOCAL);
    if (!cuda || !enc) return;
    NVENCSTATUS (*version)(uint32_t *) = dlsym(enc, "NvEncodeAPIGetMaxSupportedVersion");
    NVENCSTATUS (*init)(NV_ENCODE_API_FUNCTION_LIST *) = dlsym(enc, "NvEncodeAPICreateInstance");
    uint32_t ver = 0;
    if (!version || !init || version(&ver) || ver < (NVENCAPI_MAJOR_VERSION << 4)) return;
#define CUDA(field, symbol) if (!(cu.field = dlsym(cuda, symbol))) return
    CUDA(init, "cuInit");
    CUDA(device, "cuDeviceGet");
    CUDA(create, "cuCtxCreate_v2");
    CUDA(destroy, "cuCtxDestroy_v2");
    CUDA(push, "cuCtxPushCurrent_v2");
    CUDA(pop, "cuCtxPopCurrent_v2");
    CUDA(alloc, "cuMemAlloc_v2");
    CUDA(free, "cuMemFree_v2");
    CUDA(copy, "cuMemcpy2D_v2");
#undef CUDA
    cu.import = dlsym(cuda, "cuImportExternalMemory");
    cu.map = dlsym(cuda, "cuExternalMemoryGetMappedBuffer");
    cu.release = dlsym(cuda, "cuDestroyExternalMemory");
    api.version = NV_ENCODE_API_FUNCTION_LIST_VER;
    available = !cu.init(0) && !init(&api);
}

enum { RING = 10 };
typedef struct {
    CUdeviceptr device;
    NV_ENC_REGISTERED_PTR registered;
    NV_ENC_INPUT_PTR mapped;
    NV_ENC_OUTPUT_PTR bitstream;
    NV_ENC_REGISTERED_PTR direct;
    void *external;
    CUdeviceptr external_ptr;
    int external_fd;
    uint64_t borrowed;
    int64_t dts;
} Buffer;
typedef struct {
    void *ctx, *encoder;
    NV_ENC_INITIALIZE_PARAMS init;
    NV_ENC_CONFIG config;
    NV_ENC_BUFFER_FORMAT format;
    unsigned pitch, row, depth, head;
    Buffer buffers[RING];
    Input reorder[RING];
} Driver;

static int open_device(Driver *d) {
    pthread_once(&once, load);
    int device;
    if (!available || cu.device(&device, 0) || cu.create(&d->ctx, 4, device)) return DISABLED;
    NV_ENC_OPEN_ENCODE_SESSION_EX_PARAMS p = {
        .version = NV_ENC_OPEN_ENCODE_SESSION_EX_PARAMS_VER,
        .deviceType = NV_ENC_DEVICE_TYPE_CUDA, .device = d->ctx, .apiVersion = NVENCAPI_VERSION
    };
    NVENCSTATUS status = api.nvEncOpenEncodeSessionEx(&p, &d->encoder);
    if (status) {
        cu.destroy(d->ctx);
        d->ctx = NULL;
        return status == NV_ENC_ERR_OUT_OF_MEMORY ? FULL : DISABLED;
    }
    return 0;
}

static void pop(void) { void *old; cu.pop(&old); }

static int cap(Driver *d, GUID codec, NV_ENC_CAPS key) {
    NV_ENC_CAPS_PARAM p = { .version = NV_ENC_CAPS_PARAM_VER, .capsToQuery = key };
    int result = 0;
    return api.nvEncGetEncodeCaps(d->encoder, codec, &p, &result) ? 0 : result;
}

static bool equal(GUID a, GUID b) { return !memcmp(&a, &b, sizeof(a)); }

uint32_t blood_nvenc_probe(uint32_t *width, uint32_t *height) {
    *width = *height = 0;
    Driver d = {0};
    if (open_device(&d)) return 0;
    GUID ids[32];
    uint32_t count = 0, mask = 0;
    if (!api.nvEncGetEncodeGUIDs(d.encoder, ids, 32, &count)) {
        for (unsigned i = 0; i < count && i < 32; ++i) {
            GUID g = ids[i];
            if (equal(g, NV_ENC_CODEC_AV1_GUID)) { mask |= AV1; continue; }
            if (equal(g, NV_ENC_CODEC_H264_GUID)) mask |= AVC;
            else if (equal(g, NV_ENC_CODEC_HEVC_GUID)) {
                mask |= HEVC;
                if (cap(&d, g, NV_ENC_CAPS_SUPPORT_10BIT_ENCODE)) mask |= TEN_BIT;
            } else continue;
            if (cap(&d, g, NV_ENC_CAPS_NUM_MAX_BFRAMES)) mask |= B_FRAMES;
            if (cap(&d, g, NV_ENC_CAPS_SUPPORT_DYN_BITRATE_CHANGE)) mask |= DYNAMIC;
            uint32_t w = cap(&d, g, NV_ENC_CAPS_WIDTH_MAX);
            uint32_t h = cap(&d, g, NV_ENC_CAPS_HEIGHT_MAX);
            if (w > *width) *width = w;
            if (h > *height) *height = h;
        }
    }
    api.nvEncDestroyEncoder(d.encoder);
    cu.destroy(d.ctx);
    return mask;
}

static void rate(NV_ENC_RC_PARAMS *r, const Settings *c) {
    r->rateControlMode = c->mode == CBR ? NV_ENC_PARAMS_RC_CBR :
                         c->mode == CQP ? NV_ENC_PARAMS_RC_CONSTQP : NV_ENC_PARAMS_RC_VBR;
    r->averageBitRate = c->kbps * 1000;
    r->maxBitRate = c->peak * 1000;
    if (c->mode == CBR || c->mode == VBR) {
        /* Hold the target over one second without starving periodic IDRs. */
        r->vbvBufferSize = (c->mode == CBR ? c->kbps : c->peak) * 1000;
        r->vbvInitialDelay = r->vbvBufferSize;
    }
    r->constQP = (NV_ENC_QP){ .qpIntra = c->qp_i, .qpInterP = c->qp_p, .qpInterB = c->qp_b };
    r->targetQuality = c->mode >= QVBR ? 1 + (100 - c->quality) * 50 / 100 : 0;
    r->targetQualityLSB = 0;
    /* Lookahead is bounded at zero even for normal load: no hidden retention
     * beyond the negotiated reorder depth. P1/P4 avoid expensive presets. */
    r->enableLookahead = 0;
    r->lookaheadDepth = 0;
    r->enableAQ = !c->constrained && c->mode != CQP && !c->low;
    r->enableTemporalAQ = 0;
    r->zeroReorderDelay = !c->bframes;
    r->multiPass = c->constrained || c->mode == CQP || c->low ? NV_ENC_MULTI_PASS_DISABLED :
                   NV_ENC_TWO_PASS_QUARTER_RESOLUTION;
}

static int configure(Session *s, Driver *d) {
    Settings *c = &s->c;
    bool avc = c->codec == AVC, ten = c->format == BLOOD_DRM_P010;
    if ((!avc && c->codec != HEVC) || (avc && ten)) return INVALID;
    GUID codec = avc ? NV_ENC_CODEC_H264_GUID : NV_ENC_CODEC_HEVC_GUID;
    if (c->width > (unsigned)cap(d, codec, NV_ENC_CAPS_WIDTH_MAX) ||
        c->height > (unsigned)cap(d, codec, NV_ENC_CAPS_HEIGHT_MAX) ||
        c->bframes > (unsigned)cap(d, codec, NV_ENC_CAPS_NUM_MAX_BFRAMES) ||
        (ten && !cap(d, codec, NV_ENC_CAPS_SUPPORT_10BIT_ENCODE))) return INVALID;
    GUID preset = c->preset == 0 || c->constrained ? NV_ENC_PRESET_P1_GUID : NV_ENC_PRESET_P4_GUID;
    NV_ENC_TUNING_INFO tune = c->low ? NV_ENC_TUNING_INFO_LOW_LATENCY : NV_ENC_TUNING_INFO_HIGH_QUALITY;
    NV_ENC_PRESET_CONFIG pc = { .version = NV_ENC_PRESET_CONFIG_VER, .presetCfg.version = NV_ENC_CONFIG_VER };
    if (api.nvEncGetEncodePresetConfigEx(d->encoder, codec, preset, tune, &pc)) return DISABLED;
    NV_ENC_CONFIG *cfg = &d->config;
    *cfg = pc.presetCfg;
    cfg->version = NV_ENC_CONFIG_VER;
    cfg->gopLength = c->keyint;
    cfg->frameIntervalP = c->bframes + 1;
    cfg->frameFieldMode = NV_ENC_PARAMS_FRAME_FIELD_MODE_FRAME;
    rate(&cfg->rcParams, c);
    NV_ENC_CONFIG_H264_VUI_PARAMETERS vui = {
        .videoSignalTypePresentFlag = 1, .videoFormat = NV_ENC_VUI_VIDEO_FORMAT_UNSPECIFIED,
        .videoFullRangeFlag = c->full, .colourDescriptionPresentFlag = 1,
        .colourPrimaries = c->primaries, .transferCharacteristics = c->transfer, .colourMatrix = c->matrix
    };
    if (avc) {
        cfg->profileGUID = c->profile == 66 ? NV_ENC_H264_PROFILE_BASELINE_GUID :
                           c->profile == 77 ? NV_ENC_H264_PROFILE_MAIN_GUID : NV_ENC_H264_PROFILE_HIGH_GUID;
        NV_ENC_CONFIG_H264 *h = &cfg->encodeCodecConfig.h264Config;
        h->level = c->level;
        h->idrPeriod = c->keyint;
        h->chromaFormatIDC = 1;
        h->inputBitDepth = h->outputBitDepth = NV_ENC_BIT_DEPTH_8;
        h->enableFillerDataInsertion = c->mode == CBR;
        h->h264VUIParameters = vui;
    } else {
        cfg->profileGUID = ten ? NV_ENC_HEVC_PROFILE_MAIN10_GUID : NV_ENC_HEVC_PROFILE_MAIN_GUID;
        NV_ENC_CONFIG_HEVC *h = &cfg->encodeCodecConfig.hevcConfig;
        h->level = c->level;
        h->idrPeriod = c->keyint;
        h->chromaFormatIDC = 1;
        h->inputBitDepth = h->outputBitDepth = ten ? NV_ENC_BIT_DEPTH_10 : NV_ENC_BIT_DEPTH_8;
        h->enableFillerDataInsertion = c->mode == CBR;
        h->hevcVUIParameters = vui;
    }
    d->init = (NV_ENC_INITIALIZE_PARAMS){
        .version = NV_ENC_INITIALIZE_PARAMS_VER, .encodeGUID = codec, .presetGUID = preset,
        .encodeWidth = c->width, .encodeHeight = c->height, .darWidth = c->width, .darHeight = c->height,
        .maxEncodeWidth = c->width, .maxEncodeHeight = c->height, .frameRateNum = c->num,
        .frameRateDen = c->den, .enablePTD = 1, .tuningInfo = tune, .encodeConfig = cfg
    };
    if (api.nvEncInitializeEncoder(d->encoder, &d->init)) return INVALID;
    NV_ENC_SEQUENCE_PARAM_PAYLOAD seq = {
        .version = NV_ENC_SEQUENCE_PARAM_PAYLOAD_VER, .inBufferSize = sizeof(s->header),
        .spsppsBuffer = s->header, .outSPSPPSPayloadSize = &s->header_size
    };
    if (api.nvEncGetSequenceParams(d->encoder, &seq) || !s->header_size || s->header_size > MAX_HEADER)
        return FAULT;
    d->format = ten ? NV_ENC_BUFFER_FORMAT_YUV420_10BIT :
                c->format == BLOOD_DRM_AR24 ? NV_ENC_BUFFER_FORMAT_ARGB : NV_ENC_BUFFER_FORMAT_NV12;
    d->row = c->width * (ten ? 2 : c->format == BLOOD_DRM_AR24 ? 4 : 1);
    d->pitch = (d->row + 255) & ~255u;
    d->depth = c->bframes ? c->bframes + 5 : 1;
    size_t lines = c->height + (c->format == BLOOD_DRM_AR24 ? 0 : c->height / 2);
    for (unsigned i = 0; i < d->depth; ++i) {
        Buffer *b = &d->buffers[i];
        if (cu.alloc(&b->device, d->pitch * lines)) return FAULT;
        NV_ENC_REGISTER_RESOURCE reg = {
            .version = NV_ENC_REGISTER_RESOURCE_VER, .resourceType = NV_ENC_INPUT_RESOURCE_TYPE_CUDADEVICEPTR,
            .width = c->width, .height = c->height, .pitch = d->pitch,
            .resourceToRegister = (void *)b->device, .bufferFormat = d->format, .bufferUsage = NV_ENC_INPUT_IMAGE
        };
        if (api.nvEncRegisterResource(d->encoder, &reg)) return FAULT;
        b->registered = reg.registeredResource;
        NV_ENC_CREATE_BITSTREAM_BUFFER bs = { .version = NV_ENC_CREATE_BITSTREAM_BUFFER_VER };
        if (api.nvEncCreateBitstreamBuffer(d->encoder, &bs)) return FAULT;
        b->bitstream = bs.bitstreamBuffer;
    }
    return 0;
}

static int start(Session *s) {
    Driver *d = s->driver = calloc(1, sizeof(*d));
    if (!d) return FAULT;
    int rc = open_device(d);
    if (rc) return rc;
    rc = configure(s, d);
    pop();
    return rc;
}

/* An opaque Vulkan allocation can stay registered across submissions. Keep
 * our own descriptor for identity: a recycled token or fd number is not proof
 * of shared storage. Hosts before F_DUPFD_QUERY use the existing copy path. */
static bool same_file(int a, int b) {
    return a == b || fcntl(a, 1027 /* F_DUPFD_QUERY */, b) == 1;
}

static bool contiguous(Driver *d, const BloodDmaSurface *v) {
    const BloodDmaImport *im = &v->image;
    const BloodDmaPlane *p = im->planes;
    if (d->depth != 1 || !cu.import || !cu.map || !cu.release || !p[0].opaque_size ||
        p[0].offset || p[0].stride != d->pitch || p[0].modifier) return false;
    if (im->fourcc == BLOOD_DRM_AR24) return im->count == 1;
    return im->count == 2 && !p[1].modifier && p[1].opaque_size == p[0].opaque_size &&
           p[1].offset == d->pitch * im->height && p[1].stride == d->pitch &&
           same_file(p[0].fd, p[1].fd);
}

static void drop_direct(Driver *d, Buffer *b) {
    if (!b->direct) return;
    api.nvEncUnregisterResource(d->encoder, b->direct);
    cu.free(b->external_ptr);
    cu.release(b->external);
    close(b->external_fd);
    b->direct = NULL;
}

static int register_direct(Driver *d, Buffer *b, const BloodDmaSurface *v) {
    const BloodDmaPlane *p = &v->image.planes[0];
    if (b->direct && same_file(b->external_fd, p->fd)) return 0;
    drop_direct(d, b);
    int fd = fcntl(p->fd, F_DUPFD_CLOEXEC, 0);
    if (fd < 0) return FAULT;
    External desc = { .type = CU_EXTERNAL_MEMORY_HANDLE_TYPE_OPAQUE_FD,
                      .handle.fd = fcntl(fd, F_DUPFD_CLOEXEC, 0), .size = p->opaque_size };
    if (desc.handle.fd < 0) { close(fd); return FAULT; }
    if (cu.import(&b->external, &desc)) { close(desc.handle.fd); close(fd); return DISABLED; }
    Region region = { .size = desc.size };
    if (cu.map(&b->external_ptr, b->external, &region)) {
        cu.release(b->external);
        close(fd);
        return FAULT;
    }
    NV_ENC_REGISTER_RESOURCE reg = {
        .version = NV_ENC_REGISTER_RESOURCE_VER, .resourceType = NV_ENC_INPUT_RESOURCE_TYPE_CUDADEVICEPTR,
        .width = v->image.width, .height = v->image.height, .pitch = d->pitch,
        .resourceToRegister = (void *)b->external_ptr, .bufferFormat = d->format, .bufferUsage = NV_ENC_INPUT_IMAGE
    };
    if (api.nvEncRegisterResource(d->encoder, &reg)) {
        cu.free(b->external_ptr);
        cu.release(b->external);
        close(fd);
        return FAULT;
    }
    b->direct = reg.registeredResource;
    b->external_fd = fd;
    return 0;
}

static void stop(Session *s) {
    Driver *d = s->driver;
    if (!d) return;
    if (d->ctx) {
        bool current = !cu.push(d->ctx);
        for (unsigned i = 0; i < d->depth; ++i) {
            Buffer *b = &d->buffers[i];
            if (b->mapped) api.nvEncUnmapInputResource(d->encoder, b->mapped);
            if (current) drop_direct(d, b);
            else if (b->direct) close(b->external_fd);
            if (b->registered) api.nvEncUnregisterResource(d->encoder, b->registered);
            if (b->bitstream) api.nvEncDestroyBitstreamBuffer(d->encoder, b->bitstream);
            if (current && b->device) cu.free(b->device);
        }
        api.nvEncDestroyEncoder(d->encoder);
        if (current) pop();
        cu.destroy(d->ctx);
    }
    free(d);
    s->driver = NULL;
}

/* Only linear, CUDA-compatible opaque fd allocations can use this path.
 * CUDA owns the duplicate after a successful import. Copy device-to-device
 * into the registered ring, so the producer is reusable at submit return. */
static int upload(Driver *d, Buffer *b, const BloodDmaSurface *v) {
    const BloodDmaImport *im = &v->image;
    if (im->count != (im->fourcc == BLOOD_DRM_AR24 ? 1u : 2u)) return INVALID;
    for (unsigned i = 0; i < im->count; ++i) {
        BloodDmaPlane p = im->planes[i];
        Copy2D copy = { .srcPitch = p.stride, .dstPitch = d->pitch, .dstDevice = b->device,
                        .dstMemoryType = DEVICE, .dstY = i ? im->height : 0,
                        .WidthInBytes = d->row, .Height = i ? im->height / 2 : im->height };
        if (!p.opaque_size) {
            /* Linux PRIME and OPAQUE_FD are distinct Vulkan handle types.
             * CUDA cannot import an arbitrary PRIME fd. Synchronize and map
             * linear, CPU-visible DMA-BUFs; never reinterpret a tiled plane. */
            const uint8_t *base = blood_dmabuf_map_read(v, i);
            if (!base) return DISABLED;
            copy.srcMemoryType = HOST;
            copy.srcHost = base + p.offset;
            int rc = cu.copy(&copy);
            if (blood_dmabuf_unmap_read(v, i, base) || rc) return FAULT;
        } else {
            if (p.modifier || !cu.import || !cu.map || !cu.release) return DISABLED;
            External desc = { .type = CU_EXTERNAL_MEMORY_HANDLE_TYPE_OPAQUE_FD,
                              .handle.fd = fcntl(p.fd, F_DUPFD_CLOEXEC, 0), .size = v->sizes[i] };
            if (desc.handle.fd < 0) return FAULT;
            void *handle;
            if (cu.import(&handle, &desc)) { close(desc.handle.fd); return DISABLED; }
            Region region = { .size = desc.size };
            CUdeviceptr ptr;
            int rc = FAULT;
            if (!cu.map(&ptr, handle, &region)) {
                copy.srcMemoryType = DEVICE;
                copy.srcDevice = ptr + p.offset;
                if (!cu.copy(&copy)) rc = 0;
                cu.free(ptr);
            }
            cu.release(handle);
            if (rc) return rc;
        }
    }
    return 0;
}

static int failed(Session *s, int status) {
    s->failed = true;
    s->status = status;
    return FAULT;
}

/* Output buffers retire in submission order, timestamps in display order.
 * Match by an internal serial, including across forced IDR boundaries. */
static int collect(Session *s) {
    Driver *d = s->driver;
    Buffer *b = &d->buffers[d->head % d->depth];
    NV_ENC_LOCK_BITSTREAM lock = { .version = NV_ENC_LOCK_BITSTREAM_VER, .outputBitstream = b->bitstream };
    NVENCSTATUS status = api.nvEncLockBitstream(d->encoder, &lock);
    if (status) return failed(s, status);
    int rc = FAULT;
    for (unsigned i = 0; i < RING; ++i) {
        Input *m = &d->reorder[i];
        if (!m->serial || m->serial != lock.outputTimeStamp) continue;
        m->out.dts = b->dts;
        m->out.kind = lock.pictureType == NV_ENC_PIC_TYPE_IDR ? 0 : lock.pictureType == NV_ENC_PIC_TYPE_B ? 2 : 1;
        rc = enqueue(s, m->out, lock.bitstreamBufferPtr, lock.bitstreamSizeInBytes);
        m->serial = 0;
        break;
    }
    status = api.nvEncUnlockBitstream(d->encoder, b->bitstream);
    if (status) return failed(s, status);
    status = api.nvEncUnmapInputResource(d->encoder, b->mapped);
    if (status) return failed(s, status);
    b->mapped = NULL;
    if (b->borrowed) { complete(s, b->borrowed); b->borrowed = 0; }
    ++d->head;
    --s->pending;
    return rc ? failed(s, NV_ENC_ERR_GENERIC) : 0;
}

static int submit(Session *s, const BloodDmaSurface *v, Input in) {
    Driver *d = s->driver;
    if (s->pending >= d->depth) return FULL;
    Buffer *b = &d->buffers[(d->head + s->pending) % d->depth];
    int64_t delay;
    if (__builtin_mul_overflow(in.out.duration, s->c.bframes, &delay) ||
        __builtin_sub_overflow(in.out.pts, delay, &b->dts)) return OVERFLOW;
    if (cu.push(d->ctx)) return failed(s, NV_ENC_ERR_INVALID_DEVICE);
    bool direct = contiguous(d, v);
    if (direct && register_direct(d, b, v)) direct = false;
    int rc = direct ? 0 : upload(d, b, v);
    if (rc) { pop(); return rc; }
    NV_ENC_MAP_INPUT_RESOURCE map = { .version = NV_ENC_MAP_INPUT_RESOURCE_VER,
        .registeredResource = direct ? b->direct : b->registered };
    NVENCSTATUS status = api.nvEncMapInputResource(d->encoder, &map);
    if (status) { pop(); return failed(s, status); }
    b->mapped = map.mappedResource;
    NV_ENC_PIC_PARAMS pic = {
        .version = NV_ENC_PIC_PARAMS_VER, .inputBuffer = b->mapped, .inputPitch = d->pitch,
        .bufferFmt = d->format, .inputWidth = s->c.width, .inputHeight = s->c.height,
        .outputBitstream = b->bitstream, .pictureStruct = NV_ENC_PIC_STRUCT_FRAME,
        .inputTimeStamp = in.serial, .inputDuration = in.out.duration, .frameIdx = s->submitted,
        .encodePicFlags = in.force ? NV_ENC_PIC_FLAG_FORCEIDR : 0
    };
    status = api.nvEncEncodePicture(d->encoder, &pic);
    if (status != NV_ENC_SUCCESS && status != NV_ENC_ERR_NEED_MORE_INPUT) {
        api.nvEncUnmapInputResource(d->encoder, b->mapped);
        b->mapped = NULL;
        pop();
        return status == NV_ENC_ERR_ENCODER_BUSY ? FULL : failed(s, status);
    }
    for (unsigned i = 0; i < RING; ++i) {
        if (!d->reorder[i].serial) { d->reorder[i] = in; break; }
    }
    ++s->pending;
    /* Direct inputs stay borrowed until the driver unmaps the encoded
     * picture. An uploaded surface is already reusable at this point. */
    if (direct) b->borrowed = in.surface;
    else complete(s, in.surface);
    if (status == NV_ENC_SUCCESS) {
        /* A reference unlocks the entire preceding B group in synchronous mode. */
        while (s->pending && !s->failed) (void)collect(s);
    }
    pop();
    return 0;
}

static int drain(Session *s, bool flush) {
    if (!flush) return 0;
    Driver *d = s->driver;
    if (cu.push(d->ctx)) return failed(s, NV_ENC_ERR_INVALID_DEVICE);
    NV_ENC_PIC_PARAMS eos = { .version = NV_ENC_PIC_PARAMS_VER, .encodePicFlags = NV_ENC_PIC_FLAG_EOS };
    NVENCSTATUS status = api.nvEncEncodePicture(d->encoder, &eos);
    int rc = status ? failed(s, status) : 0;
    while (!rc && s->pending) rc = collect(s);
    pop();
    return rc;
}

static int change(Session *s, uint32_t op, uint32_t value) {
    Driver *d = s->driver;
    Settings c = s->c;
    if (op == 1) {
        c.kbps = value;
        if (c.mode == CBR || c.peak < value) c.peak = value;
    } else if (op == 2) c.constrained = !!value;
    else return INVALID;
    NV_ENC_CONFIG cfg = d->config;
    rate(&cfg.rcParams, &c);
    NV_ENC_RECONFIGURE_PARAMS p = { .version = NV_ENC_RECONFIGURE_PARAMS_VER, .reInitEncodeParams = d->init };
    p.reInitEncodeParams.encodeConfig = &cfg;
    if (cu.push(d->ctx)) return failed(s, NV_ENC_ERR_INVALID_DEVICE);
    s->status = api.nvEncReconfigureEncoder(d->encoder, &p);
    pop();
    if (s->status) return FAULT;
    s->c = c;
    d->config = cfg;
    return 0;
}
