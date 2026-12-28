/* Synchronous Linux NVENC bridge, using the pinned MIT NVENC 13.0 header.
 * Implementation references (not OBS):
 * https://docs.nvidia.com/video-technologies/video-codec-sdk/13.0/nvenc-video-encoder-api-prog-guide/index.html
 * Sections 3, 4, 5, 6.2 and 8.4: floating CUDA context, external resources,
 * synchronous output, EOS, and reconfiguration.
 * CUDA driver ABI/context flags:
 * https://docs.nvidia.com/cuda/archive/12.8.1/cuda-driver-api/group__CUDA__CTX.html
 * https://docs.nvidia.com/cuda/archive/12.8.1/cuda-driver-api/group__CUDA__TYPES.html
 */
#define _POSIX_C_SOURCE 200809L

#include "nvenc.h"
#include "nvEncodeAPI.h"

#include <dlfcn.h>
#include <errno.h>
#include <pthread.h>
#include <stdarg.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <time.h>

/* Narrow Linux CUDA driver ABI; load explicit v2 symbols, not the newer
 * cuCtxCreate variants with different arguments. No toolkit headers needed.
 */
typedef int CUresult;
typedef int CUdevice;
typedef struct CUctx_st *CUcontext;
#if UINTPTR_MAX == UINT64_MAX
typedef unsigned long long CUdeviceptr;
#else
typedef unsigned int CUdeviceptr;
#endif
enum {
    CUDA_SUCCESS = 0,
    CUDA_ERROR_OUT_OF_MEMORY = 2,
    CUDA_ERROR_NO_DEVICE = 100,
    CUDA_ERROR_INVALID_DEVICE = 101,
    CUDA_ERROR_SYSTEM_DRIVER_MISMATCH = 803,
    CUDA_ERROR_COMPAT_NOT_SUPPORTED_ON_DEVICE = 804,
    CU_CTX_SCHED_BLOCKING_SYNC = 0x04,
    CU_CTX_SYNC_MEMOPS = 0x80,
};

enum {
    CLOSE_LOCK_TIMEOUT_MS = 500,
};

struct Cuda {
    CUresult (*init)(unsigned int);
    CUresult (*device_get)(CUdevice *, int);
    CUresult (*ctx_create)(CUcontext *, unsigned int, CUdevice);
    CUresult (*ctx_destroy)(CUcontext);
    CUresult (*ctx_push)(CUcontext);
    CUresult (*ctx_pop)(CUcontext *);
    CUresult (*mem_alloc)(CUdeviceptr *, size_t);
    CUresult (*mem_free)(CUdeviceptr);
    CUresult (*mem_alloc_host)(void **, size_t);
    CUresult (*mem_free_host)(void *);
    CUresult (*memcpy_htod)(CUdeviceptr, const void *, size_t);
};

/* Immutable after pthread_once, including failures. Keep even partially loaded
 * libraries until process exit: closing one session must not run driver
 * finalizers while another session or driver-owned thread still uses them.
 */
struct Driver {
    void *cuda_library;
    void *nvenc_library;
    struct Cuda cuda;
    NV_ENCODE_API_FUNCTION_LIST api;
    char error[512];
    int result;
};

static struct Driver driver;
static pthread_once_t driver_once = PTHREAD_ONCE_INIT;

/* One refcounted floating CUDA context shared across live sessions on device 0.
 * CUDA contexts are thread-safe to push onto multiple host threads' stacks at
 * once; a poisoned context (lost device / failed push / hung lock) is detached
 * from `shared_ctx` and destroyed once its last holder closes.
 */
struct SharedCtx {
    CUcontext handle;
    size_t refs;
    int poisoned;
};

static pthread_mutex_t ctx_lock = PTHREAD_MUTEX_INITIALIZER;
static struct SharedCtx *shared_ctx = NULL;

struct IcNvenc {
    struct Cuda cuda;
    struct SharedCtx *shared;
    CUcontext context;
    CUdeviceptr device_input;
    void *session;
    NV_ENCODE_API_FUNCTION_LIST api;
    NV_ENC_INITIALIZE_PARAMS init;
    NV_ENC_CONFIG config;
    NV_ENC_REGISTERED_PTR registered;
    NV_ENC_INPUT_PTR mapped;
    NV_ENC_OUTPUT_PTR bitstream;
    void *staging;
    size_t staging_size;
    uint32_t pitch;
    uint32_t frame_index;
    uint8_t headers[NV_MAX_SEQ_HDR_LEN];
    uint32_t header_size;
    int dyn_bitrate;
    int initialized;
    int pending;
    int need_more_input;
    int locked;
    int lock_failed;
    int lock_timed_out;
    int ctx_lost;
    int failed;
};

static void set_kind(int *err_kind, int kind)
{
    if (err_kind)
        *err_kind = kind;
}

static int classify_nv_open(NVENCSTATUS status)
{
    switch (status) {
    case NV_ENC_ERR_NO_ENCODE_DEVICE:
    case NV_ENC_ERR_UNSUPPORTED_DEVICE:
    case NV_ENC_ERR_INVALID_VERSION:
    case NV_ENC_ERR_UNIMPLEMENTED:
        return IC_NVENC_ERR_PERMANENT;
    case NV_ENC_ERR_OUT_OF_MEMORY:
    case NV_ENC_ERR_INCOMPATIBLE_CLIENT_KEY:
        return IC_NVENC_ERR_SESSION_LIMIT;
    default:
        return IC_NVENC_ERR_TRANSIENT;
    }
}

static int classify_cu_init(CUresult status)
{
    switch (status) {
    case CUDA_ERROR_NO_DEVICE:
    case CUDA_ERROR_INVALID_DEVICE:
    case CUDA_ERROR_SYSTEM_DRIVER_MISMATCH:
    case CUDA_ERROR_COMPAT_NOT_SUPPORTED_ON_DEVICE:
        return IC_NVENC_ERR_PERMANENT;
    case CUDA_ERROR_OUT_OF_MEMORY:
    default:
        return IC_NVENC_ERR_TRANSIENT;
    }
}

static uint64_t monotonic_ms(void)
{
    struct timespec ts;
    if (clock_gettime(CLOCK_MONOTONIC, &ts) != 0)
        return 0;
    return (uint64_t)ts.tv_sec * 1000u + (uint64_t)ts.tv_nsec / 1000000u;
}

static void sleep_us(unsigned int us)
{
    struct timespec req;
    req.tv_sec = (time_t)(us / 1000000u);
    req.tv_nsec = (long)((us % 1000000u) * 1000u);
    while (nanosleep(&req, &req) == -1 && errno == EINTR) {
    }
}

static NVENCSTATUS lock_bitstream_bounded(IcNvenc *e, NV_ENC_LOCK_BITSTREAM *lock,
                                          uint64_t timeout_ms, int *timed_out)
{
    uint64_t start = monotonic_ms();
    unsigned int delay_us = 100;
    unsigned int attempts = 0;
    if (timed_out)
        *timed_out = 0;
    for (;;) {
        NVENCSTATUS status;
        memset(lock, 0, sizeof(*lock));
        lock->version = NV_ENC_LOCK_BITSTREAM_VER;
        lock->outputBitstream = e->bitstream;
        lock->doNotWait = 1;
        status = e->api.nvEncLockBitstream(e->session, lock);
        if (status != NV_ENC_ERR_LOCK_BUSY)
            return status;
        if (++attempts > 10000u || monotonic_ms() - start >= timeout_ms) {
            if (timed_out)
                *timed_out = 1;
            return status;
        }
        sleep_us(delay_us);
        delay_us = delay_us < 1000u ? delay_us * 2u : 2000u;
    }
}

static void clear_error(char *error, size_t capacity)
{
    if (error && capacity)
        error[0] = '\0';
}

static int fail(char *error, size_t capacity, const char *format, ...)
{
    if (error && capacity) {
        va_list args;
        va_start(args, format);
        vsnprintf(error, capacity, format, args);
        va_end(args);
    }
    return -1;
}

static int nv_check(IcNvenc *e, NVENCSTATUS status, const char *function,
                    char *error, size_t capacity)
{
    const char *detail = NULL;
    if (status == NV_ENC_SUCCESS)
        return 0;
    if (e && status == NV_ENC_ERR_DEVICE_NOT_EXIST)
        e->ctx_lost = 1;
    if (e && e->session && e->api.nvEncGetLastErrorString)
        detail = e->api.nvEncGetLastErrorString(e->session);
    return fail(error, capacity, "%s: NVENC status %d%s%s", function,
                (int)status, detail && *detail ? ": " : "",
                detail && *detail ? detail : "");
}

static int cu_check(CUresult status, const char *function,
                    char *error, size_t capacity)
{
    if (status == CUDA_SUCCESS)
        return 0;
    return fail(error, capacity, "%s: CUDA status %d", function, status);
}

/* dlsym is POSIX; memcpy avoids aliasing a function pointer through void **. */
static int load_symbol(void *library, const char *name, void *out, size_t size,
                       char *error, size_t capacity)
{
    void *symbol;
    const char *detail;
    dlerror();
    symbol = dlsym(library, name);
    detail = dlerror();
    if (detail || !symbol)
        return fail(error, capacity, "dlsym(%s): %s", name,
                    detail ? detail : "missing symbol");
    if (size != sizeof(symbol))
        return fail(error, capacity, "dlsym(%s): unsupported function pointer ABI", name);
    memcpy(out, &symbol, size);
    return 0;
}

static int load_libraries(struct Driver *e, char *error, size_t error_cap)
{
    NVENCSTATUS (NVENCAPI *max_version)(uint32_t *) = NULL;
    NVENCSTATUS (NVENCAPI *create_instance)(NV_ENCODE_API_FUNCTION_LIST *) = NULL;
    uint32_t version = 0;
    uint32_t required = (NVENCAPI_MAJOR_VERSION << 4) | NVENCAPI_MINOR_VERSION;

    dlerror();
    e->cuda_library = dlopen("libcuda.so.1", RTLD_NOW | RTLD_LOCAL);
    if (!e->cuda_library) {
        const char *detail = dlerror();
        return fail(error, error_cap, "dlopen(libcuda.so.1): %s",
                    detail ? detail : "unknown error");
    }
    dlerror();
    e->nvenc_library = dlopen("libnvidia-encode.so.1", RTLD_NOW | RTLD_LOCAL);
    if (!e->nvenc_library) {
        const char *detail = dlerror();
        return fail(error, error_cap, "dlopen(libnvidia-encode.so.1): %s",
                    detail ? detail : "unknown error");
    }

#define LOAD(library, name, target) do { \
    if (load_symbol(library, name, &(target), sizeof(target), error, error_cap) < 0) \
        return -1; \
} while (0)
    LOAD(e->cuda_library, "cuInit", e->cuda.init);
    LOAD(e->cuda_library, "cuDeviceGet", e->cuda.device_get);
    LOAD(e->cuda_library, "cuCtxCreate_v2", e->cuda.ctx_create);
    LOAD(e->cuda_library, "cuCtxDestroy_v2", e->cuda.ctx_destroy);
    LOAD(e->cuda_library, "cuCtxPushCurrent_v2", e->cuda.ctx_push);
    LOAD(e->cuda_library, "cuCtxPopCurrent_v2", e->cuda.ctx_pop);
    LOAD(e->cuda_library, "cuMemAlloc_v2", e->cuda.mem_alloc);
    LOAD(e->cuda_library, "cuMemFree_v2", e->cuda.mem_free);
    LOAD(e->cuda_library, "cuMemAllocHost_v2", e->cuda.mem_alloc_host);
    LOAD(e->cuda_library, "cuMemFreeHost", e->cuda.mem_free_host);
    LOAD(e->cuda_library, "cuMemcpyHtoD_v2", e->cuda.memcpy_htod);
    LOAD(e->nvenc_library, "NvEncodeAPIGetMaxSupportedVersion", max_version);
    LOAD(e->nvenc_library, "NvEncodeAPICreateInstance", create_instance);
#undef LOAD

    if (nv_check(NULL, max_version(&version), "NvEncodeAPIGetMaxSupportedVersion",
                 error, error_cap) < 0)
        return -1;
    if (version < required)
        return fail(error, error_cap,
                    "NVENC API: driver supports %u.%u; need %u.%u or newer",
                    version >> 4, version & 15, NVENCAPI_MAJOR_VERSION,
                    NVENCAPI_MINOR_VERSION);
    e->api.version = NV_ENCODE_API_FUNCTION_LIST_VER;
    if (nv_check(NULL, create_instance(&e->api), "NvEncodeAPICreateInstance",
                 error, error_cap) < 0)
        return -1;

#define REQUIRE(name) do { \
    if (!e->api.name) \
        return fail(error, error_cap, "NvEncodeAPICreateInstance: missing " #name); \
} while (0)
    REQUIRE(nvEncOpenEncodeSessionEx);
    REQUIRE(nvEncGetEncodeGUIDCount);
    REQUIRE(nvEncGetEncodeGUIDs);
    REQUIRE(nvEncGetEncodeProfileGUIDCount);
    REQUIRE(nvEncGetEncodeProfileGUIDs);
    REQUIRE(nvEncGetEncodePresetCount);
    REQUIRE(nvEncGetEncodePresetGUIDs);
    REQUIRE(nvEncGetInputFormatCount);
    REQUIRE(nvEncGetInputFormats);
    REQUIRE(nvEncGetEncodeCaps);
    REQUIRE(nvEncGetEncodePresetConfigEx);
    REQUIRE(nvEncInitializeEncoder);
    REQUIRE(nvEncGetSequenceParams);
    REQUIRE(nvEncCreateBitstreamBuffer);
    REQUIRE(nvEncDestroyBitstreamBuffer);
    REQUIRE(nvEncRegisterResource);
    REQUIRE(nvEncUnregisterResource);
    REQUIRE(nvEncMapInputResource);
    REQUIRE(nvEncUnmapInputResource);
    REQUIRE(nvEncEncodePicture);
    REQUIRE(nvEncLockBitstream);
    REQUIRE(nvEncUnlockBitstream);
    REQUIRE(nvEncReconfigureEncoder);
    REQUIRE(nvEncDestroyEncoder);
#undef REQUIRE
    return 0;
}

static void load_driver(void)
{
    driver.result = load_libraries(&driver, driver.error, sizeof(driver.error));
}

static int use_driver(IcNvenc *e, char *error, size_t error_cap)
{
    int status = pthread_once(&driver_once, load_driver);
    if (status != 0)
        return fail(error, error_cap, "pthread_once(NVENC driver): %d", status);
    if (driver.result < 0)
        return fail(error, error_cap, "%s", driver.error);
    e->cuda = driver.cuda;
    e->api = driver.api;
    return 0;
}

static int acquire_context(const struct Cuda *cuda, CUdevice device,
                           struct SharedCtx **out, int *err_kind,
                           char *error, size_t error_cap)
{
    struct SharedCtx *sc;
    CUcontext handle = NULL;
    CUcontext popped = NULL;
    CUresult status;

    pthread_mutex_lock(&ctx_lock);
    if (shared_ctx && !shared_ctx->poisoned) {
        if (shared_ctx->refs == SIZE_MAX) {
            pthread_mutex_unlock(&ctx_lock);
            set_kind(err_kind, IC_NVENC_ERR_TRANSIENT);
            return fail(error, error_cap, "CUDA context refcount overflow");
        }
        ++shared_ctx->refs;
        *out = shared_ctx;
        pthread_mutex_unlock(&ctx_lock);
        return 0;
    }
    sc = calloc(1, sizeof(*sc));
    if (!sc) {
        pthread_mutex_unlock(&ctx_lock);
        set_kind(err_kind, IC_NVENC_ERR_TRANSIENT);
        return fail(error, error_cap, "CUDA context: allocation failed");
    }
    /* Device 0 may differ from Vulkan's adapter. CPU-copy input makes that
     * safe, but this is not GPU affinity selection or a zero-copy path.
     * SYNC_MEMOPS makes the HtoD upload complete before NVENC use.
     */
    status = cuda->ctx_create(&handle,
                              CU_CTX_SCHED_BLOCKING_SYNC | CU_CTX_SYNC_MEMOPS,
                              device);
    if (status != CUDA_SUCCESS) {
        pthread_mutex_unlock(&ctx_lock);
        free(sc);
        set_kind(err_kind, classify_cu_init(status));
        return cu_check(status, "cuCtxCreate_v2", error, error_cap);
    }
    /* Creation pushes the context; float it immediately so every caller uses
     * the same balanced push/pop discipline.
     */
    status = cuda->ctx_pop(&popped);
    if (status != CUDA_SUCCESS || popped != handle) {
        pthread_mutex_unlock(&ctx_lock);
        cuda->ctx_destroy(handle);
        free(sc);
        set_kind(err_kind, IC_NVENC_ERR_TRANSIENT);
        if (status != CUDA_SUCCESS)
            return cu_check(status, "cuCtxPopCurrent_v2", error, error_cap);
        return fail(error, error_cap, "cuCtxPopCurrent_v2: unexpected CUDA context");
    }
    sc->handle = handle;
    sc->refs = 1;
    sc->poisoned = 0;
    shared_ctx = sc;
    *out = sc;
    pthread_mutex_unlock(&ctx_lock);
    return 0;
}

static void release_context(const struct Cuda *cuda, struct SharedCtx *sc, int poison)
{
    CUcontext destroy = NULL;
    if (!sc)
        return;
    pthread_mutex_lock(&ctx_lock);
    if (poison) {
        sc->poisoned = 1;
        if (shared_ctx == sc)
            shared_ctx = NULL;
    }
    if (sc->refs > 0)
        --sc->refs;
    if (sc->refs == 0) {
        if (shared_ctx == sc)
            shared_ctx = NULL;
        destroy = sc->handle;
        free(sc);
    }
    pthread_mutex_unlock(&ctx_lock);
    if (destroy)
        cuda->ctx_destroy(destroy);
}

static int enter(IcNvenc *e, char *error, size_t error_cap)
{
    if (!e)
        return fail(error, error_cap, "encoder: must not be NULL");
    if (e->failed)
        return fail(error, error_cap, "encoder: failed; close this stream, do not retry frames");
    if (cu_check(e->cuda.ctx_push(e->context), "cuCtxPushCurrent_v2",
                 error, error_cap) < 0) {
        e->ctx_lost = 1;
        e->failed = 1;
        return -1;
    }
    return 0;
}

static int leave(IcNvenc *e, int result, char *error, size_t error_cap)
{
    CUcontext popped = NULL;
    CUresult status = e->cuda.ctx_pop(&popped);
    if (status != CUDA_SUCCESS || popped != e->context) {
        e->ctx_lost = 1;
        e->failed = 1;
        if (result < 0)
            return result; /* Preserve the original failure. */
        if (status != CUDA_SUCCESS)
            return cu_check(status, "cuCtxPopCurrent_v2", error, error_cap);
        return fail(error, error_cap, "cuCtxPopCurrent_v2: unexpected CUDA context");
    }
    return result;
}

static int has_guid(const GUID *guids, uint32_t count, const GUID *wanted)
{
    uint32_t i;
    for (i = 0; i < count; ++i) {
        if (memcmp(&guids[i], wanted, sizeof(*wanted)) == 0)
            return 1;
    }
    return 0;
}

static int get_cap(IcNvenc *e, NV_ENC_CAPS capability, int *value,
                   char *error, size_t error_cap)
{
    NV_ENC_CAPS_PARAM params = {0};
    params.version = NV_ENC_CAPS_PARAM_VER;
    params.capsToQuery = capability;
    return nv_check(e, e->api.nvEncGetEncodeCaps(e->session,
                    NV_ENC_CODEC_H264_GUID, &params, value),
                    "nvEncGetEncodeCaps", error, error_cap);
}

/* Fixed query storage: an unexpectedly large driver list is an explicit
 * creation failure, never an allocation sized by an unchecked count.
 */
static int check_support(IcNvenc *e, uint32_t width, uint32_t height,
                         uint32_t profile, int *err_kind,
                         char *error, size_t error_cap)
{
    GUID guids[64];
    NV_ENC_BUFFER_FORMAT formats[64];
    uint32_t count = 0, actual = 0, i;
    int limit = 0;

#define QUERY(call, name) do { \
    if (nv_check(e, (call), name, error, error_cap) < 0) \
        return -1; \
} while (0)
#define COUNT_OK(n, name) do { \
    if (!(n) || (n) > 64) \
        return fail(error, error_cap, name ": expected 1..64 entries, got %u", (n)); \
} while (0)
    QUERY(e->api.nvEncGetEncodeGUIDCount(e->session, &count), "nvEncGetEncodeGUIDCount");
    COUNT_OK(count, "nvEncGetEncodeGUIDCount");
    QUERY(e->api.nvEncGetEncodeGUIDs(e->session, guids, count, &actual), "nvEncGetEncodeGUIDs");
    if (actual > count || !has_guid(guids, actual, &NV_ENC_CODEC_H264_GUID)) {
        set_kind(err_kind, IC_NVENC_ERR_PERMANENT);
        return fail(error, error_cap, "NVENC device 0: H.264 encoding is not supported");
    }

    QUERY(e->api.nvEncGetEncodeProfileGUIDCount(e->session, NV_ENC_CODEC_H264_GUID, &count),
          "nvEncGetEncodeProfileGUIDCount");
    COUNT_OK(count, "nvEncGetEncodeProfileGUIDCount");
    QUERY(e->api.nvEncGetEncodeProfileGUIDs(e->session, NV_ENC_CODEC_H264_GUID,
                                          guids, count, &actual), "nvEncGetEncodeProfileGUIDs");
    const GUID *profile_guid = profile ? &NV_ENC_H264_PROFILE_BASELINE_GUID
                                       : &NV_ENC_H264_PROFILE_HIGH_GUID;
    if (actual > count || !has_guid(guids, actual, profile_guid)) {
        if (!profile)
            set_kind(err_kind, IC_NVENC_ERR_PERMANENT);
        return fail(error, error_cap, "NVENC device 0: H.264 %s profile is not supported",
                    profile ? "Baseline" : "High");
    }

    QUERY(e->api.nvEncGetEncodePresetCount(e->session, NV_ENC_CODEC_H264_GUID, &count),
          "nvEncGetEncodePresetCount");
    COUNT_OK(count, "nvEncGetEncodePresetCount");
    QUERY(e->api.nvEncGetEncodePresetGUIDs(e->session, NV_ENC_CODEC_H264_GUID,
                                         guids, count, &actual), "nvEncGetEncodePresetGUIDs");
    if (actual > count || !has_guid(guids, actual, &NV_ENC_PRESET_P4_GUID)) {
        set_kind(err_kind, IC_NVENC_ERR_PERMANENT);
        return fail(error, error_cap, "NVENC device 0: P4 preset is not supported");
    }

    QUERY(e->api.nvEncGetInputFormatCount(e->session, NV_ENC_CODEC_H264_GUID, &count),
          "nvEncGetInputFormatCount");
    COUNT_OK(count, "nvEncGetInputFormatCount");
    QUERY(e->api.nvEncGetInputFormats(e->session, NV_ENC_CODEC_H264_GUID,
                                     formats, count, &actual), "nvEncGetInputFormats");
    if (actual > count)
        return fail(error, error_cap, "nvEncGetInputFormats: count exceeds query capacity");
    for (i = 0; i < actual; ++i) {
        if (formats[i] == NV_ENC_BUFFER_FORMAT_NV12)
            break;
    }
    if (i == actual) {
        set_kind(err_kind, IC_NVENC_ERR_PERMANENT);
        return fail(error, error_cap, "NVENC device 0: NV12 input is not supported");
    }
#undef COUNT_OK
#undef QUERY

    if (get_cap(e, NV_ENC_CAPS_WIDTH_MAX, &limit, error, error_cap) < 0)
        return -1;
    if (limit <= 0 || width > (uint32_t)limit)
        return fail(error, error_cap, "width: %u exceeds NVENC device 0 maximum %d", width, limit);
    if (get_cap(e, NV_ENC_CAPS_HEIGHT_MAX, &limit, error, error_cap) < 0)
        return -1;
    if (limit <= 0 || height > (uint32_t)limit)
        return fail(error, error_cap, "height: %u exceeds NVENC device 0 maximum %d", height, limit);
    return 0;
}

static int fetch_headers(IcNvenc *e, char *error, size_t error_cap)
{
    NV_ENC_SEQUENCE_PARAM_PAYLOAD params = {0};
    e->header_size = 0;
    params.version = NV_ENC_SEQUENCE_PARAM_PAYLOAD_VER;
    params.inBufferSize = sizeof(e->headers);
    params.spsppsBuffer = e->headers;
    params.outSPSPPSPayloadSize = &e->header_size;
    if (nv_check(e, e->api.nvEncGetSequenceParams(e->session, &params),
                 "nvEncGetSequenceParams", error, error_cap) < 0)
        return -1;
    if (!e->header_size || e->header_size > sizeof(e->headers))
        return fail(error, error_cap, "nvEncGetSequenceParams: invalid SPS/PPS size %u",
                    e->header_size);
    return 0;
}

static void set_bitrate(NV_ENC_CONFIG *config, uint32_t kbps)
{
    config->rcParams.averageBitRate = kbps * 1000;
    config->rcParams.maxBitRate = kbps * 1000;
    /* Hold the target over one second without starving periodic IDRs. */
    config->rcParams.vbvBufferSize = kbps * 1000;
    config->rcParams.vbvInitialDelay = config->rcParams.vbvBufferSize;
}

static int open_session(IcNvenc *e, int *err_kind, char *error, size_t error_cap)
{
    NV_ENC_OPEN_ENCODE_SESSION_EX_PARAMS session = {0};
    NVENCSTATUS status;
    session.version = NV_ENC_OPEN_ENCODE_SESSION_EX_PARAMS_VER;
    session.deviceType = NV_ENC_DEVICE_TYPE_CUDA;
    session.device = e->context;
    session.apiVersion = NVENCAPI_VERSION;
    status = e->api.nvEncOpenEncodeSessionEx(&session, &e->session);
    if (status != NV_ENC_SUCCESS) {
        /* Never retain a potentially invalid handle for GetLastErrorString/close. */
        e->session = NULL;
        set_kind(err_kind, classify_nv_open(status));
        return nv_check(e, status, "nvEncOpenEncodeSessionEx", error, error_cap);
    }
    return 0;
}

static int initialize(IcNvenc *e, uint32_t width, uint32_t height, uint32_t fps,
                      uint32_t kbps, uint32_t gop, uint32_t qp, uint32_t cbr,
                      uint32_t profile, int *err_kind,
                      char *error, size_t error_cap)
{
    NV_ENC_PRESET_CONFIG preset = {0};
    NV_ENC_REGISTER_RESOURCE resource = {0};
    NV_ENC_CREATE_BITSTREAM_BUFFER output = {0};
    NV_ENC_CONFIG_H264 *h264;
    NV_ENC_CONFIG_H264_VUI_PARAMETERS *vui;
    NVENCSTATUS status;
    int modes = 0;

    if (open_session(e, err_kind, error, error_cap) < 0)
        return -1;
    if (check_support(e, width, height, profile, err_kind, error, error_cap) < 0)
        return -1;
    preset.version = NV_ENC_PRESET_CONFIG_VER;
    preset.presetCfg.version = NV_ENC_CONFIG_VER;
    if (nv_check(e, e->api.nvEncGetEncodePresetConfigEx(e->session,
                 NV_ENC_CODEC_H264_GUID, NV_ENC_PRESET_P4_GUID,
                 NV_ENC_TUNING_INFO_LOW_LATENCY, &preset),
                 "nvEncGetEncodePresetConfigEx", error, error_cap) < 0)
        return -1;

    e->config = preset.presetCfg;
    e->config.version = NV_ENC_CONFIG_VER;
    e->config.profileGUID = profile ? NV_ENC_H264_PROFILE_BASELINE_GUID
                                   : NV_ENC_H264_PROFILE_HIGH_GUID;
    e->config.gopLength = gop;
    e->config.frameIntervalP = 1;
    e->config.frameFieldMode = NV_ENC_PARAMS_FRAME_FIELD_MODE_FRAME;
    /* Keep codec preset tuning, but explicitly own every RC option so a
     * preset cannot introduce buffering, AQ, multipass or a different QP.
     */
    memset(&e->config.rcParams, 0, sizeof(e->config.rcParams));
    e->config.rcParams.version = NV_ENC_RC_PARAMS_VER;
    e->config.rcParams.zeroReorderDelay = 1;
    if (qp == UINT32_MAX) {
        e->config.rcParams.rateControlMode = cbr ? NV_ENC_PARAMS_RC_CBR : NV_ENC_PARAMS_RC_VBR;
        if (get_cap(e, NV_ENC_CAPS_SUPPORTED_RATECONTROL_MODES, &modes, error, error_cap) < 0)
            return -1;
        if (!(modes & e->config.rcParams.rateControlMode))
            return fail(error, error_cap, "NVENC device 0: %s rate control is not supported",
                        cbr ? "CBR" : "VBR");
        {
            int supported = 0;
            if (get_cap(e, NV_ENC_CAPS_SUPPORT_DYN_BITRATE_CHANGE, &supported,
                        NULL, 0) == 0)
                e->dyn_bitrate = supported != 0;
        }
        set_bitrate(&e->config, kbps);
    } else {
        e->config.rcParams.rateControlMode = NV_ENC_PARAMS_RC_CONSTQP;
        e->config.rcParams.constQP.qpInterP = qp;
        e->config.rcParams.constQP.qpInterB = qp;
        e->config.rcParams.constQP.qpIntra = qp;
    }
    h264 = &e->config.encodeCodecConfig.h264Config;
    h264->level = NV_ENC_LEVEL_AUTOSELECT;
    h264->idrPeriod = gop;
    h264->chromaFormatIDC = 1;
    h264->inputBitDepth = NV_ENC_BIT_DEPTH_8;
    h264->outputBitDepth = NV_ENC_BIT_DEPTH_8;
    h264->enableTemporalSVC = 0;
    h264->enableStereoMVC = 0;
    h264->hierarchicalPFrames = 0;
    h264->hierarchicalBFrames = 0;
    h264->enableIntraRefresh = 0;
    h264->enableLTR = 0;
    h264->useBFramesAsRef = NV_ENC_BFRAME_REF_MODE_DISABLED;
    h264->tfLevel = NV_ENC_TEMPORAL_FILTER_LEVEL_0;
    h264->numTemporalLayers = 1;
    h264->maxTemporalLayers = 1;
    h264->disableSPSPPS = 0;
    h264->repeatSPSPPS = 1;
    h264->enableFillerDataInsertion = qp == UINT32_MAX && cbr;
    h264->qpPrimeYZeroTransformBypassFlag = 0;
    if (profile) {
        /* Constrained Baseline: no CABAC, 8x8 transforms or slice groups.
         * Rust validates the driver's actual profile and constraints in SPS.
         */
        h264->entropyCodingMode = NV_ENC_H264_ENTROPY_CODING_MODE_CAVLC;
        h264->adaptiveTransformMode = NV_ENC_H264_ADAPTIVE_TRANSFORM_DISABLE;
        h264->fmoMode = NV_ENC_H264_FMO_DISABLE;
    }
    vui = &h264->h264VUIParameters;
    memset(vui, 0, sizeof(*vui));
    vui->videoSignalTypePresentFlag = 1;
    vui->videoFormat = NV_ENC_VUI_VIDEO_FORMAT_UNSPECIFIED;
    vui->videoFullRangeFlag = 0;
    vui->colourDescriptionPresentFlag = 1;
    vui->colourPrimaries = NV_ENC_VUI_COLOR_PRIMARIES_BT709;
    vui->transferCharacteristics = NV_ENC_VUI_TRANSFER_CHARACTERISTIC_BT709;
    vui->colourMatrix = NV_ENC_VUI_MATRIX_COEFFS_BT709;
    vui->bitstreamRestrictionFlag = 1;

    e->init.version = NV_ENC_INITIALIZE_PARAMS_VER;
    e->init.encodeGUID = NV_ENC_CODEC_H264_GUID;
    e->init.presetGUID = NV_ENC_PRESET_P4_GUID;
    e->init.tuningInfo = NV_ENC_TUNING_INFO_LOW_LATENCY;
    e->init.encodeWidth = width;
    e->init.encodeHeight = height;
    e->init.darWidth = width;
    e->init.darHeight = height;
    e->init.frameRateNum = fps;
    e->init.frameRateDen = 1;
    e->init.enablePTD = 1;
    e->init.enableEncodeAsync = 0;
    e->init.encodeConfig = &e->config;
    status = e->api.nvEncInitializeEncoder(e->session, &e->init);
    if (status != NV_ENC_SUCCESS) {
        set_kind(err_kind, classify_nv_open(status));
        return nv_check(e, status, "nvEncInitializeEncoder", error, error_cap);
    }
    e->initialized = 1;
    /* Fail here, before Rust can reserve a recording file. */
    if (fetch_headers(e, error, error_cap) < 0)
        return -1;

    e->pitch = (width + 255u) & ~255u;
    e->staging_size = (size_t)e->pitch * height * 3 / 2;
    if (cu_check(e->cuda.mem_alloc_host(&e->staging, e->staging_size),
                 "cuMemAllocHost_v2", error, error_cap) < 0)
        return -1;
    /* Initialize the whole slice, including row padding uploaded each frame. */
    memset(e->staging, 0, e->staging_size);
    if (cu_check(e->cuda.mem_alloc(&e->device_input, e->staging_size),
                 "cuMemAlloc_v2", error, error_cap) < 0)
        return -1;
    resource.version = NV_ENC_REGISTER_RESOURCE_VER;
    resource.resourceType = NV_ENC_INPUT_RESOURCE_TYPE_CUDADEVICEPTR;
    resource.resourceToRegister = (void *)(uintptr_t)e->device_input;
    resource.width = width;
    resource.height = height;
    resource.pitch = e->pitch;
    resource.bufferFormat = NV_ENC_BUFFER_FORMAT_NV12;
    resource.bufferUsage = NV_ENC_INPUT_IMAGE;
    if (nv_check(e, e->api.nvEncRegisterResource(e->session, &resource),
                 "nvEncRegisterResource", error, error_cap) < 0)
        return -1;
    e->registered = resource.registeredResource;
    output.version = NV_ENC_CREATE_BITSTREAM_BUFFER_VER;
    if (nv_check(e, e->api.nvEncCreateBitstreamBuffer(e->session, &output),
                 "nvEncCreateBitstreamBuffer", error, error_cap) < 0)
        return -1;
    e->bitstream = output.bitstreamBuffer;
    return 0;
}

static int attach_device(IcNvenc *e, int *err_kind, char *error, size_t error_cap)
{
    CUdevice device = 0;
    CUresult cu;
    if (use_driver(e, error, error_cap) < 0) {
        set_kind(err_kind, IC_NVENC_ERR_PERMANENT);
        return -1;
    }
    cu = e->cuda.init(0);
    if (cu != CUDA_SUCCESS) {
        set_kind(err_kind, classify_cu_init(cu));
        return cu_check(cu, "cuInit", error, error_cap);
    }
    cu = e->cuda.device_get(&device, 0);
    if (cu != CUDA_SUCCESS) {
        set_kind(err_kind, classify_cu_init(cu));
        return cu_check(cu, "cuDeviceGet(0)", error, error_cap);
    }
    if (acquire_context(&e->cuda, device, &e->shared, err_kind, error, error_cap) < 0)
        return -1;
    e->context = e->shared->handle;
    return 0;
}

int ic_nvenc_probe(int *err_kind, char *error, size_t error_cap)
{
    IcNvenc *e;
    int result = -1;
    clear_error(error, error_cap);
    set_kind(err_kind, IC_NVENC_ERR_TRANSIENT);
    e = calloc(1, sizeof(*e));
    if (!e)
        return fail(error, error_cap, "probe: allocation failed");
    if (attach_device(e, err_kind, error, error_cap) == 0 &&
        enter(e, error, error_cap) == 0) {
        result = open_session(e, err_kind, error, error_cap);
        if (result == 0)
            result = check_support(e, 1280, 720, 0, err_kind, error, error_cap);
        result = leave(e, result, error, error_cap);
    }
    ic_nvenc_close(e);
    if (result == 0)
        set_kind(err_kind, IC_NVENC_OK);
    return result;
}

IcNvenc *ic_nvenc_open(uint32_t width, uint32_t height, uint32_t fps,
                      uint32_t kbps, uint32_t gop, uint32_t qp, uint32_t cbr,
                      uint32_t profile, int *err_kind,
                      char *error, size_t error_cap)
{
    IcNvenc *e;
    int result;
    clear_error(error, error_cap);
    set_kind(err_kind, IC_NVENC_ERR_TRANSIENT);
    if (profile > 1) {
        fail(error, error_cap, "profile: valid values are 0 (High), 1 (Constrained Baseline)");
        return NULL;
    }
    if (width < 16 || height < 16 || (width & 1) || (height & 1) ||
        !((width <= 3840 && height <= 2160) || (width <= 2160 && height <= 3840))) {
        fail(error, error_cap, "dimensions: even, >=16, at most 3840x2160 or 2160x3840 required");
        return NULL;
    }
    if (fps < 1 || fps > 60 || !gop || cbr > 1 || (qp != UINT32_MAX && qp > 51)) {
        fail(error, error_cap, "settings: fps=1..60, gop>=1, cbr=0|1, qp=0..51|UINT32_MAX required");
        return NULL;
    }
    if (qp == UINT32_MAX && (!kbps || kbps > UINT32_MAX / 1000)) {
        fail(error, error_cap, "kbps: bitrate mode requires 1..%u", UINT32_MAX / 1000);
        return NULL;
    }
    e = calloc(1, sizeof(*e));
    if (!e) {
        fail(error, error_cap, "encoder: allocation failed");
        return NULL;
    }
    if (attach_device(e, err_kind, error, error_cap) < 0)
        goto failed;
    if (enter(e, error, error_cap) < 0)
        goto failed;
    result = initialize(e, width, height, fps, kbps, gop, qp, cbr, profile,
                        err_kind, error, error_cap);
    if (leave(e, result, error, error_cap) < 0)
        goto failed;
    set_kind(err_kind, IC_NVENC_OK);
    return e;

failed:
    ic_nvenc_close(e);
    return NULL;
}

int ic_nvenc_headers(IcNvenc *e, uint8_t *out, size_t capacity,
                     size_t *written, char *error, size_t error_cap)
{
    int result = 0;
    clear_error(error, error_cap);
    if (written)
        *written = 0;
    if (!written || (!out && capacity))
        return fail(error, error_cap, "headers: written and a valid output buffer required");
    if (enter(e, error, error_cap) < 0)
        return -1;
    *written = e->header_size;
    if (capacity < e->header_size)
        result = fail(error, error_cap, "headers.capacity: need %u bytes, got %zu",
                      e->header_size, capacity);
    else
        memcpy(out, e->headers, e->header_size);
    return leave(e, result, error, error_cap);
}

uint8_t *ic_nvenc_staging(IcNvenc *e, size_t *size, size_t *pitch)
{
    *size = e->staging_size;
    *pitch = e->pitch;
    return e->failed ? NULL : e->staging;
}

int ic_nvenc_encode(IcNvenc *e, int64_t pts, uint32_t force_idr,
                    IcNvencPacketFn on_packet, void *user,
                    int64_t *output_pts, uint32_t *keyframe,
                    char *error, size_t error_cap)
{
    NV_ENC_MAP_INPUT_RESOURCE map = {0};
    NV_ENC_PIC_PARAMS pic = {0};
    NV_ENC_LOCK_BITSTREAM lock = {0};
    NVENCSTATUS status;
    int result = -1;

    clear_error(error, error_cap);
    if (output_pts)
        *output_pts = 0;
    if (keyframe)
        *keyframe = 0;
    if (!e || !on_packet || !output_pts || !keyframe)
        return fail(error, error_cap, "encode: encoder, callback and output pointers required");
    if (force_idr > 1)
        return fail(error, error_cap, "encode: force_idr=0|1");
    if (enter(e, error, error_cap) < 0)
        return -1;
    if (cu_check(e->cuda.memcpy_htod(e->device_input, e->staging, e->staging_size),
                 "cuMemcpyHtoD_v2", error, error_cap) < 0)
        goto done;
    map.version = NV_ENC_MAP_INPUT_RESOURCE_VER;
    map.registeredResource = e->registered;
    if (nv_check(e, e->api.nvEncMapInputResource(e->session, &map),
                 "nvEncMapInputResource", error, error_cap) < 0)
        goto done;
    e->mapped = map.mappedResource;
    if (map.mappedBufferFmt != NV_ENC_BUFFER_FORMAT_NV12) {
        fail(error, error_cap, "nvEncMapInputResource: expected NV12, got format %u",
             (unsigned int)map.mappedBufferFmt);
        goto done;
    }
    pic.version = NV_ENC_PIC_PARAMS_VER;
    pic.inputWidth = e->init.encodeWidth;
    pic.inputHeight = e->init.encodeHeight;
    pic.inputPitch = e->pitch;
    pic.frameIdx = e->frame_index;
    pic.inputTimeStamp = (uint64_t)pts;
    pic.inputBuffer = e->mapped;
    pic.bufferFmt = NV_ENC_BUFFER_FORMAT_NV12;
    pic.pictureStruct = NV_ENC_PIC_STRUCT_FRAME;
    pic.outputBitstream = e->bitstream;
    if (force_idr)
        pic.encodePicFlags = NV_ENC_PIC_FLAG_FORCEIDR;
    status = e->api.nvEncEncodePicture(e->session, &pic);
    /* NEED_MORE_INPUT accepts input but violates this one-frame contract.
     * Preserve its mapped input/output until EOS + drain in close. Never
     * return an empty successful packet or reuse an in-flight resource.
     */
    if (status == NV_ENC_SUCCESS || status == NV_ENC_ERR_NEED_MORE_INPUT) {
        e->pending = 1;
        if (status == NV_ENC_ERR_NEED_MORE_INPUT)
            e->need_more_input = 1;
    }
    if (nv_check(e, status, "nvEncEncodePicture (synchronous, no frame buffering)",
                 error, error_cap) < 0)
        goto done;
    /* Synchronous output needs a completed picture. With doNotWait set,
     * Linux drivers can return success with an empty buffer before the
     * frame is ready. Only the best-effort close drain polls for a lock.
     */
    lock.version = NV_ENC_LOCK_BITSTREAM_VER;
    lock.outputBitstream = e->bitstream;
    status = e->api.nvEncLockBitstream(e->session, &lock);
    if (status != NV_ENC_SUCCESS) {
        e->lock_failed = 1;
        nv_check(e, status, "nvEncLockBitstream", error, error_cap);
        goto done;
    }
    e->locked = 1;
    /* hwEncodeStatus is not NVENCSTATUS (it reports sub-frame progress).
     * Full-frame synchronous LockBitstream success is the completion signal.
     */
    if (lock.outputTimeStamp != (uint64_t)pts ||
        (lock.pictureType != NV_ENC_PIC_TYPE_IDR && lock.pictureType != NV_ENC_PIC_TYPE_I &&
         lock.pictureType != NV_ENC_PIC_TYPE_P)) {
        fail(error, error_cap, "nvEncLockBitstream: reordered timestamp or unexpected picture type %u",
             (unsigned int)lock.pictureType);
        goto done;
    }
    if (force_idr && lock.pictureType != NV_ENC_PIC_TYPE_IDR) {
        fail(error, error_cap, "nvEncLockBitstream: requested IDR was not produced");
        goto done;
    }
    if (!lock.bitstreamBufferPtr || !lock.bitstreamSizeInBytes) {
        fail(error, error_cap, "nvEncLockBitstream: empty encoded picture");
        goto done;
    }
    if (on_packet(user, (const uint8_t *)lock.bitstreamBufferPtr,
                  (size_t)lock.bitstreamSizeInBytes) != 0) {
        fail(error, error_cap, "encode: packet consumer rejected %u-byte bitstream",
             lock.bitstreamSizeInBytes);
        goto done;
    }
    result = 0;

done:
    if (e->locked) {
        status = e->api.nvEncUnlockBitstream(e->session, e->bitstream);
        if (status == NV_ENC_SUCCESS) {
            e->locked = 0;
            e->pending = 0;
        } else if (result == 0) {
            result = nv_check(e, status, "nvEncUnlockBitstream", error, error_cap);
        }
    }
    if (e->mapped && !e->pending) {
        status = e->api.nvEncUnmapInputResource(e->session, e->mapped);
        if (status == NV_ENC_SUCCESS)
            e->mapped = NULL;
        else if (result == 0)
            result = nv_check(e, status, "nvEncUnmapInputResource", error, error_cap);
    }
    if (result < 0)
        e->failed = 1;
    result = leave(e, result, error, error_cap);
    if (result == 0) {
        *output_pts = pts;
        *keyframe = lock.pictureType == NV_ENC_PIC_TYPE_IDR;
        ++e->frame_index;
    }
    return result;
}

int ic_nvenc_set_rate(IcNvenc *e, uint32_t kbps, uint32_t fps,
                      char *error, size_t error_cap)
{
    NV_ENC_RECONFIGURE_PARAMS params = {0};
    NV_ENC_CONFIG config;
    int result;
    clear_error(error, error_cap);
    if (!e)
        return fail(error, error_cap, "encoder: must not be NULL");
    if (e->failed)
        return fail(error, error_cap, "encoder: failed; close this stream, do not retry");
    if (!kbps || kbps > UINT32_MAX / 1000 || fps < 1 || fps > 60) {
        fail(error, error_cap, "rate: kbps=1..%u and fps=1..60 required", UINT32_MAX / 1000);
        return IC_NVENC_REFUSED;
    }
    if (e->config.rcParams.rateControlMode == NV_ENC_PARAMS_RC_CONSTQP) {
        fail(error, error_cap, "rate: fixed-QP sessions cannot change bitrate");
        return IC_NVENC_REFUSED;
    }
    if (!e->dyn_bitrate) {
        fail(error, error_cap, "NVENC device 0: dynamic bitrate changes are not supported");
        return IC_NVENC_REFUSED;
    }
    if (enter(e, error, error_cap) < 0)
        return -1;
    config = e->config;
    set_bitrate(&config, kbps);
    params.version = NV_ENC_RECONFIGURE_PARAMS_VER;
    params.reInitEncodeParams = e->init;
    params.reInitEncodeParams.frameRateNum = fps;
    params.reInitEncodeParams.encodeConfig = &config;
    result = nv_check(e, e->api.nvEncReconfigureEncoder(e->session, &params),
                      "nvEncReconfigureEncoder", error, error_cap);
    if (result < 0) {
        e->failed = 1;
        goto done;
    }
    e->config = config;
    e->init.frameRateNum = fps;
    result = fetch_headers(e, error, error_cap);
    if (result < 0)
        e->failed = 1;
done:
    return leave(e, result, error, error_cap);
}

void ic_nvenc_close(IcNvenc *e)
{
    int current = 0;
    if (!e)
        return;
    if (e->context) {
        current = e->cuda.ctx_push(e->context) == CUDA_SUCCESS;
        if (!current)
            e->ctx_lost = 1;
    }
    /* Never call NVENC with no context or a foreign thread's CUDA context. */
    if (current && e->session) {
        int eos_ok = 0;
        if (e->initialized && !e->ctx_lost && !e->lock_failed &&
            (!e->failed || e->need_more_input)) {
            NV_ENC_PIC_PARAMS eos = {0};
            NVENCSTATUS status;
            eos.version = NV_ENC_PIC_PARAMS_VER;
            eos.encodePicFlags = NV_ENC_PIC_FLAG_EOS;
            status = e->api.nvEncEncodePicture(e->session, &eos);
            if (status == NV_ENC_SUCCESS)
                eos_ok = 1;
            else if (status == NV_ENC_ERR_DEVICE_NOT_EXIST)
                e->ctx_lost = 1;
        }
        /* Only drain a buffered NEED_MORE_INPUT frame after EOS succeeded
         * (nvEncodeAPI.h), never re-block after a failed LockBitstream.
         */
        if (e->pending && !e->locked && e->need_more_input && eos_ok &&
            !e->lock_failed && !e->ctx_lost) {
            NV_ENC_LOCK_BITSTREAM lock = {0};
            int timed_out = 0;
            NVENCSTATUS status = lock_bitstream_bounded(
                e, &lock, CLOSE_LOCK_TIMEOUT_MS, &timed_out);
            if (status == NV_ENC_SUCCESS) {
                e->locked = 1;
            } else if (timed_out) {
                e->lock_timed_out = 1;
            } else if (status == NV_ENC_ERR_DEVICE_NOT_EXIST) {
                e->ctx_lost = 1;
            }
        }
        if (e->locked &&
            e->api.nvEncUnlockBitstream(e->session, e->bitstream) == NV_ENC_SUCCESS) {
            e->locked = 0;
            e->pending = 0;
        }
        if (e->mapped && !e->pending &&
            e->api.nvEncUnmapInputResource(e->session, e->mapped) == NV_ENC_SUCCESS) {
            e->mapped = NULL;
        }
        if (e->registered && !e->mapped)
            e->api.nvEncUnregisterResource(e->session, e->registered);
        if (e->bitstream && !e->pending)
            e->api.nvEncDestroyBitstreamBuffer(e->session, e->bitstream);
        if (!e->lock_timed_out)
            e->api.nvEncDestroyEncoder(e->session);
    }
    if (current) {
        CUcontext popped = NULL;
        if (e->device_input && !e->pending)
            e->cuda.mem_free(e->device_input);
        if (e->staging && !e->lock_timed_out)
            e->cuda.mem_free_host(e->staging);
        if (e->cuda.ctx_pop(&popped) != CUDA_SUCCESS || popped != e->context)
            e->ctx_lost = 1;
    }
    if (e->shared)
        release_context(&e->cuda, e->shared, e->ctx_lost || e->lock_timed_out);
    free(e);
}
