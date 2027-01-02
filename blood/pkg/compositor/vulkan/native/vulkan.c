#define _GNU_SOURCE
#define VK_NO_PROTOTYPES
#include <vulkan/vulkan.h>
#include "../../../frame/dmabuf/include/blood_dmabuf.h"

#include <dlfcn.h>
#include <errno.h>
#include <fcntl.h>
#include <limits.h>
#ifdef __GLIBC__
#include <malloc.h>
#endif
#include <pthread.h>
#include <stdio.h>
#include <stddef.h>
#include <stdlib.h>
#include <string.h>
#include <sys/stat.h>
#include <unistd.h>

/* Flat C ABI. No pointers into a Blood call survive submission. */
enum { INVALID = -1, DISABLED = -2, SHADER = -3, STALE = -4, FAULT = -5, FORMAT = -6, DEVICE_LOST = -7 };
enum { ENGINES = 16, DEPTH = 16, PAGE_DRAWS = 256, LAYERS = 2048, OUTPUTS = 32, MAX_AUX_SURFACES = 512, MAX_DELAY_SLOTS = 1280, CACHE_LIMIT = 64 << 20 };
enum { STILLS = 128, STILL_LIMIT = 512 << 20, UPLOADS = 16, UPLOAD_LIMIT = 128 << 20, POOLED = 32, POOL_LIMIT = 256 << 20 };
enum { BGRA = 0, HALF = 2, NV12 = 3, P010 = 4 };
enum { BLEND_VARIANTS = 8, PACK_VARIANTS = 3 };
/* Blood schedules all dependencies and lifetimes. A pass owns exactly
 * width x height valid pixels, regardless of the backing slot capacity. */
typedef struct {
    uint32_t layer, width, height, target, base;
    uint32_t aux_width, aux_height, delay_write, delay_read, pad0;
    uint64_t aux_token;
    float op[7][4];
} CanvasPass;
typedef struct { uint32_t slot, width, height, pad0; } DelaySpec;
typedef struct { uint32_t width[3], height[3]; } CanvasPool;
/* Matches compositor.ShaderParams. Width is blur on a shadow draw. */
typedef struct {
    uint32_t flags;
    float width, offset_x, offset_y;
    float border[4], background[4], picture[4];
    float correction[4], hue[4], multiply[4], add[4];
    float key_color[4], key_range[4], key_adjust[4];
    float corners[4], stage[7][4], clip[4][4];
} LayerEffects;

typedef struct {
    uint32_t kind, blend, matrix, range, width, height;
    uint64_t token, frame;
    float dst[4], crop[4], solid[4], radius, opacity, rotation;
    uint32_t seed;
    LayerEffects fx;
    uint64_t mask_token;
    uint32_t mask_kind, mask_matrix, mask_range, mask_width, mask_height, mask_pad;
    float mask_crop[4];
} Layer;
typedef struct {
    uint32_t width, height, format, matrix, range, site, transfer, filter, key, pad;
    uint64_t token;
} Output;
typedef struct {
    uint32_t logical_w, logical_h, width, height;
    float bg[4];
} Header;
typedef struct {
    uint64_t gpu_ns, submitted, completed, external, staged;
    uint32_t warm, errors, high_requested, high_granted, timestamps, opaque, dma, pad;
} Stats;

_Static_assert(sizeof(CanvasPool) == 24 && sizeof(CanvasPass) == 160 && offsetof(CanvasPass, aux_token) == 40 &&
               offsetof(CanvasPass, op) == 48 && sizeof(DelaySpec) == 16, "filter ABI");
_Static_assert(sizeof(LayerEffects) == 368 && offsetof(LayerEffects, flags) == 0 &&
               offsetof(LayerEffects, width) == 4 && offsetof(LayerEffects, offset_x) == 8 &&
               offsetof(LayerEffects, offset_y) == 12 && offsetof(LayerEffects, border) == 16 &&
               offsetof(LayerEffects, background) == 32 && offsetof(LayerEffects, picture) == 48 &&
               offsetof(LayerEffects, correction) == 64 && offsetof(LayerEffects, hue) == 80 &&
               offsetof(LayerEffects, multiply) == 96 && offsetof(LayerEffects, add) == 112 &&
               offsetof(LayerEffects, key_color) == 128 && offsetof(LayerEffects, key_range) == 144 &&
               offsetof(LayerEffects, key_adjust) == 160 && offsetof(LayerEffects, corners) == 176 &&
               offsetof(LayerEffects, stage) == 192 && offsetof(LayerEffects, clip) == 304, "layer effects ABI");

/* Push constant layouts match layer.glsl and pack.comp. */
typedef struct { uint32_t pitch, uv_pitch, offset, uv_offset; } Layout;
typedef struct {
    float dst[4], crop[4], solid[4], canvas[2], radius, opacity, rotation;
    uint32_t kind, matrix, range, lo, hi, seed, width, height;
    Layout layout;
    uint32_t fx_index, flags;
} Draw;
typedef struct {
    uint32_t width, height, format, matrix, range, site, transfer, filter, key;
    Layout layout;
} Pack;

_Static_assert(sizeof(Layer) == 520 && offsetof(Layer, fx) == 104 && offsetof(Layer, mask_token) == 472, "layer ABI");
_Static_assert(sizeof(Draw) == 124 && sizeof(Draw) <= 128 && sizeof(Pack) == 52 &&
               offsetof(Draw, dst) == 0 && offsetof(Draw, crop) == 16 && offsetof(Draw, solid) == 32 &&
               offsetof(Draw, canvas) == 48 && offsetof(Draw, radius) == 56 && offsetof(Draw, opacity) == 60 &&
               offsetof(Draw, rotation) == 64 && offsetof(Draw, kind) == 68 && offsetof(Draw, matrix) == 72 &&
               offsetof(Draw, range) == 76 && offsetof(Draw, lo) == 80 && offsetof(Draw, hi) == 84 &&
               offsetof(Draw, seed) == 88 && offsetof(Draw, width) == 92 && offsetof(Draw, height) == 96 &&
               offsetof(Draw, layout) == 100 && offsetof(Draw, fx_index) == 116 && offsetof(Draw, flags) == 120,
               "layer.glsl push constants");

#define CORE(F) \
    F(CreateInstance) F(DestroyInstance) F(EnumeratePhysicalDevices) F(GetPhysicalDeviceProperties) \
    F(GetPhysicalDeviceFeatures2) F(GetPhysicalDeviceQueueFamilyProperties) F(GetPhysicalDeviceFormatProperties) \
    F(GetPhysicalDeviceExternalBufferProperties) F(EnumerateDeviceExtensionProperties) \
    F(GetPhysicalDeviceMemoryProperties) F(CreateDevice) F(DestroyDevice) F(GetDeviceQueue) \
    F(GetDeviceProcAddr) F(DeviceWaitIdle) F(CreateCommandPool) F(DestroyCommandPool) \
    F(AllocateCommandBuffers) F(ResetCommandBuffer) F(BeginCommandBuffer) F(EndCommandBuffer) \
    F(CreateImage) F(DestroyImage) F(GetImageMemoryRequirements) F(BindImageMemory) \
    F(CreateImageView) F(DestroyImageView) F(CreateSampler) F(DestroySampler) \
    F(CreateBuffer) F(DestroyBuffer) F(GetBufferMemoryRequirements) F(BindBufferMemory) \
    F(AllocateMemory) F(FreeMemory) F(MapMemory) F(UnmapMemory) F(InvalidateMappedMemoryRanges) \
    F(CreateShaderModule) F(DestroyShaderModule) \
    F(CreatePipelineCache) F(DestroyPipelineCache) F(GetPipelineCacheData) F(CreatePipelineLayout) \
    F(DestroyPipelineLayout) F(CreateGraphicsPipelines) F(CreateComputePipelines) F(DestroyPipeline) \
    F(CreateDescriptorSetLayout) F(DestroyDescriptorSetLayout) F(CreateDescriptorPool) \
    F(DestroyDescriptorPool) F(ResetDescriptorPool) F(AllocateDescriptorSets) F(UpdateDescriptorSets) \
    F(CreateFence) F(DestroyFence) F(ResetFences) F(WaitForFences) F(GetFenceStatus) F(QueueSubmit) \
    F(CreateQueryPool) F(DestroyQueryPool) F(GetQueryPoolResults) F(CmdResetQueryPool) F(CmdWriteTimestamp) \
    F(CmdPipelineBarrier) F(CmdBeginRendering) F(CmdEndRendering) F(CmdSetViewport) F(CmdSetScissor) \
    F(CmdBindPipeline) F(CmdBindDescriptorSets) F(CmdPushConstants) F(CmdDraw) F(CmdDispatch) F(CmdCopyBuffer) F(CmdBlitImage)

#define DECLARE(name) static PFN_vk##name vk##name;
CORE(DECLARE)
#undef DECLARE
static pthread_once_t once = PTHREAD_ONCE_INIT;
static bool available;

/* Probes and sessions share one loader instance. Recreating it for every
 * probe and open eventually breaks external-memory imports on some drivers.
 * Logical devices, queues, buffers and synchronization remain per engine. */
static VkInstance instance;

static void close_instance(void) {
    vkDestroyInstance(instance, NULL);
}

static void load(void) {
    void *lib = dlopen("libvulkan.so.1", RTLD_NOW | RTLD_LOCAL);
    if (!lib) return;
#define RESOLVE(name) if (!(vk##name = dlsym(lib, "vk" #name))) return;
    CORE(RESOLVE)
#undef RESOLVE
    VkApplicationInfo app = { .sType = VK_STRUCTURE_TYPE_APPLICATION_INFO, .apiVersion = VK_API_VERSION_1_3 };
    VkInstanceCreateInfo ci = { .sType = VK_STRUCTURE_TYPE_INSTANCE_CREATE_INFO, .pApplicationInfo = &app };
    if (vkCreateInstance(&ci, NULL, &instance)) return;
    if (atexit(close_instance)) { close_instance(); return; }
    available = true;
}

typedef struct {
    VkBuffer buffer;
    VkDeviceMemory memory;
    VkDeviceSize size;
    void *host;
    bool noncoherent;
} Buffer;

typedef struct {
    const BloodDmaSurface *lease;
    Buffer buffer;
    uint32_t slot;
    unsigned users;
} Export;

/* A nonzero width denotes a sealed, tightly packed BGRA input at offset zero. */
typedef struct {
    dev_t dev;
    ino_t ino;
    uint32_t width, height;
} StillKey;

typedef struct {
    StillKey key;
    Buffer buffer;
    int fd;
    unsigned users;
    uint64_t last_use;
} Still;

/* Idle, fence-retired Vulkan buffers for memfd outputs, keyed by exact
 * requested VkBuffer size and memory mode. */
typedef struct {
    Buffer buffer;
    uint64_t req_size, last_use;
    unsigned mode;
} Pooled;

/* Uploaded GPU copy of an imported, size-sealed memfd input, reused across
 * separate submissions for the same bound token (e.g. program + ISO renders
 * on one tick). Replaced as soon as a newer token arrives for the same slot. */
typedef struct {
    uint64_t token;
    const BloodDmaSurface *lease;
    Buffer planes[2];
    uint64_t sizes[2];
    unsigned users;
    uint64_t last_use;
    bool stale;
} Upload;

typedef struct {
    const BloodDmaSurface *lease;
    Export *owned;
    StillKey key;
    Still *cached;
    Upload *uploaded;
    uint64_t token;
    Buffer planes[2], staging[2];
    bool output, software, cache_upload;
} Surface;

typedef struct {
    VkImage canvas;
    VkDeviceMemory memory;
    VkImageView view;
    uint32_t width, height;
} Canvas;

/* One descriptor and one coherent, immutable record per draw. Additional
 * pages belong to this frame until its fence retires. */
typedef struct DrawPage {
    struct DrawPage *next;
    VkDescriptorPool pool;
    Buffer effects;
    unsigned used;
} DrawPage;

typedef struct {
    VkCommandBuffer cmd;
    VkFence fence;
    VkQueryPool queries;
    DrawPage *pages, *page;
    Canvas main;
    Surface *surfaces;
    unsigned surfaces_cap;
    unsigned count;
} Frame;

typedef struct {
    VkPhysicalDevice physical;
    VkPhysicalDeviceProperties props;
    VkPhysicalDeviceMemoryProperties memory;
    uint32_t family, bits, limit, depth;
    VkDevice device;
    VkQueue queue;
    VkCommandPool commands;
    VkDescriptorSetLayout sets[2];
    VkPipelineLayout layouts[2];
    VkShaderModule vert, frag, comp;
    VkPipelineCache cache;
    bool cache_dirty, soft_spec, lost;
    uint32_t soft_pat;
    char cache_path[PATH_MAX];
    VkPipeline blends[BLEND_VARIANTS][7], pack[PACK_VARIANTS];
    VkSampler sampler;
    Buffer dummy;
    Canvas filters[3], blank, delays[MAX_DELAY_SLOTS];
    bool blank_ready, delay_ready[MAX_DELAY_SLOTS];
    PFN_vkGetMemoryFdKHR get_fd;
    PFN_vkGetMemoryFdPropertiesKHR fd_props;
    bool foreign;
    Stats stats;
    Export exports[OUTPUTS];
    unsigned next_export;
    Still stills[STILLS];
    uint64_t still_clock;
    Upload uploads[UPLOADS];
    uint64_t upload_clock;
    Pooled pool[POOLED];
    uint64_t pool_clock;
    Frame frames[DEPTH];
} Engine;

typedef struct {
    pthread_mutex_t mutex;
    uint32_t gen;
    Engine *engine;
} Slot;

static Slot slots[ENGINES];
static pthread_once_t slot_once = PTHREAD_ONCE_INIT;

static void init_slots(void) {
    for (unsigned i = 0; i < ENGINES; ++i) pthread_mutex_init(&slots[i].mutex, NULL);
}

static Engine *lock_engine(uint32_t id, uint32_t gen) {
    if (id >= ENGINES) return NULL;
    pthread_once(&slot_once, init_slots);
    Slot *s = &slots[id];
    pthread_mutex_lock(&s->mutex);
    if (s->engine && gen == s->gen) return s->engine;
    pthread_mutex_unlock(&s->mutex);
    return NULL;
}

static int unlock(uint32_t id, int rc) {
    pthread_mutex_unlock(&slots[id].mutex);
    return rc;
}

static bool suitable(VkPhysicalDevice gpu, uint32_t *family, uint32_t *bits) {
    VkPhysicalDeviceDynamicRenderingFeatures rendering = {
        .sType = VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_DYNAMIC_RENDERING_FEATURES
    };
    VkPhysicalDevice8BitStorageFeatures bytes = {
        .sType = VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_8BIT_STORAGE_FEATURES, .pNext = &rendering
    };
    VkPhysicalDeviceFeatures2 features = { .sType = VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_FEATURES_2, .pNext = &bytes };
    vkGetPhysicalDeviceFeatures2(gpu, &features);
    if (!rendering.dynamicRendering || !bytes.storageBuffer8BitAccess) return false;
    VkFormatProperties props;
    vkGetPhysicalDeviceFormatProperties(gpu, VK_FORMAT_R16G16B16A16_SFLOAT, &props);
    VkFormatFeatureFlags required = VK_FORMAT_FEATURE_COLOR_ATTACHMENT_BIT |
        VK_FORMAT_FEATURE_COLOR_ATTACHMENT_BLEND_BIT | VK_FORMAT_FEATURE_SAMPLED_IMAGE_BIT;
    if ((props.optimalTilingFeatures & required) != required) return false;
    uint32_t n = 0;
    vkGetPhysicalDeviceQueueFamilyProperties(gpu, &n, NULL);
    VkQueueFamilyProperties *q = calloc(n, sizeof(*q));
    if (!q) return false;
    vkGetPhysicalDeviceQueueFamilyProperties(gpu, &n, q);
    VkQueueFlags flags = VK_QUEUE_GRAPHICS_BIT | VK_QUEUE_COMPUTE_BIT;
    uint32_t i = 0;
    while (i < n && (!q[i].queueCount || (q[i].queueFlags & flags) != flags)) ++i;
    if (i < n) { *family = i; *bits = q[i].timestampValidBits; }
    free(q);
    return i < n;
}

static int discover(Engine *e) {
    pthread_once(&once, load);
    if (!available) return DISABLED;
    uint32_t n = 0;
    if (vkEnumeratePhysicalDevices(instance, &n, NULL) || !n) return DISABLED;
    VkPhysicalDevice *devices = calloc(n, sizeof(*devices));
    if (!devices) return FAULT;
    if (vkEnumeratePhysicalDevices(instance, &n, devices)) { free(devices); return DISABLED; }
    unsigned best = 0;
    for (uint32_t i = 0; i < n; ++i) {
        VkPhysicalDeviceProperties p;
        vkGetPhysicalDeviceProperties(devices[i], &p);
        unsigned rank = p.deviceType == VK_PHYSICAL_DEVICE_TYPE_DISCRETE_GPU ? 3 :
                        p.deviceType == VK_PHYSICAL_DEVICE_TYPE_CPU ? 1 : 2;
        uint32_t family, bits;
        if (rank <= best || p.apiVersion < VK_API_VERSION_1_3 || !suitable(devices[i], &family, &bits)) continue;
        best = rank;
        e->props = p;
        e->family = family;
        e->bits = bits;
        e->physical = devices[i];
    }
    free(devices);
    if (!best) return DISABLED;
    const VkPhysicalDeviceLimits *l = &e->props.limits;
    e->limit = l->maxImageDimension2D < 16384 ? l->maxImageDimension2D : 16384;
    if (e->limit > l->maxFramebufferWidth) e->limit = l->maxFramebufferWidth;
    if (e->limit > l->maxFramebufferHeight) e->limit = l->maxFramebufferHeight;
    vkGetPhysicalDeviceMemoryProperties(e->physical, &e->memory);
    return 0;
}

int32_t blood_vk_probe(uint32_t *limit) {
    Engine *e = calloc(1, sizeof(*e));
    if (!e) return FAULT;
    int rc = discover(e);
    *limit = e->limit;
    free(e);
    return rc;
}

static bool has_extension(const VkExtensionProperties *ext, uint32_t n, const char *name) {
    for (uint32_t i = 0; i < n; ++i) if (!strcmp(ext[i].extensionName, name)) return true;
    return false;
}

static bool shareable(Engine *e, VkExternalMemoryHandleTypeFlagBits type) {
    VkPhysicalDeviceExternalBufferInfo info = { .sType = VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_EXTERNAL_BUFFER_INFO,
        .usage = VK_BUFFER_USAGE_STORAGE_BUFFER_BIT, .handleType = type };
    VkExternalBufferProperties props = { .sType = VK_STRUCTURE_TYPE_EXTERNAL_BUFFER_PROPERTIES };
    vkGetPhysicalDeviceExternalBufferProperties(e->physical, &info, &props);
    VkExternalMemoryFeatureFlags want = VK_EXTERNAL_MEMORY_FEATURE_IMPORTABLE_BIT |
        VK_EXTERNAL_MEMORY_FEATURE_EXPORTABLE_BIT;
    VkExternalMemoryFeatureFlags got = props.externalMemoryProperties.externalMemoryFeatures;
    return (got & want) == want && !(got & VK_EXTERNAL_MEMORY_FEATURE_DEDICATED_ONLY_BIT);
}

static int create_device(Engine *e) {
    uint32_t n = 0, count = 0;
    if (vkEnumerateDeviceExtensionProperties(e->physical, NULL, &n, NULL)) return FAULT;
    VkExtensionProperties *ext = calloc(n, sizeof(*ext));
    if (!ext && n) return FAULT;
    if (vkEnumerateDeviceExtensionProperties(e->physical, NULL, &n, ext)) { free(ext); return FAULT; }
    const char *names[4];
    if (has_extension(ext, n, VK_KHR_EXTERNAL_MEMORY_FD_EXTENSION_NAME)) {
        names[count++] = VK_KHR_EXTERNAL_MEMORY_FD_EXTENSION_NAME;
        e->stats.opaque = shareable(e, VK_EXTERNAL_MEMORY_HANDLE_TYPE_OPAQUE_FD_BIT);
        if (has_extension(ext, n, VK_EXT_EXTERNAL_MEMORY_DMA_BUF_EXTENSION_NAME)) {
            names[count++] = VK_EXT_EXTERNAL_MEMORY_DMA_BUF_EXTENSION_NAME;
            e->stats.dma = shareable(e, VK_EXTERNAL_MEMORY_HANDLE_TYPE_DMA_BUF_BIT_EXT);
            if (has_extension(ext, n, VK_EXT_QUEUE_FAMILY_FOREIGN_EXTENSION_NAME)) {
                e->foreign = true;
                names[count++] = VK_EXT_QUEUE_FAMILY_FOREIGN_EXTENSION_NAME;
            }
        }
    }
    if (has_extension(ext, n, VK_EXT_GLOBAL_PRIORITY_EXTENSION_NAME)) {
        e->stats.high_requested = 1;
        names[count++] = VK_EXT_GLOBAL_PRIORITY_EXTENSION_NAME;
    }
    free(ext);
    VkDeviceQueueGlobalPriorityCreateInfoKHR high = {
        .sType = VK_STRUCTURE_TYPE_DEVICE_QUEUE_GLOBAL_PRIORITY_CREATE_INFO_KHR,
        .globalPriority = VK_QUEUE_GLOBAL_PRIORITY_HIGH_KHR
    };
    float priority = 1;
    VkDeviceQueueCreateInfo queue = { .sType = VK_STRUCTURE_TYPE_DEVICE_QUEUE_CREATE_INFO,
        .pNext = e->stats.high_requested ? &high : NULL, .queueFamilyIndex = e->family,
        .queueCount = 1, .pQueuePriorities = &priority };
    VkPhysicalDeviceDynamicRenderingFeatures rendering = {
        .sType = VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_DYNAMIC_RENDERING_FEATURES, .dynamicRendering = VK_TRUE
    };
    VkPhysicalDevice8BitStorageFeatures bytes = { .sType = VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_8BIT_STORAGE_FEATURES,
        .pNext = &rendering, .storageBuffer8BitAccess = VK_TRUE };
    VkDeviceCreateInfo ci = { .sType = VK_STRUCTURE_TYPE_DEVICE_CREATE_INFO, .pNext = &bytes,
        .queueCreateInfoCount = 1, .pQueueCreateInfos = &queue,
        .enabledExtensionCount = count, .ppEnabledExtensionNames = names };
    VkResult result = vkCreateDevice(e->physical, &ci, NULL, &e->device);
    if (queue.pNext && (result == VK_ERROR_NOT_PERMITTED_KHR || result == VK_ERROR_INITIALIZATION_FAILED ||
                        result == VK_ERROR_FEATURE_NOT_PRESENT)) {
        queue.pNext = NULL;
        result = vkCreateDevice(e->physical, &ci, NULL, &e->device);
    }
    if (result) return DISABLED;
    e->stats.high_granted = queue.pNext != NULL;
    e->stats.timestamps = e->bits != 0;
    vkGetDeviceQueue(e->device, e->family, 0, &e->queue);
    if (e->stats.opaque || e->stats.dma) {
        e->get_fd = (PFN_vkGetMemoryFdKHR)vkGetDeviceProcAddr(e->device, "vkGetMemoryFdKHR");
        e->fd_props = (PFN_vkGetMemoryFdPropertiesKHR)vkGetDeviceProcAddr(e->device, "vkGetMemoryFdPropertiesKHR");
        if (!e->get_fd || !e->fd_props) e->stats.opaque = e->stats.dma = 0;
    }
    return 0;
}

/* Loading is bounded and uses regular files only. A stale or malformed cache
 * is a cold start. Write a complete replacement next to the old file. */
static void *read_file(const char *path, size_t limit, size_t *size) {
    int fd = open(path, O_RDONLY | O_CLOEXEC | O_NOFOLLOW | O_NONBLOCK);
    if (fd < 0) return NULL;
    struct stat st;
    uint8_t *data = NULL;
    if (!fstat(fd, &st) && S_ISREG(st.st_mode) && st.st_size > 0 && (uint64_t)st.st_size <= limit) {
        size_t n = (size_t)st.st_size;
        data = malloc(n);
        if (data) {
            for (size_t pos = 0; pos < n;) {
                ssize_t got = read(fd, data + pos, n - pos);
                if (got < 0 && errno == EINTR) continue;
                if (got <= 0) { free(data); data = NULL; break; }
                pos += (size_t)got;
            }
            if (data) *size = n;
        }
    }
    close(fd);
    return data;
}

static int cache_open(Engine *e, const char *path, VkPipelineCache *cache) {
    size_t n = 0;
    VkPipelineCacheHeaderVersionOne *h = *path ? read_file(path, CACHE_LIMIT, &n) : NULL;
    VkPipelineCacheCreateInfo ci = { .sType = VK_STRUCTURE_TYPE_PIPELINE_CACHE_CREATE_INFO };
    if (h && n >= sizeof(*h) && h->headerVersion == VK_PIPELINE_CACHE_HEADER_VERSION_ONE &&
        h->headerSize == sizeof(*h) && h->vendorID == e->props.vendorID && h->deviceID == e->props.deviceID &&
        !memcmp(h->pipelineCacheUUID, e->props.pipelineCacheUUID, VK_UUID_SIZE)) {
        ci.initialDataSize = n;
        ci.pInitialData = h;
    }
    VkResult r = vkCreatePipelineCache(e->device, &ci, NULL, cache);
    if (r && ci.initialDataSize) {
        ci.initialDataSize = 0;
        ci.pInitialData = NULL;
        r = vkCreatePipelineCache(e->device, &ci, NULL, cache);
    }
    e->stats.warm = !r && ci.initialDataSize != 0;
    free(h);
    return r ? FAULT : 0;
}

static void cache_save(Engine *e, const char *path, VkPipelineCache cache) {
    size_t n = 0;
    if (!*path || vkGetPipelineCacheData(e->device, cache, &n, NULL) || !n || n > CACHE_LIMIT) return;
    uint8_t *data = malloc(n);
    if (!data) return;
    if (!vkGetPipelineCacheData(e->device, cache, &n, data)) {
        char tmp[PATH_MAX + 16];
        strcpy(tmp, path);
        strcat(tmp, ".XXXXXX");
        int fd = mkostemp(tmp, O_CLOEXEC);
        if (fd >= 0) {
            size_t pos = 0;
            while (pos < n) {
                ssize_t wrote = write(fd, data + pos, n - pos);
                if (wrote < 0 && errno == EINTR) continue;
                if (wrote <= 0) break;
                pos += (size_t)wrote;
            }
            if (close(fd) || pos != n || rename(tmp, path)) unlink(tmp);
        }
    }
    free(data);
}

static int shader(Engine *e, const char *dir, const char *name, VkShaderModule *out) {
    char path[PATH_MAX + 32];
    strcpy(path, dir);
    strcat(path, name);
    size_t n = 0;
    uint32_t *words = read_file(path, 4 << 20, &n);
    if (!words || n < 20 || (n & 3) || words[0] != 0x07230203) { free(words); return SHADER; }
    VkShaderModuleCreateInfo ci = { .sType = VK_STRUCTURE_TYPE_SHADER_MODULE_CREATE_INFO,
        .codeSize = n, .pCode = words };
    VkResult r = vkCreateShaderModule(e->device, &ci, NULL, out);
    free(words);
    return r ? SHADER : 0;
}

#define DRAW_STAGES (VK_SHADER_STAGE_VERTEX_BIT | VK_SHADER_STAGE_FRAGMENT_BIT)
static int pipeline_layout(Engine *e, unsigned pack) {
    VkDescriptorSetLayoutBinding bindings[5] = {0};
    unsigned count = pack ? 3 : 5;
    for (unsigned i = 0; i < count; ++i) {
        bindings[i] = (VkDescriptorSetLayoutBinding){ .binding = i, .descriptorCount = 1,
            .descriptorType = ((pack && !i) || i >= 3) ? VK_DESCRIPTOR_TYPE_COMBINED_IMAGE_SAMPLER : VK_DESCRIPTOR_TYPE_STORAGE_BUFFER,
            .stageFlags = pack ? VK_SHADER_STAGE_COMPUTE_BIT : i == 2 ? DRAW_STAGES : VK_SHADER_STAGE_FRAGMENT_BIT };
    }
    VkDescriptorSetLayoutCreateInfo set = { .sType = VK_STRUCTURE_TYPE_DESCRIPTOR_SET_LAYOUT_CREATE_INFO,
        .bindingCount = count, .pBindings = bindings };
    if (vkCreateDescriptorSetLayout(e->device, &set, NULL, &e->sets[pack])) return FAULT;
    VkPushConstantRange push = { .stageFlags = pack ? VK_SHADER_STAGE_COMPUTE_BIT : DRAW_STAGES,
        .size = pack ? sizeof(Pack) : sizeof(Draw) };
    VkPipelineLayoutCreateInfo ci = { .sType = VK_STRUCTURE_TYPE_PIPELINE_LAYOUT_CREATE_INFO,
        .setLayoutCount = 1, .pSetLayouts = &e->sets[pack], .pushConstantRangeCount = 1, .pPushConstantRanges = &push };
    return vkCreatePipelineLayout(e->device, &ci, NULL, &e->layouts[pack]) ? FAULT : 0;
}

static int ensure_blend(Engine *e, unsigned i, uint32_t variant) {
    if (i >= 7 || variant >= BLEND_VARIANTS) return FAULT;
    if (e->blends[variant][i]) return 0;
    /* 0: general, 1: general+resample, 2..7: CPU-only LAYER_MODE 1..6. */
    uint32_t data[3] = { variant == 1u ? 1u : 0u, variant >= 2u ? variant - 1u : 0u, e->soft_pat };
    VkSpecializationMapEntry spec_entries[3] = {
        { 0, 0, sizeof(uint32_t) }, { 1, sizeof(uint32_t), sizeof(uint32_t) }, { 2, 2 * sizeof(uint32_t), sizeof(uint32_t) }
    };
    VkSpecializationInfo spec = { .mapEntryCount = e->soft_spec ? 3u : 1u, .pMapEntries = spec_entries,
        .dataSize = (e->soft_spec ? 3u : 1u) * sizeof(uint32_t), .pData = data };
    VkPipelineShaderStageCreateInfo stages[2] = {
        { .sType = VK_STRUCTURE_TYPE_PIPELINE_SHADER_STAGE_CREATE_INFO,
          .stage = VK_SHADER_STAGE_VERTEX_BIT, .module = e->vert, .pName = "main" },
        { .sType = VK_STRUCTURE_TYPE_PIPELINE_SHADER_STAGE_CREATE_INFO,
          .stage = VK_SHADER_STAGE_FRAGMENT_BIT, .module = e->frag, .pName = "main",
          .pSpecializationInfo = &spec },
    };
    VkFormat format = VK_FORMAT_R16G16B16A16_SFLOAT;
    VkPipelineRenderingCreateInfo rendering = { .sType = VK_STRUCTURE_TYPE_PIPELINE_RENDERING_CREATE_INFO,
        .colorAttachmentCount = 1, .pColorAttachmentFormats = &format };
    VkPipelineVertexInputStateCreateInfo vertex = { .sType = VK_STRUCTURE_TYPE_PIPELINE_VERTEX_INPUT_STATE_CREATE_INFO };
    VkPipelineInputAssemblyStateCreateInfo assembly = { .sType = VK_STRUCTURE_TYPE_PIPELINE_INPUT_ASSEMBLY_STATE_CREATE_INFO,
        .topology = VK_PRIMITIVE_TOPOLOGY_TRIANGLE_STRIP };
    VkPipelineViewportStateCreateInfo viewport = { .sType = VK_STRUCTURE_TYPE_PIPELINE_VIEWPORT_STATE_CREATE_INFO,
        .viewportCount = 1, .scissorCount = 1 };
    VkPipelineRasterizationStateCreateInfo raster = { .sType = VK_STRUCTURE_TYPE_PIPELINE_RASTERIZATION_STATE_CREATE_INFO,
        .lineWidth = 1, .polygonMode = VK_POLYGON_MODE_FILL };
    VkPipelineMultisampleStateCreateInfo ms = { .sType = VK_STRUCTURE_TYPE_PIPELINE_MULTISAMPLE_STATE_CREATE_INFO,
        .rasterizationSamples = VK_SAMPLE_COUNT_1_BIT };
    VkDynamicState dynamic[] = { VK_DYNAMIC_STATE_VIEWPORT, VK_DYNAMIC_STATE_SCISSOR };
    VkPipelineDynamicStateCreateInfo dyn = { .sType = VK_STRUCTURE_TYPE_PIPELINE_DYNAMIC_STATE_CREATE_INFO,
        .dynamicStateCount = 2, .pDynamicStates = dynamic };
    /* Blend.code: normal, additive, multiply, subtract, screen, lighten, darken. */
    bool keep = i == 2 || i == 3 || i == 6;
    VkPipelineColorBlendAttachmentState att = { .blendEnable = VK_TRUE, .colorWriteMask = 15,
        .alphaBlendOp = VK_BLEND_OP_ADD,
        .srcAlphaBlendFactor = keep ? VK_BLEND_FACTOR_ZERO : VK_BLEND_FACTOR_ONE,
        .dstAlphaBlendFactor = keep ? VK_BLEND_FACTOR_ONE : VK_BLEND_FACTOR_ONE_MINUS_SRC_ALPHA,
        .colorBlendOp = VK_BLEND_OP_ADD,
        .srcColorBlendFactor = VK_BLEND_FACTOR_ONE,
        .dstColorBlendFactor = VK_BLEND_FACTOR_ONE_MINUS_SRC_ALPHA };
    switch (i) {
        case 1: att.dstColorBlendFactor = VK_BLEND_FACTOR_ONE; break;
        case 2: att.srcColorBlendFactor = VK_BLEND_FACTOR_DST_COLOR; break;
        case 3:
            att.colorBlendOp = VK_BLEND_OP_REVERSE_SUBTRACT;
            att.dstColorBlendFactor = VK_BLEND_FACTOR_ONE;
            break;
        case 4:
            att.srcColorBlendFactor = VK_BLEND_FACTOR_ONE;
            att.dstColorBlendFactor = VK_BLEND_FACTOR_ONE_MINUS_SRC_COLOR;
            break;
        case 5:
        case 6:
            att.colorBlendOp = i == 5 ? VK_BLEND_OP_MAX : VK_BLEND_OP_MIN;
            att.srcColorBlendFactor = att.dstColorBlendFactor = VK_BLEND_FACTOR_ONE;
            break;
    }
    VkPipelineColorBlendStateCreateInfo blend = { .sType = VK_STRUCTURE_TYPE_PIPELINE_COLOR_BLEND_STATE_CREATE_INFO,
        .attachmentCount = 1, .pAttachments = &att };
    VkGraphicsPipelineCreateInfo ci = { .sType = VK_STRUCTURE_TYPE_GRAPHICS_PIPELINE_CREATE_INFO,
        .pNext = &rendering, .stageCount = 2, .pStages = stages, .pVertexInputState = &vertex,
        .pInputAssemblyState = &assembly, .pViewportState = &viewport, .pRasterizationState = &raster,
        .pMultisampleState = &ms, .pColorBlendState = &blend, .pDynamicState = &dyn, .layout = e->layouts[0] };
    if (vkCreateGraphicsPipelines(e->device, e->cache, 1, &ci, NULL, &e->blends[variant][i])) return FAULT;
    e->cache_dirty = true;
    return 0;
}

static int ensure_pack(Engine *e, uint32_t mode) {
    if (mode >= PACK_VARIANTS) return FAULT;
    if (e->pack[mode]) return 0;
    VkSpecializationMapEntry entry = { 0, 0, sizeof(mode) };
    VkSpecializationInfo spec = { .mapEntryCount = 1, .pMapEntries = &entry,
        .dataSize = sizeof(mode), .pData = &mode };
    VkPipelineShaderStageCreateInfo stage = { .sType = VK_STRUCTURE_TYPE_PIPELINE_SHADER_STAGE_CREATE_INFO,
        .stage = VK_SHADER_STAGE_COMPUTE_BIT, .module = e->comp, .pName = "main",
        .pSpecializationInfo = mode ? &spec : NULL };
    VkComputePipelineCreateInfo compute = { .sType = VK_STRUCTURE_TYPE_COMPUTE_PIPELINE_CREATE_INFO,
        .layout = e->layouts[1], .stage = stage };
    if (vkCreateComputePipelines(e->device, e->cache, 1, &compute, NULL, &e->pack[mode])) return FAULT;
    e->cache_dirty = true;
    return 0;
}

static int build(Engine *e, const char *dir, const char *path) {
    /* Specialize common draws and 1:1 packs on Mesa lavapipe (CPU Vulkan).
     * Mesa < 25 (22.3 reports driverVersion 0.0.1) predicates dynamic branches
     * and scalarizes runtime integer division (SOFT_PATTERN=1). Mesa 25+ still
     * pays per-invocation overhead for the dynamically indexed glyph tables and
     * full uber-shader, so it uses SOFT_PATTERN=2 (keeping native division).
     * Hardware GPUs keep the single general shader with default constants. */
    e->soft_spec = e->props.deviceType == VK_PHYSICAL_DEVICE_TYPE_CPU &&
        e->props.vendorID == VK_VENDOR_ID_MESA;
    e->soft_pat = !e->soft_spec ? 0u :
        (VK_API_VERSION_MAJOR(e->props.driverVersion) < 25u ? 1u : 2u);
    strcpy(e->cache_path, path);
    int rc = cache_open(e, path, &e->cache);
    if (!rc) rc = shader(e, dir, "/layer.vert.spv", &e->vert);
    if (!rc) rc = shader(e, dir, "/layer.frag.spv", &e->frag);
    if (!rc) rc = shader(e, dir, "/pack.comp.spv", &e->comp);
    if (!rc && (pipeline_layout(e, 0) || pipeline_layout(e, 1))) rc = FAULT;
    if (!rc) rc = ensure_pack(e, e->soft_spec ? 1u : 0u);
    /* Compile only the normal blend pipeline eagerly; software drivers such
     * as lavapipe re-lower layer.frag per blend pipeline (~167 ms each, ~1.2 s
     * for all 7). On Mesa lavapipe, build the common normal-blend variants up
     * front so the first live frame does not pay SPIR-V lowering (including
     * the filter-stage variant on Mesa 25+ to avoid stalls on scene switch). */
    if (!rc) {
        if (e->soft_spec) {
            uint32_t last = e->soft_pat == 2u ? 7u : 6u;
            for (uint32_t v = 2u; v <= last && !rc; ++v) rc = ensure_blend(e, 0, v);
        } else {
            rc = ensure_blend(e, 0, 0u);
        }
    }
    if (!rc) { cache_save(e, e->cache_path, e->cache); e->cache_dirty = false; }
    return rc;
}

static uint32_t memory_type(Engine *e, uint32_t mask, VkMemoryPropertyFlags flags) {
    for (uint32_t i = 0; i < e->memory.memoryTypeCount; ++i)
        if ((mask & (1u << i)) && (e->memory.memoryTypes[i].propertyFlags & flags) == flags) return i;
    return UINT32_MAX;
}

static void buffer_drop(Engine *e, Buffer *b) {
    if (b->host) vkUnmapMemory(e->device, b->memory);
    vkDestroyBuffer(e->device, b->buffer, NULL);
    vkFreeMemory(e->device, b->memory, NULL);
    *b = (Buffer){0};
}

/* Type zero is coherent staging. For OPAQUE_FD the Vulkan exporter and
 * importer must use identical buffer creation parameters, allocation size
 * and memory type. Both choose the first compatible device-local type.
 * PRIME instead supplies its own memory-type mask via fd properties. */
static bool pool_clear(Engine *e) {
    bool freed = false;
    for (unsigned i = 0; i < UPLOADS; ++i) {
        Upload *u = &e->uploads[i];
        if (!u->lease || u->users) continue;
        buffer_drop(e, &u->planes[0]);
        buffer_drop(e, &u->planes[1]);
        blood_dmabuf_release(u->lease);
        *u = (Upload){0};
        freed = true;
    }
    for (unsigned i = 0; i < POOLED; ++i) {
        if (!e->pool[i].buffer.buffer) continue;
        buffer_drop(e, &e->pool[i].buffer);
        e->pool[i] = (Pooled){0};
        freed = true;
    }
    return freed;
}

static VkResult alloc_memory(Engine *e, const VkMemoryAllocateInfo *info, VkDeviceMemory *out) {
    VkResult rc = vkAllocateMemory(e->device, info, NULL, out);
    if (rc && pool_clear(e)) rc = vkAllocateMemory(e->device, info, NULL, out);
    return rc;
}

enum { MEM_GPU, MEM_HOST, MEM_READBACK };

static int buffer_make(Engine *e, Buffer *b, uint64_t size, VkExternalMemoryHandleTypeFlagBits type, int fd, unsigned mode) {
    bool host = mode != MEM_GPU;
    if (!size || size > e->props.limits.maxStorageBufferRange) return FORMAT;
    VkExternalMemoryBufferCreateInfo external = { .sType = VK_STRUCTURE_TYPE_EXTERNAL_MEMORY_BUFFER_CREATE_INFO,
        .handleTypes = type };
    VkBufferCreateInfo ci = { .sType = VK_STRUCTURE_TYPE_BUFFER_CREATE_INFO, .pNext = type ? &external : NULL,
        .size = size, .usage = VK_BUFFER_USAGE_STORAGE_BUFFER_BIT };
    if (!type) ci.usage |= VK_BUFFER_USAGE_TRANSFER_SRC_BIT | VK_BUFFER_USAGE_TRANSFER_DST_BIT;
    if (vkCreateBuffer(e->device, &ci, NULL, &b->buffer) &&
        (!pool_clear(e) || vkCreateBuffer(e->device, &ci, NULL, &b->buffer))) return FAULT;
    VkMemoryRequirements req;
    vkGetBufferMemoryRequirements(e->device, b->buffer, &req);
    uint32_t mask = req.memoryTypeBits;
    if (fd >= 0 && type == VK_EXTERNAL_MEMORY_HANDLE_TYPE_DMA_BUF_BIT_EXT) {
        VkMemoryFdPropertiesKHR props = { .sType = VK_STRUCTURE_TYPE_MEMORY_FD_PROPERTIES_KHR };
        if (e->fd_props(e->device, type, fd, &props)) return FORMAT;
        mask &= props.memoryTypeBits;
    }
    VkMemoryPropertyFlags flags = !host ? VK_MEMORY_PROPERTY_DEVICE_LOCAL_BIT :
        VK_MEMORY_PROPERTY_HOST_VISIBLE_BIT | VK_MEMORY_PROPERTY_HOST_COHERENT_BIT;
    uint32_t index = memory_type(e, mask, host ? flags | VK_MEMORY_PROPERTY_HOST_CACHED_BIT : flags);
    /* Non-LLC Intel iGPUs on i915 (MTL/ARL) expose cached memory only without
     * HOST_COHERENT; prefer it for output readback over write-combining reads. */
    bool noncoherent = false;
    if (mode == MEM_READBACK && index == UINT32_MAX) {
        index = memory_type(e, mask, VK_MEMORY_PROPERTY_HOST_VISIBLE_BIT | VK_MEMORY_PROPERTY_HOST_CACHED_BIT);
        noncoherent = index != UINT32_MAX;
    }
    if (host && index == UINT32_MAX) index = memory_type(e, mask, flags);
    if (index == UINT32_MAX && type == VK_EXTERNAL_MEMORY_HANDLE_TYPE_DMA_BUF_BIT_EXT)
        index = memory_type(e, mask, 0);
    if (index == UINT32_MAX || (fd >= 0 && req.size > size)) return FORMAT;
    VkExportMemoryAllocateInfo give = { .sType = VK_STRUCTURE_TYPE_EXPORT_MEMORY_ALLOCATE_INFO,
        .handleTypes = type };
    VkImportMemoryFdInfoKHR take = { .sType = VK_STRUCTURE_TYPE_IMPORT_MEMORY_FD_INFO_KHR,
        .handleType = type, .fd = -1 };
    VkMemoryAllocateInfo alloc = { .sType = VK_STRUCTURE_TYPE_MEMORY_ALLOCATE_INFO,
        .allocationSize = req.size, .memoryTypeIndex = index };
    if (fd >= 0) {
        take.fd = fcntl(fd, F_DUPFD_CLOEXEC, 0);
        if (take.fd < 0) return FAULT;
        alloc.allocationSize = size;
        alloc.pNext = &take;
    } else if (type) {
        alloc.pNext = &give;
    }
    if (alloc_memory(e, &alloc, &b->memory)) {
        if (take.fd >= 0) close(take.fd);
        return FAULT;
    }
    b->size = alloc.allocationSize;
    b->noncoherent = noncoherent;
    if (vkBindBufferMemory(e->device, b->buffer, b->memory, 0)) return FAULT;
    if (host && vkMapMemory(e->device, b->memory, 0, VK_WHOLE_SIZE, 0, &b->host) &&
        (!pool_clear(e) || vkMapMemory(e->device, b->memory, 0, VK_WHOLE_SIZE, 0, &b->host))) return FAULT;
    return 0;
}

static int pool_take(Engine *e, Buffer *b, uint64_t size, unsigned mode) {
    for (unsigned i = 0; i < POOLED; ++i) {
        Pooled *p = &e->pool[i];
        if (p->buffer.buffer && p->req_size == size && p->mode == mode) {
            *b = p->buffer;
            *p = (Pooled){0};
            return 0;
        }
    }
    return buffer_make(e, b, size, 0, -1, mode);
}

/* pack.comp and transfer_rows overwrite every active pixel byte and shaders
 * read only active pixels, so retired software buffers can be reused without
 * zeroing. */
static void pool_put(Engine *e, Buffer *b, uint64_t size, unsigned mode) {
    if (!b->buffer) return;
    if (!b->memory || (mode != MEM_GPU && !b->host) || b->size > POOL_LIMIT) {
        buffer_drop(e, b);
        return;
    }
    Pooled *slot = NULL;
    for (;;) {
        Pooled *oldest = NULL;
        VkDeviceSize bytes = b->size;
        for (unsigned i = 0; i < POOLED; ++i) {
            Pooled *p = &e->pool[i];
            bytes += p->buffer.size;
            if (!p->buffer.buffer) slot = p;
            else if (!oldest || p->last_use < oldest->last_use) oldest = p;
        }
        if (slot && bytes <= POOL_LIMIT) break;
        if (!oldest) { buffer_drop(e, b); return; }
        buffer_drop(e, &oldest->buffer);
        *oldest = (Pooled){0};
    }
    *slot = (Pooled){ .buffer = *b, .req_size = size, .last_use = ++e->pool_clock, .mode = mode };
    *b = (Buffer){0};
}

static uint32_t fourcc(uint32_t format) {
    switch (format) {
    case BGRA: return BLOOD_DRM_AR24;
    case HALF: return BLOOD_DRM_AB4H;
    case NV12: return BLOOD_DRM_NV12;
    case P010: return BLOOD_DRM_P010;
    default: return 0;
    }
}

static bool valid_surface(Engine *e, uint32_t width, uint32_t height, uint32_t format) {
    return width && height && width <= e->limit && height <= e->limit && fourcc(format) &&
        (format < NV12 || !((width | height) & 1));
}

static bool same_file(int a, int b) {
    /* F_DUPFD_QUERY (Linux 6.10). On older kernels import each fd independently. */
    return a == b || fcntl(a, 1027, b) == 1;
}

/* Frame targets are normally reused. Keep the original Vulkan buffer alive
 * across submissions, keyed by the registry allocation, never by a recycled
 * token. Evict old entries only after all referencing fences have retired.
 * The registry's fd remains usable even when this engine drops the buffer. */
static void drop_export(Engine *e, Export *x) {
    if (!x->lease) return;
    buffer_drop(e, &x->buffer);
    blood_dmabuf_release(x->lease);
    *x = (Export){0};
}

static void remember_export(Engine *e, uint64_t token, int fd, Buffer *b) {
    const BloodDmaSurface *v = blood_dmabuf_acquire(token);
    if (!v) return;
    if (!same_file(fd, v->image.planes[0].fd)) { blood_dmabuf_release(v); return; }
    for (unsigned i = 0; i < OUTPUTS; ++i) {
        Export *x = &e->exports[i];
        if (x->lease && !x->users && x->slot == (uint32_t)(token >> 32)) {
            e->next_export = i;
            break;
        }
    }
    for (unsigned n = 0; n < OUTPUTS; ++n) {
        unsigned i = (e->next_export + n) % OUTPUTS;
        Export *x = &e->exports[i];
        if (x->users) continue;
        drop_export(e, x);
        *x = (Export){ .lease = v, .buffer = *b, .slot = token >> 32 };
        *b = (Buffer){0};
        e->next_export = (i + 1) % OUTPUTS;
        return;
    }
    blood_dmabuf_release(v);
}

static int export_surface(Engine *e, uint64_t token, uint32_t w, uint32_t h, uint32_t format, bool prime) {
    if (!valid_surface(e, w, h, format)) return FORMAT;
    if (prime ? !e->stats.dma : !e->stats.opaque) return DISABLED;
    VkExternalMemoryHandleTypeFlagBits type = prime ? VK_EXTERNAL_MEMORY_HANDLE_TYPE_DMA_BUF_BIT_EXT :
        VK_EXTERNAL_MEMORY_HANDLE_TYPE_OPAQUE_FD_BIT;
    uint32_t pixel = format == NV12 ? 1 : format == P010 ? 2 : format == BGRA ? 4 : 8;
    uint32_t pitch = (w * pixel + 255) & ~255u;
    uint32_t planes = format >= NV12 ? 2 : 1;
    uint64_t bytes = (uint64_t)pitch * (h + (planes == 2 ? h / 2 : 0));
    Buffer b = {0};
    int rc = buffer_make(e, &b, (bytes + 65535) & ~UINT64_C(65535), type, -1, MEM_GPU);
    if (!rc) {
        VkMemoryGetFdInfoKHR query = { .sType = VK_STRUCTURE_TYPE_MEMORY_GET_FD_INFO_KHR,
            .memory = b.memory, .handleType = type };
        int fd;
        VkResult fr = e->get_fd(e->device, &query, &fd);
        rc = fr == VK_ERROR_DEVICE_LOST ? (e->lost = true, DEVICE_LOST) : FAULT;
        if (!fr) {
            BloodDmaImport im = { .width = w, .height = h, .fourcc = fourcc(format), .count = planes, .sync_fd = -1 };
            for (uint32_t i = 0; i < planes; ++i)
                im.planes[i] = (BloodDmaPlane){ fd, i * pitch * h, pitch, 0, prime ? 0 : b.size };
            rc = blood_dmabuf_import_dmabuf(token, &im) ? INVALID : 0;
            if (!rc) remember_export(e, token, fd, &b);
            close(fd);
        }
    }
    /* The registry owns duplicated descriptors and therefore the payload. */
    buffer_drop(e, &b);
    return rc;
}

int32_t blood_vk_export(uint32_t id, uint32_t gen, uint64_t token, uint32_t w, uint32_t h,
                        uint32_t format, uint32_t prime) {
    Engine *e = lock_engine(id, gen);
    if (!e) return STALE;
    if (e->lost) return unlock(id, DEVICE_LOST);
    return unlock(id, export_surface(e, token, w, h, format, prime != 0));
}

static Buffer *plane(Surface *s, unsigned i) {
    return s->planes[i].buffer ? &s->planes[i] : &s->planes[0];
}

static Layout surface_layout(Surface *s) {
    const BloodDmaPlane *p = s->lease->image.planes;
    return (Layout){ p[0].stride, p[1].stride, p[0].offset, p[1].offset };
}

static Buffer *transfer_buffer(Surface *s, unsigned i) {
    unsigned index = s->planes[i].buffer ? i : 0;
    return s->staging[index].buffer ? &s->staging[index] : &s->planes[index];
}

/* Registry-created slots are already mapped. Imported memfds may be
 * unsealed: use positioned I/O so a producer truncating one cannot SIGBUS
 * the renderer. Only active pixel bytes, never padding, cross this boundary. */
static int transfer_rows(Engine *e, Surface *s) {
    if (s->output) {
        for (unsigned j = 0; j < 2 && s->planes[j].buffer; ++j) {
            Buffer *tb = s->staging[j].buffer ? &s->staging[j] : &s->planes[j];
            if (!tb->noncoherent) continue;
            VkMappedMemoryRange range = { .sType = VK_STRUCTURE_TYPE_MAPPED_MEMORY_RANGE,
                .memory = tb->memory, .offset = 0, .size = VK_WHOLE_SIZE };
            if (vkInvalidateMappedMemoryRanges(e->device, 1, &range)) return FAULT;
        }
    }
    const BloodDmaSurface *v = s->lease;
    const BloodDmaImport *im = &v->image;
    uint32_t row = im->width * (im->fourcc == BLOOD_DRM_NV12 ? 1 : im->fourcc == BLOOD_DRM_P010 ? 2 :
                                im->fourcc == BLOOD_DRM_AR24 ? 4 : 8);
    for (unsigned j = 0; j < im->count; ++j) {
        BloodDmaPlane p = im->planes[j];
        uint8_t *data = transfer_buffer(s, j)->host;
        uint32_t rows = im->height >> j;
        size_t span = row;
        /* Tightly packed planes have no row padding, so transfer them in one call. */
        if (s->key.width || p.stride == row) { span = (size_t)row * rows; rows = 1; }
        for (uint32_t y = 0; y < rows; ++y) {
            size_t off = p.offset + (size_t)y * p.stride;
            if (v->mapping) {
                if (s->output) memcpy((uint8_t *)v->mapping + off, data + off, span);
                else memcpy(data + off, v->mapping + off, span);
                continue;
            }
            for (size_t end = off + span; off < end;) {
                ssize_t n = s->output ? pwrite(p.fd, data + off, end - off, off) :
                                        pread(p.fd, data + off, end - off, off);
                if (n < 0 && errno == EINTR) continue;
                if (n <= 0) return FAULT;
                off += (size_t)n;
            }
        }
    }
    return 0;
}

static int plane_seals(const BloodDmaSurface *v, unsigned i) {
    BloodDmaPlane p = v->image.planes[i];
    return !v->mapping && !p.opaque_size && p.fd >= 0 ? fcntl(p.fd, F_GET_SEALS) : -1;
}

static bool same_still(StillKey a, StillKey b) {
    return a.width && a.width == b.width && a.height == b.height && a.dev == b.dev && a.ino == b.ino;
}

static void drop_still(Engine *e, Still *c) {
    if (!c->key.width) return;
    buffer_drop(e, &c->buffer);
    close(c->fd);
    *c = (Still){0};
}

/* Publish only after queue submission. The frame keeps its own staging
 * buffer until its fence retires. Pin the inode even between leases. */
static void remember_still(Engine *e, Surface *s) {
    if (s->planes[0].size > STILL_LIMIT) return;
    Still *slot = NULL;
    for (;;) {
        Still *oldest = NULL;
        VkDeviceSize bytes = s->planes[0].size;
        for (unsigned i = 0; i < STILLS; ++i) {
            Still *c = &e->stills[i];
            bytes += c->buffer.size;
            if (!c->key.width) slot = c;
            else if (!c->users && (!oldest || c->last_use < oldest->last_use)) oldest = c;
        }
        if (slot && bytes <= STILL_LIMIT) break;
        if (!oldest) return;
        drop_still(e, oldest);
    }
    int fd = fcntl(s->lease->image.planes[0].fd, F_DUPFD_CLOEXEC, 0);
    if (fd < 0) return;
    *slot = (Still){ .key = s->key, .buffer = s->planes[0], .fd = fd, .users = 1 };
    s->cached = slot;
}

static void drop_upload(Engine *e, Upload *u, bool recycle) {
    if (!u->lease) return;
    bool discrete = e->props.deviceType == VK_PHYSICAL_DEVICE_TYPE_DISCRETE_GPU;
    for (unsigned j = 0; j < 2; ++j) {
        if (recycle) pool_put(e, &u->planes[j], u->sizes[j], discrete ? MEM_GPU : MEM_HOST);
        else buffer_drop(e, &u->planes[j]);
    }
    blood_dmabuf_release(u->lease);
    *u = (Upload){0};
}

static void remember_upload(Engine *e, Surface *s) {
    VkDeviceSize need = s->planes[0].size + s->planes[1].size;
    if (!need || need > UPLOAD_LIMIT) return;
    Upload *slot = NULL;
    for (;;) {
        Upload *oldest = NULL;
        VkDeviceSize bytes = need;
        for (unsigned i = 0; i < UPLOADS; ++i) {
            Upload *u = &e->uploads[i];
            if (!u->lease) { slot = u; continue; }
            if (!u->users && u->stale) { drop_upload(e, u, true); slot = u; continue; }
            bytes += u->planes[0].size + u->planes[1].size;
            if (!u->users && (!oldest || u->last_use < oldest->last_use)) oldest = u;
        }
        if (slot && bytes <= UPLOAD_LIMIT) break;
        if (!oldest) return;
        drop_upload(e, oldest, true);
    }
    const BloodDmaSurface *pin = blood_dmabuf_acquire(s->token);
    if (pin != s->lease) {
        if (pin) blood_dmabuf_release(pin);
        return;
    }
    *slot = (Upload){
        .token = s->token,
        .lease = pin,
        .planes = { s->planes[0], s->planes[1] },
        .sizes = { s->lease->sizes[0], s->lease->sizes[1] },
        .users = 1,
    };
    s->uploaded = slot;
}

static int acquire(Engine *e, Frame *f, uint64_t token, uint32_t w, uint32_t h, uint32_t format,
                   bool output, Surface **out) {
    if (!valid_surface(e, w, h, format)) return FORMAT;
    const BloodDmaSurface *v = blood_dmabuf_acquire(token);
    if (!v) return FAULT;
    const BloodDmaImport *im = &v->image;
    if (im->width != w || im->height != h || im->fourcc != fourcc(format) ||
        im->count != (format >= NV12 ? 2u : 1u)) {
        blood_dmabuf_release(v);
        return FORMAT;
    }
    int seals = plane_seals(v, 0);
    const int required = F_SEAL_WRITE | F_SEAL_SHRINK | F_SEAL_GROW;
    BloodDmaPlane first = im->planes[0];
    StillKey key = {0};
    struct stat st;
    if (!output && im->count == 1 && im->fourcc == BLOOD_DRM_AR24 && seals >= 0 && (seals & required) == required &&
        !first.modifier && !first.offset && first.stride == 4 * w && v->sizes[0] == (uint64_t)first.stride * h &&
        !fstat(first.fd, &st) && S_ISREG(st.st_mode) && (uint64_t)st.st_size == v->sizes[0])
        key = (StillKey){ st.st_dev, st.st_ino, w, h };
    /* Different tokens in one frame can share the same pending upload. */
    for (unsigned i = 0; i < f->count; ++i) {
        if (f->surfaces[i].lease != v && !same_still(key, f->surfaces[i].key)) continue;
        blood_dmabuf_release(v);
        if (output || f->surfaces[i].output) return INVALID;
        *out = &f->surfaces[i];
        return 0;
    }
    if (f->count >= f->surfaces_cap) {
        blood_dmabuf_release(v);
        return FAULT;
    }
    Surface *s = &f->surfaces[f->count++];
    s->output = output;
    s->lease = v;
    for (unsigned i = 0; i < OUTPUTS; ++i) {
        Export *x = &e->exports[i];
        if (!x->lease) continue;
        if (x->lease != v) {
            const BloodDmaImport *xi = &x->lease->image;
            bool match = xi->fourcc == im->fourcc && xi->width == im->width &&
                         xi->height == im->height && xi->count == im->count && im->count > 0;
            for (uint32_t j = 0; match && j < im->count; ++j) {
                const BloodDmaPlane *xp = &xi->planes[j], *vp = &im->planes[j];
                match = vp->opaque_size && xp->opaque_size == vp->opaque_size &&
                        x->lease->sizes[j] == v->sizes[j] && xp->offset == vp->offset &&
                        xp->stride == vp->stride && xp->modifier == vp->modifier &&
                        same_file(xp->fd, vp->fd);
            }
            if (!match) continue;
        }
        ++x->users;
        s->owned = x;
        s->planes[0] = x->buffer;
        *out = s;
        return 0;
    }
    s->key = key;
    if (key.width) {
        for (unsigned i = 0; i < STILLS; ++i) {
            Still *c = &e->stills[i];
            if (!same_still(key, c->key)) continue;
            ++c->users;
            s->cached = c;
            s->planes[0] = c->buffer;
            s->software = true;
            *out = s;
            return 0;
        }
    }
    s->token = token;
    if (output) {
        for (unsigned i = 0; i < UPLOADS; ++i) {
            Upload *u = &e->uploads[i];
            if (u->lease && (u->lease == v || (u->token >> 32) == (token >> 32))) {
                u->stale = true;
                if (!u->users) drop_upload(e, u, true);
            }
        }
    } else if (!key.width && !v->mapping) {
        const int size_seals = F_SEAL_SHRINK | F_SEAL_GROW;
        bool sealed = seals >= 0 && (seals & size_seals) == size_seals;
        for (unsigned i = 1; sealed && i < im->count; ++i) {
            if (same_file(im->planes[0].fd, im->planes[i].fd)) continue;
            int ps = plane_seals(v, i);
            sealed = ps >= 0 && (ps & size_seals) == size_seals;
        }
        if (sealed) {
            for (unsigned i = 0; i < UPLOADS; ++i) {
                Upload *u = &e->uploads[i];
                if (!u->lease) continue;
                if (u->lease == v && u->token == token && !u->stale) {
                    ++u->users;
                    s->uploaded = u;
                    s->planes[0] = u->planes[0];
                    s->planes[1] = u->planes[1];
                    s->software = true;
                    *out = s;
                    return 0;
                }
                if ((u->token >> 32) == (token >> 32) && (u->token != token || u->lease != v)) {
                    u->stale = true;
                    if (!u->users) drop_upload(e, u, true);
                }
            }
            s->cache_upload = true;
        }
    }
    for (unsigned i = 0; i < im->count; ++i) {
        const BloodDmaPlane p = im->planes[i];
        /* Only linear, explicit-pitch buffers have a byte-addressable layout. */
        if (p.modifier) return FORMAT;
        if (i && (v->mapping || same_file(im->planes[0].fd, p.fd))) {
            if (v->sizes[i] != v->sizes[0] || p.opaque_size != im->planes[0].opaque_size) return FORMAT;
            continue;
        }
        bool memfd = v->mapping || (i ? plane_seals(v, i) : seals) >= 0;
        if (i && memfd != s->software) return FORMAT;
        s->software = memfd;
        int rc;
        if (memfd) {
            bool discrete = e->props.deviceType == VK_PHYSICAL_DEVICE_TYPE_DISCRETE_GPU;
            unsigned host_mode = output ? MEM_READBACK : MEM_HOST;
            rc = pool_take(e, &s->planes[i], v->sizes[i], discrete ? MEM_GPU : host_mode);
            if (!rc && discrete) rc = pool_take(e, &s->staging[i], v->sizes[i], host_mode);
        } else {
            if (p.opaque_size ? !e->stats.opaque : !e->stats.dma) return FORMAT;
            rc = buffer_make(e, &s->planes[i], v->sizes[i], p.opaque_size ?
                VK_EXTERNAL_MEMORY_HANDLE_TYPE_OPAQUE_FD_BIT : VK_EXTERNAL_MEMORY_HANDLE_TYPE_DMA_BUF_BIT_EXT, p.fd, MEM_GPU);
        }
        if (rc) return rc;
    }
    *out = s;
    return s->software && !output ? transfer_rows(e, s) : 0;
}

static int release_surfaces(Engine *e, Frame *f, bool publish) {
    int rc = 0;
    for (unsigned i = 0; i < f->count; ++i) {
        Surface *s = &f->surfaces[i];
        bool copy_ok = true;
        if (publish && s->output && s->software && transfer_rows(e, s)) { rc = FAULT; copy_ok = false; }
        if (s->owned) --s->owned->users;
        else if (s->cached) {
            --s->cached->users;
            if (s->staging[0].buffer) {
                if (publish) pool_put(e, &s->staging[0], s->lease->sizes[0], MEM_HOST);
                else buffer_drop(e, &s->staging[0]);
            }
        } else if (s->uploaded) {
            Upload *u = s->uploaded;
            --u->users;
            for (unsigned j = 0; j < 2; ++j) {
                if (!s->staging[j].buffer) continue;
                if (publish) pool_put(e, &s->staging[j], s->lease->sizes[j], MEM_HOST);
                else buffer_drop(e, &s->staging[j]);
            }
            if (!u->users && (u->stale || !publish)) drop_upload(e, u, publish);
        } else if (publish && copy_ok && s->software) {
            bool discrete = e->props.deviceType == VK_PHYSICAL_DEVICE_TYPE_DISCRETE_GPU;
            unsigned host_mode = s->output ? MEM_READBACK : MEM_HOST;
            for (unsigned j = 0; j < 2; ++j) {
                uint64_t sz = s->lease->sizes[j];
                pool_put(e, &s->planes[j], sz, discrete ? MEM_GPU : host_mode);
                pool_put(e, &s->staging[j], sz, host_mode);
            }
        } else for (unsigned j = 0; j < 2; ++j) {
            buffer_drop(e, &s->planes[j]);
            buffer_drop(e, &s->staging[j]);
        }
        blood_dmabuf_release(s->lease);
        *s = (Surface){0};
    }
    f->count = 0;
    return rc;
}

/* Keep random byte writes in device-local memory. Cross PCIe once per
 * backing buffer with a bulk transfer, in the same command buffer. */
static void staging_copy(Frame *f, Surface *s, unsigned j) {
    Buffer *gpu = &s->planes[j], *host = &s->staging[j];
    VkBufferMemoryBarrier b = { .sType = VK_STRUCTURE_TYPE_BUFFER_MEMORY_BARRIER,
        .srcQueueFamilyIndex = VK_QUEUE_FAMILY_IGNORED, .dstQueueFamilyIndex = VK_QUEUE_FAMILY_IGNORED,
        .buffer = gpu->buffer, .size = VK_WHOLE_SIZE };
    VkBufferCopy copy = { .size = s->lease->sizes[j] };
    if (!s->output) {
        if (!host->buffer) return; /* Submission makes coherent host writes visible. */
        vkCmdCopyBuffer(f->cmd, host->buffer, gpu->buffer, 1, &copy);
        b.srcAccessMask = VK_ACCESS_TRANSFER_WRITE_BIT;
        b.dstAccessMask = VK_ACCESS_SHADER_READ_BIT;
        vkCmdPipelineBarrier(f->cmd, VK_PIPELINE_STAGE_TRANSFER_BIT, VK_PIPELINE_STAGE_FRAGMENT_SHADER_BIT,
                             0, 0, NULL, 1, &b, 0, NULL);
        return;
    }
    VkPipelineStageFlags stage = VK_PIPELINE_STAGE_COMPUTE_SHADER_BIT;
    b.srcAccessMask = VK_ACCESS_SHADER_WRITE_BIT;
    if (host->buffer) {
        b.dstAccessMask = VK_ACCESS_TRANSFER_READ_BIT;
        vkCmdPipelineBarrier(f->cmd, stage, VK_PIPELINE_STAGE_TRANSFER_BIT, 0, 0, NULL, 1, &b, 0, NULL);
        vkCmdCopyBuffer(f->cmd, gpu->buffer, host->buffer, 1, &copy);
        b.buffer = host->buffer;
        b.srcAccessMask = VK_ACCESS_TRANSFER_WRITE_BIT;
        stage = VK_PIPELINE_STAGE_TRANSFER_BIT;
    }
    b.dstAccessMask = VK_ACCESS_HOST_READ_BIT;
    vkCmdPipelineBarrier(f->cmd, stage, VK_PIPELINE_STAGE_HOST_BIT, 0, 0, NULL, 1, &b, 0, NULL);
}

/* Registry acquisition waits on the producer's sync_file. Acquire external
 * ownership before shader use, release it before signaling the frame fence. */
static void ownership(Engine *e, Frame *f, bool release) {
    for (unsigned i = 0; i < f->count; ++i) {
        Surface *s = &f->surfaces[i];
        for (unsigned j = 0; j < 2 && s->planes[j].buffer; ++j) {
            if (s->software) {
                if (s->output == release) staging_copy(f, s, j);
                continue;
            }
            uint32_t foreign = e->foreign && !s->lease->image.planes[j].opaque_size ?
                VK_QUEUE_FAMILY_FOREIGN_EXT : VK_QUEUE_FAMILY_EXTERNAL;
            VkAccessFlags access = s->output ? VK_ACCESS_SHADER_WRITE_BIT : VK_ACCESS_SHADER_READ_BIT;
            VkPipelineStageFlags stage = s->output ? VK_PIPELINE_STAGE_COMPUTE_SHADER_BIT :
                VK_PIPELINE_STAGE_FRAGMENT_SHADER_BIT;
            VkBufferMemoryBarrier b = { .sType = VK_STRUCTURE_TYPE_BUFFER_MEMORY_BARRIER,
                .srcAccessMask = release ? access : 0, .dstAccessMask = release ? 0 : access,
                .srcQueueFamilyIndex = release ? e->family : foreign, .dstQueueFamilyIndex = release ? foreign : e->family,
                .buffer = s->planes[j].buffer, .size = VK_WHOLE_SIZE };
            vkCmdPipelineBarrier(f->cmd, release ? stage : VK_PIPELINE_STAGE_TOP_OF_PIPE_BIT,
                release ? VK_PIPELINE_STAGE_BOTTOM_OF_PIPE_BIT : stage, 0, 0, NULL, 1, &b, 0, NULL);
        }
    }
}

static void drop_canvas(Engine *e, Canvas *f) {
    vkDestroyImageView(e->device, f->view, NULL);
    vkDestroyImage(e->device, f->canvas, NULL);
    vkFreeMemory(e->device, f->memory, NULL);
    f->view = VK_NULL_HANDLE;
    f->canvas = VK_NULL_HANDLE;
    f->memory = VK_NULL_HANDLE;
    f->width = f->height = 0;
}

static int resize_canvas_fmt(Engine *e, Canvas *f, uint32_t w, uint32_t h, VkFormat fmt, VkImageUsageFlags usage) {
    if (w == f->width && h == f->height) return 0;
    drop_canvas(e, f);
    VkImageCreateInfo ci = { .sType = VK_STRUCTURE_TYPE_IMAGE_CREATE_INFO, .imageType = VK_IMAGE_TYPE_2D,
        .format = fmt, .extent = { w, h, 1 }, .mipLevels = 1, .arrayLayers = 1,
        .samples = VK_SAMPLE_COUNT_1_BIT, .tiling = VK_IMAGE_TILING_OPTIMAL,
        .usage = usage };
    if (vkCreateImage(e->device, &ci, NULL, &f->canvas) &&
        (!pool_clear(e) || vkCreateImage(e->device, &ci, NULL, &f->canvas))) return FAULT;
    VkMemoryRequirements req;
    vkGetImageMemoryRequirements(e->device, f->canvas, &req);
    uint32_t index = memory_type(e, req.memoryTypeBits, VK_MEMORY_PROPERTY_DEVICE_LOCAL_BIT);
    if (index == UINT32_MAX) return FAULT;
    VkMemoryAllocateInfo alloc = { .sType = VK_STRUCTURE_TYPE_MEMORY_ALLOCATE_INFO,
        .memoryTypeIndex = index, .allocationSize = req.size };
    if (alloc_memory(e, &alloc, &f->memory) ||
        vkBindImageMemory(e->device, f->canvas, f->memory, 0)) return FAULT;
    VkImageViewCreateInfo view = { .sType = VK_STRUCTURE_TYPE_IMAGE_VIEW_CREATE_INFO, .image = f->canvas,
        .viewType = VK_IMAGE_VIEW_TYPE_2D, .format = ci.format,
        .subresourceRange = { VK_IMAGE_ASPECT_COLOR_BIT, 0, 1, 0, 1 } };
    if (vkCreateImageView(e->device, &view, NULL, &f->view)) return FAULT;
    f->width = w;
    f->height = h;
    return 0;
}

static int resize_canvas(Engine *e, Canvas *f, uint32_t w, uint32_t h) {
    return resize_canvas_fmt(e, f, w, h, VK_FORMAT_R16G16B16A16_SFLOAT,
        VK_IMAGE_USAGE_COLOR_ATTACHMENT_BIT | VK_IMAGE_USAGE_SAMPLED_BIT |
        VK_IMAGE_USAGE_TRANSFER_SRC_BIT | VK_IMAGE_USAGE_TRANSFER_DST_BIT);
}

static int resize_delay(Engine *e, Canvas *f, uint32_t w, uint32_t h) {
    return resize_canvas_fmt(e, f, w, h, VK_FORMAT_B8G8R8A8_UNORM,
        VK_IMAGE_USAGE_TRANSFER_SRC_BIT | VK_IMAGE_USAGE_TRANSFER_DST_BIT | VK_IMAGE_USAGE_SAMPLED_BIT);
}

static void image_barrier(Frame *f, VkImage img, VkImageLayout old_layout, VkImageLayout new_layout,
                          VkAccessFlags src_access, VkAccessFlags dst_access,
                          VkPipelineStageFlags src_stage, VkPipelineStageFlags dst_stage) {
    VkImageMemoryBarrier b = { .sType = VK_STRUCTURE_TYPE_IMAGE_MEMORY_BARRIER,
        .srcAccessMask = src_access, .dstAccessMask = dst_access,
        .oldLayout = old_layout, .newLayout = new_layout,
        .srcQueueFamilyIndex = VK_QUEUE_FAMILY_IGNORED, .dstQueueFamilyIndex = VK_QUEUE_FAMILY_IGNORED,
        .image = img, .subresourceRange = { VK_IMAGE_ASPECT_COLOR_BIT, 0, 1, 0, 1 } };
    vkCmdPipelineBarrier(f->cmd, src_stage, dst_stage, 0, 0, NULL, 0, NULL, 1, &b);
}

static void delay_blit(Frame *f, VkImage src, VkImageLayout src_before, VkImageLayout src_after,
                       VkAccessFlags src_in_access, VkPipelineStageFlags src_in_stage,
                       VkAccessFlags src_out_access, VkPipelineStageFlags src_out_stage,
                       VkImage dst, VkImageLayout dst_before, VkImageLayout dst_after,
                       VkAccessFlags dst_out_access, VkPipelineStageFlags dst_out_stage,
                       uint32_t sw, uint32_t sh, uint32_t dw, uint32_t dh) {
    if (src_before != VK_IMAGE_LAYOUT_TRANSFER_SRC_OPTIMAL) {
        image_barrier(f, src, src_before, VK_IMAGE_LAYOUT_TRANSFER_SRC_OPTIMAL,
                      src_in_access, VK_ACCESS_TRANSFER_READ_BIT, src_in_stage, VK_PIPELINE_STAGE_TRANSFER_BIT);
    }
    /* Match begin_canvas: wait for prior fragment reads or color writes before overwriting dst. */
    image_barrier(f, dst, dst_before, VK_IMAGE_LAYOUT_TRANSFER_DST_OPTIMAL,
                  dst_before == VK_IMAGE_LAYOUT_TRANSFER_SRC_OPTIMAL ? VK_ACCESS_TRANSFER_READ_BIT : 0,
                  VK_ACCESS_TRANSFER_WRITE_BIT,
                  VK_PIPELINE_STAGE_FRAGMENT_SHADER_BIT | VK_PIPELINE_STAGE_COLOR_ATTACHMENT_OUTPUT_BIT |
                  VK_PIPELINE_STAGE_TRANSFER_BIT,
                  VK_PIPELINE_STAGE_TRANSFER_BIT);
    VkImageBlit region = {
        .srcSubresource = { VK_IMAGE_ASPECT_COLOR_BIT, 0, 0, 1 },
        .srcOffsets = { {0, 0, 0}, {(int32_t)sw, (int32_t)sh, 1} },
        .dstSubresource = { VK_IMAGE_ASPECT_COLOR_BIT, 0, 0, 1 },
        .dstOffsets = { {0, 0, 0}, {(int32_t)dw, (int32_t)dh, 1} },
    };
    VkFilter flt = (sw == dw && sh == dh) ? VK_FILTER_NEAREST : VK_FILTER_LINEAR;
    vkCmdBlitImage(f->cmd, src, VK_IMAGE_LAYOUT_TRANSFER_SRC_OPTIMAL,
                   dst, VK_IMAGE_LAYOUT_TRANSFER_DST_OPTIMAL, 1, &region, flt);
    if (src_after != VK_IMAGE_LAYOUT_TRANSFER_SRC_OPTIMAL) {
        image_barrier(f, src, VK_IMAGE_LAYOUT_TRANSFER_SRC_OPTIMAL, src_after,
                      VK_ACCESS_TRANSFER_READ_BIT, src_out_access, VK_PIPELINE_STAGE_TRANSFER_BIT, src_out_stage);
    }
    image_barrier(f, dst, VK_IMAGE_LAYOUT_TRANSFER_DST_OPTIMAL, dst_after,
                  VK_ACCESS_TRANSFER_WRITE_BIT, dst_out_access, VK_PIPELINE_STAGE_TRANSFER_BIT, dst_out_stage);
}

static void free_pages(Engine *e, DrawPage **head) {
    while (*head) {
        DrawPage *p = *head;
        *head = p->next;
        vkDestroyDescriptorPool(e->device, p->pool, NULL);
        buffer_drop(e, &p->effects);
        free(p);
    }
}

static int open_page(Engine *e, Frame *f, DrawPage **link) {
    if (!*link) {
        VkDescriptorPoolSize sizes[] = {
            { VK_DESCRIPTOR_TYPE_STORAGE_BUFFER, PAGE_DRAWS * 3 + OUTPUTS * 2 },
            { VK_DESCRIPTOR_TYPE_COMBINED_IMAGE_SAMPLER, PAGE_DRAWS * 2 + OUTPUTS }
        };
        VkDescriptorPoolCreateInfo info = { .sType = VK_STRUCTURE_TYPE_DESCRIPTOR_POOL_CREATE_INFO,
            .maxSets = PAGE_DRAWS + OUTPUTS, .poolSizeCount = 2, .pPoolSizes = sizes };
        *link = calloc(1, sizeof(DrawPage));
        if (!*link) return FAULT;
        if (buffer_make(e, &(*link)->effects, PAGE_DRAWS * sizeof(LayerEffects), 0, -1, MEM_HOST) ||
            (vkCreateDescriptorPool(e->device, &info, NULL, &(*link)->pool) &&
             (!pool_clear(e) || vkCreateDescriptorPool(e->device, &info, NULL, &(*link)->pool)))) {
            free_pages(e, link);
            return FAULT;
        }
    } else if (vkResetDescriptorPool(e->device, (*link)->pool, 0)) return FAULT;
    f->page = *link;
    f->page->used = 0;
    return 0;
}

static int init_frames(Engine *e) {
    if (resize_canvas(e, &e->blank, 1, 1)) return FAULT;
    VkCommandPoolCreateInfo commands = { .sType = VK_STRUCTURE_TYPE_COMMAND_POOL_CREATE_INFO,
        .flags = VK_COMMAND_POOL_CREATE_RESET_COMMAND_BUFFER_BIT, .queueFamilyIndex = e->family };
    if (vkCreateCommandPool(e->device, &commands, NULL, &e->commands)) return FAULT;
    VkSamplerCreateInfo sampler = { .sType = VK_STRUCTURE_TYPE_SAMPLER_CREATE_INFO };
    if (vkCreateSampler(e->device, &sampler, NULL, &e->sampler)) return FAULT;
    if (buffer_make(e, &e->dummy, 4, 0, -1, MEM_HOST)) return FAULT;
    memset(e->dummy.host, 0, 4);
    VkCommandBufferAllocateInfo cmd = { .sType = VK_STRUCTURE_TYPE_COMMAND_BUFFER_ALLOCATE_INFO,
        .commandPool = e->commands, .commandBufferCount = 1, .level = VK_COMMAND_BUFFER_LEVEL_PRIMARY };
    VkFenceCreateInfo fence = { .sType = VK_STRUCTURE_TYPE_FENCE_CREATE_INFO };
    VkQueryPoolCreateInfo queries = { .sType = VK_STRUCTURE_TYPE_QUERY_POOL_CREATE_INFO,
        .queryType = VK_QUERY_TYPE_TIMESTAMP, .queryCount = 2 };
    for (unsigned i = 0; i < e->depth; ++i) {
        Frame *f = &e->frames[i];
        if (open_page(e, f, &f->pages) ||
            vkAllocateCommandBuffers(e->device, &cmd, &f->cmd) ||
            vkCreateFence(e->device, &fence, NULL, &f->fence) ||
            (e->bits && vkCreateQueryPool(e->device, &queries, NULL, &f->queries))) return FAULT;
    }
    return 0;
}

static int bind_set(Engine *e, Frame *f, Surface *s, unsigned pack, Canvas *input, Canvas *base) {
    VkDescriptorSetAllocateInfo alloc = { .sType = VK_STRUCTURE_TYPE_DESCRIPTOR_SET_ALLOCATE_INFO,
        .descriptorPool = f->page->pool, .descriptorSetCount = 1, .pSetLayouts = &e->sets[pack] };
    VkDescriptorSet set;
    if (vkAllocateDescriptorSets(e->device, &alloc, &set)) return FAULT;
    VkDescriptorBufferInfo buffers[3];
    VkWriteDescriptorSet writes[5];
    VkDescriptorImageInfo images[2] = {
        { e->sampler, input->view, VK_IMAGE_LAYOUT_SHADER_READ_ONLY_OPTIMAL },
        { e->sampler, base->view, VK_IMAGE_LAYOUT_SHADER_READ_ONLY_OPTIMAL },
    };
    for (unsigned i = 0; i < (pack ? 1u : 2u); ++i) {
        unsigned slot = pack ? 0 : i + 3;
        writes[slot] = (VkWriteDescriptorSet){ .sType = VK_STRUCTURE_TYPE_WRITE_DESCRIPTOR_SET, .dstSet = set,
            .dstBinding = slot, .descriptorCount = 1, .descriptorType = VK_DESCRIPTOR_TYPE_COMBINED_IMAGE_SAMPLER,
            .pImageInfo = &images[i] };
    }
    for (unsigned i = 0; i < 3 - pack; ++i) {
        Buffer *b = i == 2 ? &f->page->effects : s ? plane(s, i) : &e->dummy;
        buffers[i] = (VkDescriptorBufferInfo){ b->buffer, 0, VK_WHOLE_SIZE };
        writes[i + pack] = (VkWriteDescriptorSet){ .sType = VK_STRUCTURE_TYPE_WRITE_DESCRIPTOR_SET, .dstSet = set,
            .dstBinding = i + pack, .descriptorCount = 1, .descriptorType = VK_DESCRIPTOR_TYPE_STORAGE_BUFFER,
            .pBufferInfo = &buffers[i] };
    }
    vkUpdateDescriptorSets(e->device, pack ? 3 : 5, writes, 0, NULL);
    vkCmdBindDescriptorSets(f->cmd, pack ? VK_PIPELINE_BIND_POINT_COMPUTE : VK_PIPELINE_BIND_POINT_GRAPHICS,
                            e->layouts[pack], 0, 1, &set, 0, NULL);
    return 0;
}

/* Discard on every new use, after any sampler on this queue has finished.
 * The sole LOAD is for the main canvas suspended between ordered layers. */
static void begin_canvas(Frame *f, Canvas *target, uint32_t w, uint32_t h, const float *bg, bool load) {
    VkImageMemoryBarrier b = { .sType = VK_STRUCTURE_TYPE_IMAGE_MEMORY_BARRIER,
        .srcAccessMask = load ? VK_ACCESS_COLOR_ATTACHMENT_WRITE_BIT : 0,
        .dstAccessMask = VK_ACCESS_COLOR_ATTACHMENT_READ_BIT | VK_ACCESS_COLOR_ATTACHMENT_WRITE_BIT,
        .oldLayout = load ? VK_IMAGE_LAYOUT_COLOR_ATTACHMENT_OPTIMAL : VK_IMAGE_LAYOUT_UNDEFINED,
        .newLayout = VK_IMAGE_LAYOUT_COLOR_ATTACHMENT_OPTIMAL,
        .srcQueueFamilyIndex = VK_QUEUE_FAMILY_IGNORED, .dstQueueFamilyIndex = VK_QUEUE_FAMILY_IGNORED,
        .image = target->canvas, .subresourceRange = { VK_IMAGE_ASPECT_COLOR_BIT, 0, 1, 0, 1 } };
    vkCmdPipelineBarrier(f->cmd, VK_PIPELINE_STAGE_FRAGMENT_SHADER_BIT | VK_PIPELINE_STAGE_COLOR_ATTACHMENT_OUTPUT_BIT,
        VK_PIPELINE_STAGE_COLOR_ATTACHMENT_OUTPUT_BIT, 0, 0, NULL, 0, NULL, 1, &b);
    VkRenderingAttachmentInfo att = { .sType = VK_STRUCTURE_TYPE_RENDERING_ATTACHMENT_INFO,
        .imageView = target->view, .imageLayout = VK_IMAGE_LAYOUT_COLOR_ATTACHMENT_OPTIMAL,
        .loadOp = load ? VK_ATTACHMENT_LOAD_OP_LOAD : VK_ATTACHMENT_LOAD_OP_CLEAR,
        .storeOp = VK_ATTACHMENT_STORE_OP_STORE };
    if (bg) memcpy(att.clearValue.color.float32, bg, 4 * sizeof(float));
    VkRenderingInfo info = { .sType = VK_STRUCTURE_TYPE_RENDERING_INFO, .layerCount = 1,
        .renderArea = { {0, 0}, {w, h} }, .colorAttachmentCount = 1, .pColorAttachments = &att };
    VkViewport vp = { 0, 0, w, h, 0, 1 };
    vkCmdBeginRendering(f->cmd, &info);
    vkCmdSetViewport(f->cmd, 0, 1, &vp);
    vkCmdSetScissor(f->cmd, 0, 1, &info.renderArea);
}

static void end_canvas(Frame *f, Canvas *target, VkPipelineStageFlags reader) {
    vkCmdEndRendering(f->cmd);
    VkImageMemoryBarrier b = { .sType = VK_STRUCTURE_TYPE_IMAGE_MEMORY_BARRIER,
        .srcAccessMask = VK_ACCESS_COLOR_ATTACHMENT_WRITE_BIT, .dstAccessMask = VK_ACCESS_SHADER_READ_BIT,
        .oldLayout = VK_IMAGE_LAYOUT_COLOR_ATTACHMENT_OPTIMAL, .newLayout = VK_IMAGE_LAYOUT_SHADER_READ_ONLY_OPTIMAL,
        .srcQueueFamilyIndex = VK_QUEUE_FAMILY_IGNORED, .dstQueueFamilyIndex = VK_QUEUE_FAMILY_IGNORED,
        .image = target->canvas, .subresourceRange = { VK_IMAGE_ASPECT_COLOR_BIT, 0, 1, 0, 1 } };
    vkCmdPipelineBarrier(f->cmd, VK_PIPELINE_STAGE_COLOR_ATTACHMENT_OUTPUT_BIT, reader,
        0, 0, NULL, 0, NULL, 1, &b);
}

static int draw(Engine *e, Frame *f, Draw *d, const LayerEffects *fx, unsigned blend,
                Surface *src, Canvas *input, Canvas *base) {
    if (f->page->used == PAGE_DRAWS && open_page(e, f, &f->page->next)) return FAULT;
    d->fx_index = f->page->used++;
    d->flags = fx->flags;
    if (d->flags & (63u | 128u | 512u | 1024u | 2048u | 4096u))
        ((LayerEffects *)f->page->effects.host)[d->fx_index] = *fx;
    if (bind_set(e, f, src, 0, input, base)) return FAULT;
    uint32_t variant = ((d->flags & 4096u) == 0u && ((d->flags >> 14u) & 7u) != 0u) ? 1u : 0u;
    if (e->soft_spec && !variant) {
        if (d->flags & 4096u) variant = 7u;
        else if ((d->flags & 3839u) == 0u && d->radius <= 0.0f) {
            if (d->kind <= 2u) variant = 2u + d->kind;
            else if (d->kind == 5u) variant = 5u;
        } else if (d->kind != 5u || (d->flags & 1024u)) variant = 6u;
    }
    if (ensure_blend(e, blend, variant)) return FAULT;
    vkCmdBindPipeline(f->cmd, VK_PIPELINE_BIND_POINT_GRAPHICS, e->blends[variant][blend]);
    vkCmdPushConstants(f->cmd, e->layouts[0], DRAW_STAGES, 0, sizeof(*d), d);
    vkCmdDraw(f->cmd, 4, 1, 0, 0);
    return 0;
}

static int compose(Engine *e, Frame *f, const Header *h, const Layer *layers, size_t count,
                   Surface **sources, Surface **masks, const CanvasPass *stages, size_t stage_count,
                   Surface **aux_sources) {
    float sx = (float)h->width / h->logical_w, sy = (float)h->height / h->logical_h;
    size_t next = 0;
    bool active = false, load = false;
    if (!e->blank_ready) {
        /* Valid unused bindings for non-filtered draws. */
        begin_canvas(f, &e->blank, 1, 1, NULL, false);
        end_canvas(f, &e->blank, VK_PIPELINE_STAGE_FRAGMENT_SHADER_BIT);
        if (e->soft_spec) {
            /* JIT the eager normal-blend variants during the initial warm-up
             * submit (into f->main before its CLEAR) rather than on frame 0. */
            static const uint32_t kinds[5] = { 1u, 2u, 5u, 0u, 0u };
            static const uint32_t flags[5] = { 0u, 0u, 0u, 4u, 4096u };
            unsigned nw = e->soft_pat == 2u ? 5u : 4u;
            begin_canvas(f, &f->main, 1, 1, NULL, false);
            for (unsigned k = 0; k < nw; ++k) {
                uint32_t dim = kinds[k] == 2u ? 2u : 1u;
                Draw w = { .dst = { 0, 0, 1, 1 }, .crop = { 0, 0, 1, 1 }, .canvas = { 1, 1 },
                    .kind = kinds[k], .width = dim, .height = dim };
                LayerEffects fx = { .flags = flags[k] };
                if (flags[k] == 4096u) {
                    fx.stage[0][0] = 13.0f;
                    fx.stage[0][1] = 1.0f;
                    fx.stage[0][2] = 1.0f;
                }
                int rc = draw(e, f, &w, &fx, 0, NULL, &e->blank, &e->blank);
                if (rc) return rc;
            }
            vkCmdEndRendering(f->cmd);
        }
    }
    for (size_t i = 0; i < count; ++i) {
        const Layer *l = &layers[i];
        Draw d = { .dst = { l->dst[0] * sx, l->dst[1] * sy, l->dst[2] * sx, l->dst[3] * sy },
            .canvas = { h->width, h->height }, .radius = l->radius * (sx < sy ? sx : sy),
            .opacity = l->opacity, .rotation = l->rotation, .kind = l->kind, .matrix = l->matrix, .range = l->range,
            .lo = (uint32_t)l->frame, .hi = l->frame >> 32, .seed = l->seed, .width = l->width, .height = l->height };
        memcpy(d.crop, l->crop, sizeof(d.crop));
        memcpy(d.solid, l->solid, sizeof(d.solid));
        if (sources[i]) d.layout = surface_layout(sources[i]);
        Canvas *input = &e->blank;
        while (next < stage_count && stages[next].layer == i) {
            if (active) {
                vkCmdEndRendering(f->cmd);
                active = false;
                load = true;
            }
            size_t stage_idx = next;
            const CanvasPass *p = &stages[next++];
            if (p->target >= 3 || p->base >= 3) return INVALID;
            Canvas *target = &e->filters[p->target];
            if (p->width > target->width || p->height > target->height) return INVALID;
            bool decode_mask = input != &e->blank && p->op[0][0] == 21.0f;
            if (decode_mask) {
                if (!masks[i] || !l->mask_kind || target == input) return INVALID;
                Draw stage = { .dst = { 0, 0, (float)p->width, (float)p->height },
                    .canvas = { (float)p->width, (float)p->height }, .opacity = 1.0f,
                    .kind = l->mask_kind, .matrix = l->mask_matrix, .range = l->mask_range,
                    .width = l->mask_width, .height = l->mask_height, .layout = surface_layout(masks[i]) };
                memcpy(stage.crop, l->mask_crop, sizeof(stage.crop));
                LayerEffects op = { .flags = 0u };
                begin_canvas(f, target, p->width, p->height, NULL, false);
                int rc = draw(e, f, &stage, &op, 0, masks[i], &e->blank, &e->blank);
                end_canvas(f, target, VK_PIPELINE_STAGE_FRAGMENT_SHADER_BIT);
                if (rc) return rc;
                continue;
            }
            bool decode = input == &e->blank;
            Canvas *base = decode ? &e->blank : &e->filters[p->base];
            if (target == input || target == base || !base->view) return INVALID;
            if (!decode && p->op[0][0] == 13.0f) {
                if (p->delay_write > 0u) {
                    if (p->delay_write > MAX_DELAY_SLOTS) return INVALID;
                    Canvas *wtex = &e->delays[p->delay_write - 1];
                    if (!wtex->canvas || p->width > wtex->width || p->height > wtex->height) return INVALID;
                    VkImageLayout prev_l = e->delay_ready[p->delay_write - 1] ? VK_IMAGE_LAYOUT_TRANSFER_SRC_OPTIMAL : VK_IMAGE_LAYOUT_UNDEFINED;
                    delay_blit(f, input->canvas, VK_IMAGE_LAYOUT_SHADER_READ_ONLY_OPTIMAL, VK_IMAGE_LAYOUT_SHADER_READ_ONLY_OPTIMAL,
                               VK_ACCESS_SHADER_READ_BIT, VK_PIPELINE_STAGE_FRAGMENT_SHADER_BIT,
                               VK_ACCESS_SHADER_READ_BIT, VK_PIPELINE_STAGE_FRAGMENT_SHADER_BIT,
                               wtex->canvas, prev_l, VK_IMAGE_LAYOUT_TRANSFER_SRC_OPTIMAL,
                               VK_ACCESS_TRANSFER_READ_BIT, VK_PIPELINE_STAGE_TRANSFER_BIT,
                               p->width, p->height, p->width, p->height);
                    e->delay_ready[p->delay_write - 1] = true;
                }
                if (p->delay_read > 0u) {
                    if (p->delay_read > MAX_DELAY_SLOTS) return INVALID;
                    Canvas *rtex = &e->delays[p->delay_read - 1];
                    if (!rtex->canvas || !e->delay_ready[p->delay_read - 1] || !rtex->width || !rtex->height) return INVALID;
                    delay_blit(f, rtex->canvas, VK_IMAGE_LAYOUT_TRANSFER_SRC_OPTIMAL, VK_IMAGE_LAYOUT_TRANSFER_SRC_OPTIMAL,
                               VK_ACCESS_TRANSFER_READ_BIT, VK_PIPELINE_STAGE_TRANSFER_BIT,
                               VK_ACCESS_TRANSFER_READ_BIT, VK_PIPELINE_STAGE_TRANSFER_BIT,
                               target->canvas, VK_IMAGE_LAYOUT_UNDEFINED, VK_IMAGE_LAYOUT_SHADER_READ_ONLY_OPTIMAL,
                               VK_ACCESS_SHADER_READ_BIT, VK_PIPELINE_STAGE_FRAGMENT_SHADER_BIT,
                               rtex->width, rtex->height, p->width, p->height);
                } else if (p->op[0][3] == 1.0f && p->op[1][3] != 2.0f) {
                    /* Active temporal item with no buffered frame: clear transparent, never leak live. */
                    begin_canvas(f, target, p->width, p->height, NULL, false);
                    end_canvas(f, target, VK_PIPELINE_STAGE_FRAGMENT_SHADER_BIT);
                } else {
                    delay_blit(f, input->canvas, VK_IMAGE_LAYOUT_SHADER_READ_ONLY_OPTIMAL, VK_IMAGE_LAYOUT_SHADER_READ_ONLY_OPTIMAL,
                               VK_ACCESS_SHADER_READ_BIT, VK_PIPELINE_STAGE_FRAGMENT_SHADER_BIT,
                               VK_ACCESS_SHADER_READ_BIT, VK_PIPELINE_STAGE_FRAGMENT_SHADER_BIT,
                               target->canvas, VK_IMAGE_LAYOUT_UNDEFINED, VK_IMAGE_LAYOUT_SHADER_READ_ONLY_OPTIMAL,
                               VK_ACCESS_SHADER_READ_BIT, VK_PIPELINE_STAGE_FRAGMENT_SHADER_BIT,
                               p->width, p->height, p->width, p->height);
                }
                input = target;
                continue;
            }
            Draw stage = d;
            stage.dst[0] = stage.dst[1] = 0;
            stage.dst[2] = stage.canvas[0] = p->width;
            stage.dst[3] = stage.canvas[1] = p->height;
            stage.crop[0] = stage.crop[1] = 0;
            stage.crop[2] = stage.crop[3] = stage.opacity = 1;
            stage.radius = stage.rotation = 0;
            Surface *draw_src = sources[i];
            if (!decode && p->aux_token != 0ull) {
                Surface *aux = aux_sources ? aux_sources[stage_idx] : NULL;
                if (!aux) return INVALID;
                stage.kind = 1;
                stage.width = p->aux_width;
                stage.height = p->aux_height;
                stage.layout = surface_layout(aux);
                draw_src = aux;
            }
            LayerEffects op = { .flags = decode ? l->fx.flags & (64u | 8192u) : 4096u };
            memcpy(op.stage, p->op, sizeof(p->op));
            begin_canvas(f, target, p->width, p->height, NULL, false);
            int rc = draw(e, f, &stage, &op, 0, draw_src, input, base);
            end_canvas(f, target, VK_PIPELINE_STAGE_FRAGMENT_SHADER_BIT);
            if (rc) return rc;
            input = target;
        }
        if (((l->fx.flags & 1024u) != 0) != (input != &e->blank)) return INVALID;
        if (!active) {
            begin_canvas(f, &f->main, h->width, h->height, h->bg, load);
            active = true;
        }
        LayerEffects fx = l->fx;
        fx.width *= sx < sy ? sx : sy;
        fx.offset_x *= sx;
        fx.offset_y *= sy;
        if (fx.flags & 512u) for (int j = 0; j < 4; ++j) fx.corners[j] *= sx < sy ? sx : sy;
        int rc = draw(e, f, &d, &fx, l->blend, sources[i], input, &e->blank);
        if (rc) return rc;
    }
    if (!active) begin_canvas(f, &f->main, h->width, h->height, h->bg, false);
    end_canvas(f, &f->main, VK_PIPELINE_STAGE_COMPUTE_SHADER_BIT);
    return 0;
}

static int ensure_surfaces(Frame *f, size_t need) {
    if (need <= f->surfaces_cap) return 0;
    if (need > 2 * LAYERS + OUTPUTS + MAX_AUX_SURFACES) return INVALID;
    Surface *next = realloc(f->surfaces, need * sizeof(Surface));
    if (!next) return FAULT;
    memset(next + f->surfaces_cap, 0, (need - f->surfaces_cap) * sizeof(Surface));
    f->surfaces = next;
    f->surfaces_cap = (unsigned)need;
    return 0;
}

static int record(Engine *e, Frame *f, const Header *h, const Layer *layers, size_t nl,
                  const CanvasPass *stages, size_t stage_count, const Output *outputs, size_t no) {
    if (vkResetCommandBuffer(f->cmd, 0) || open_page(e, f, &f->pages) ||
        resize_canvas(e, &f->main, h->width, h->height)) return FAULT;
    size_t surface_need = no;
    for (size_t i = 0; i < nl; ++i) {
        const Layer *l = &layers[i];
        if (l->blend >= 7 || l->kind > 6 || l->mask_kind > 6) return INVALID;
        if (l->kind && l->kind != 4 && l->kind != 5) ++surface_need;
        if (l->mask_kind && l->mask_kind != 4 && l->mask_kind != 5) ++surface_need;
    }
    size_t aux_need = 0;
    for (size_t i = 0; i < stage_count; ++i) {
        if (stages[i].aux_token != 0ull) ++aux_need;
    }
    if (aux_need > MAX_AUX_SURFACES) return INVALID;
    int rc = ensure_surfaces(f, surface_need + aux_need);
    if (rc) return rc;
    Surface *local_src[PAGE_DRAWS];
    Surface *local_masks[PAGE_DRAWS];
    Surface **src = nl <= PAGE_DRAWS ? local_src : calloc(2 * nl, sizeof(Surface *));
    if (!src) return FAULT;
    Surface **masks = nl <= PAGE_DRAWS ? local_masks : src + nl;
    if (src == local_src && nl) {
        memset(local_src, 0, nl * sizeof(Surface *));
        memset(local_masks, 0, nl * sizeof(Surface *));
    }
    Surface *aux_local[64];
    Surface **aux = NULL;
    if (aux_need) {
        aux = stage_count <= 64 ? aux_local : calloc(stage_count, sizeof(Surface *));
        if (!aux) { rc = FAULT; goto done; }
        if (aux == aux_local && stage_count) memset(aux_local, 0, stage_count * sizeof(Surface *));
    }
    Surface *dst[OUTPUTS];
    for (size_t i = 0; i < nl; ++i) {
        const Layer *l = &layers[i];
        if (l->kind && l->kind != 4 && l->kind != 5) {
            uint32_t fmt = l->kind == 1 ? BGRA : l->kind == 2 ? NV12 : l->kind == 3 ? P010 : HALF;
            rc = acquire(e, f, l->token, l->width, l->height, fmt, false, &src[i]);
            if (rc) goto done;
        }
        if (l->mask_kind && l->mask_kind != 4 && l->mask_kind != 5) {
            uint32_t mfmt = l->mask_kind == 1 ? BGRA : l->mask_kind == 2 ? NV12 : l->mask_kind == 3 ? P010 : HALF;
            rc = acquire(e, f, l->mask_token, l->mask_width, l->mask_height, mfmt, false, &masks[i]);
            if (rc) goto done;
        }
    }
    for (size_t i = 0; i < no; ++i) {
        const Output *o = &outputs[i];
        rc = acquire(e, f, o->token, o->width, o->height, o->format, true, &dst[i]);
        if (rc) goto done;
    }
    if (aux) {
        for (size_t i = 0; i < stage_count; ++i) {
            if (stages[i].aux_token == 0ull) continue;
            rc = acquire(e, f, stages[i].aux_token, stages[i].aux_width, stages[i].aux_height, BGRA, false, &aux[i]);
            if (rc) goto done;
        }
    }
    VkCommandBufferBeginInfo begin = { .sType = VK_STRUCTURE_TYPE_COMMAND_BUFFER_BEGIN_INFO,
        .flags = VK_COMMAND_BUFFER_USAGE_ONE_TIME_SUBMIT_BIT };
    if (vkBeginCommandBuffer(f->cmd, &begin)) { rc = FAULT; goto done; }
    if (f->queries) {
        vkCmdResetQueryPool(f->cmd, f->queries, 0, 2);
        vkCmdWriteTimestamp(f->cmd, VK_PIPELINE_STAGE_TOP_OF_PIPE_BIT, f->queries, 0);
    }
    ownership(e, f, false);
    rc = compose(e, f, h, layers, nl, src, masks, stages, stage_count, aux);
    free_pages(e, &f->page->next);
    if (rc) goto done;
    uint32_t bound_pack = PACK_VARIANTS;
    for (size_t i = 0; i < no; ++i) {
        const Output *o = &outputs[i];
        uint32_t pmode = 0u;
        if (e->soft_spec && o->width == h->width && o->height == h->height)
            pmode = o->format == NV12 ? 1u : o->format == BGRA ? 2u : 0u;
        if (pmode != bound_pack) {
            if (ensure_pack(e, pmode)) { rc = FAULT; goto done; }
            vkCmdBindPipeline(f->cmd, VK_PIPELINE_BIND_POINT_COMPUTE, e->pack[pmode]);
            bound_pack = pmode;
        }
        Pack p = { o->width, o->height, o->format, o->matrix, o->range, o->site, o->transfer,
                   o->filter, o->key, surface_layout(dst[i]) };
        if (bind_set(e, f, dst[i], 1, &f->main, &e->blank)) { rc = FAULT; goto done; }
        vkCmdPushConstants(f->cmd, e->layouts[1], VK_SHADER_STAGE_COMPUTE_BIT, 0, sizeof(p), &p);
        unsigned block = o->format >= NV12 ? 2 : 1;
        vkCmdDispatch(f->cmd, (o->width / block + 15) / 16, (o->height / block + 7) / 8, 1);
    }
    ownership(e, f, true);
    if (f->queries) vkCmdWriteTimestamp(f->cmd, VK_PIPELINE_STAGE_BOTTOM_OF_PIPE_BIT, f->queries, 1);
    if (vkEndCommandBuffer(f->cmd)) rc = FAULT;
done:
    if (aux && aux != aux_local) free(aux);
    if (src != local_src) free(src);
    return rc;
}

static int vk_err(Engine *e, VkResult r) {
    if (r == VK_ERROR_DEVICE_LOST) { e->lost = true; return DEVICE_LOST; }
    return FAULT;
}

/* Slice fence waits instead of passing UINT64_MAX, looping on VK_TIMEOUT
 * while healthy. Only VK_ERROR_DEVICE_LOST latches device loss so destroy()
 * never frees resources while a slow command buffer is still executing. */
static uint64_t fence_timeout_ns(const Engine *e) {
    return e->props.deviceType == VK_PHYSICAL_DEVICE_TYPE_CPU ?
        UINT64_C(10000000000) : UINT64_C(2000000000);
}

/* Retire in queue order, including host writeback. Fence 0 represents a
 * plan that did not submit. A slot cannot be reset while it is in flight. */
static int retire(Engine *e, uint64_t target, bool wait) {
    if (target > e->stats.submitted) return INVALID;
    if (e->lost) return DEVICE_LOST;
    while (e->stats.completed < target) {
        Frame *f = &e->frames[e->stats.completed % e->depth];
        VkResult r;
        if (wait) {
            do {
                r = vkWaitForFences(e->device, 1, &f->fence, VK_TRUE, fence_timeout_ns(e));
            } while (r == VK_TIMEOUT && !e->lost);
            if (e->lost) return DEVICE_LOST;
        } else {
            r = vkGetFenceStatus(e->device, f->fence);
            if (r == VK_NOT_READY) return 0;
        }
        if (r) { ++e->stats.errors; return vk_err(e, r); }
        if (f->queries) {
            uint64_t ticks[2];
            VkResult qr = vkGetQueryPoolResults(e->device, f->queries, 0, 2, sizeof(ticks), ticks,
                                                sizeof(uint64_t), VK_QUERY_RESULT_64_BIT);
            if (qr) {
                ++e->stats.errors;
                return vk_err(e, qr);
            }
            uint64_t delta = (ticks[1] - ticks[0]) & (UINT64_MAX >> (64 - e->bits));
            e->stats.gpu_ns = (uint64_t)((double)delta * e->props.limits.timestampPeriod);
        }
        int rc = release_surfaces(e, f, true);
        ++e->stats.completed;
        if (rc) return rc;
    }
    return 0;
}

/* All submissions share the three ping-pong slots. Their image barriers
 * order normal reuse. Retire the previous users before destroying a view. */
static int prepare_filters(Engine *e, const CanvasPool *pool) {
    for (unsigned i = 0; i < 3; ++i) {
        Canvas *c = &e->filters[i];
        uint32_t w = pool->width[i], h = pool->height[i];
        if (w == c->width && h == c->height) continue;
        if (w > e->limit || h > e->limit) return FORMAT;
        if (c->view) { int rrc = retire(e, e->stats.submitted, true); if (rrc) return rrc; }
        if (!w || !h) drop_canvas(e, c);
        else if (resize_canvas(e, c, w, h)) return FAULT;
    }
    return 0;
}

static int prepare_delays(Engine *e, const DelaySpec *delays, size_t delay_count) {
    bool drained = false;
    for (size_t i = 0; i < delay_count; ++i) {
        uint32_t s = delays[i].slot;
        if (s == 0 || s > MAX_DELAY_SLOTS) return INVALID;
        Canvas *c = &e->delays[s - 1];
        uint32_t w = delays[i].width, h = delays[i].height;
        if (w == c->width && h == c->height) continue;
        if (w > e->limit || h > e->limit) return FORMAT;
        if (c->canvas && !drained) {
            int rrc = retire(e, e->stats.submitted, true);
            if (rrc) return rrc;
            drained = true;
        }
        e->delay_ready[s - 1] = false;
        if (!w || !h) drop_canvas(e, c);
        else if (resize_delay(e, c, w, h)) return FAULT;
    }
    return 0;
}

int32_t blood_vk_execute(uint32_t id, uint32_t gen, const Header *h, const Layer *layers, size_t nl,
                         const CanvasPool *pool, const CanvasPass *stages, size_t stage_count,
                         const DelaySpec *delays, size_t delay_count,
                         const Output *outputs, size_t no, uint64_t *fence, uint64_t *gpu_ns) {
    if (!pool || (stage_count && !stages) || (delay_count && !delays)) return INVALID;
    Engine *e = lock_engine(id, gen);
    if (!e) return STALE;
    if (e->lost) return unlock(id, DEVICE_LOST);
    /* Idle passthrough/skip plans can retire the pool and delays without a submission. */
    if (!no && !nl && !stage_count) {
        int prc = prepare_filters(e, pool);
        if (!prc) prc = prepare_delays(e, delays, delay_count);
        return unlock(id, prc);
    }
    if (!h->logical_w || !h->logical_h || !h->width || !h->height || h->width > e->limit || h->height > e->limit ||
        !no || nl > LAYERS || no > OUTPUTS || e->stats.submitted == UINT64_MAX) return unlock(id, INVALID);
    int rc = retire(e, e->stats.submitted, false);
    if (!rc && e->stats.submitted - e->stats.completed == e->depth)
        rc = retire(e, e->stats.completed + 1, true);
    if (rc) return unlock(id, rc);
    Frame *f = &e->frames[e->stats.submitted % e->depth];
    rc = prepare_filters(e, pool);
    if (!rc) rc = prepare_delays(e, delays, delay_count);
    if (!rc) rc = record(e, f, h, layers, nl, stages, stage_count, outputs, no);
    if (!rc) {
        VkSubmitInfo submit = { .sType = VK_STRUCTURE_TYPE_SUBMIT_INFO,
            .commandBufferCount = 1, .pCommandBuffers = &f->cmd };
        VkResult sr = vkResetFences(e->device, 1, &f->fence);
        if (!sr) sr = vkQueueSubmit(e->queue, 1, &submit, f->fence);
        if (sr) rc = vk_err(e, sr);
    }
    if (rc) {
        if (rc == FAULT || rc == DEVICE_LOST) ++e->stats.errors;
        release_surfaces(e, f, false);
        return unlock(id, rc);
    }
    for (unsigned i = 0; i < f->count; ++i) {
        Surface *s = &f->surfaces[i];
        if (s->software) ++e->stats.staged;
        else ++e->stats.external;
        if (s->key.width && !s->cached) remember_still(e, s);
        if (s->cached) s->cached->last_use = ++e->still_clock;
        if (s->cache_upload && !s->uploaded && s->software && !s->output) remember_upload(e, s);
        if (s->uploaded) s->uploaded->last_use = ++e->upload_clock;
    }
    e->blank_ready = true;
    *fence = ++e->stats.submitted;
    *gpu_ns = e->stats.gpu_ns;
    return unlock(id, 0);
}

int32_t blood_vk_poll_fence(uint32_t id, uint32_t gen, uint64_t fence, uint32_t *done) {
    Engine *e = lock_engine(id, gen);
    if (!e) return STALE;
    int rc = retire(e, fence, false);
    *done = fence <= e->stats.completed;
    return unlock(id, rc);
}

int32_t blood_vk_wait_fence(uint32_t id, uint32_t gen, uint64_t fence) {
    Engine *e = lock_engine(id, gen);
    if (!e) return STALE;
    return unlock(id, retire(e, fence, true));
}

int32_t blood_vk_stats(uint32_t id, uint32_t gen, Stats *stats) {
    Engine *e = lock_engine(id, gen);
    if (!e) return STALE;
    *stats = e->stats;
    return unlock(id, e->lost ? DEVICE_LOST : 0);
}

static void destroy(Engine *e) {
    if (e->device) {
        if (!e->lost && retire(e, e->stats.submitted, true) && !e->lost) (void)vkDeviceWaitIdle(e->device);
        vkDestroyCommandPool(e->device, e->commands, NULL);
        for (unsigned i = 0; i < e->depth; ++i) {
            Frame *f = &e->frames[i];
            free_pages(e, &f->pages);
            vkDestroyQueryPool(e->device, f->queries, NULL);
            vkDestroyFence(e->device, f->fence, NULL);
            release_surfaces(e, f, false);
            free(f->surfaces);
            f->surfaces = NULL;
            f->surfaces_cap = 0;
            drop_canvas(e, &f->main);
        }
        drop_canvas(e, &e->blank);
        for (unsigned i = 0; i < 3; ++i) drop_canvas(e, &e->filters[i]);
        for (unsigned i = 0; i < MAX_DELAY_SLOTS; ++i) drop_canvas(e, &e->delays[i]);
        for (unsigned i = 0; i < OUTPUTS; ++i) drop_export(e, &e->exports[i]);
        for (unsigned i = 0; i < STILLS; ++i) drop_still(e, &e->stills[i]);
        for (unsigned i = 0; i < UPLOADS; ++i) drop_upload(e, &e->uploads[i], false);
        (void)pool_clear(e);
        buffer_drop(e, &e->dummy);
        vkDestroySampler(e->device, e->sampler, NULL);
        for (unsigned p = 0; p < PACK_VARIANTS; ++p) vkDestroyPipeline(e->device, e->pack[p], NULL);
        if (e->cache && e->cache_dirty && !e->lost) cache_save(e, e->cache_path, e->cache);
        for (unsigned r = 0; r < BLEND_VARIANTS; ++r)
            for (unsigned i = 0; i < 7; ++i) vkDestroyPipeline(e->device, e->blends[r][i], NULL);
        vkDestroyShaderModule(e->device, e->vert, NULL);
        vkDestroyShaderModule(e->device, e->frag, NULL);
        vkDestroyShaderModule(e->device, e->comp, NULL);
        vkDestroyPipelineCache(e->device, e->cache, NULL);
        for (unsigned i = 0; i < 2; ++i) {
            vkDestroyPipelineLayout(e->device, e->layouts[i], NULL);
            vkDestroyDescriptorSetLayout(e->device, e->sets[i], NULL);
        }
        vkDestroyDevice(e->device, NULL);
    }
    free(e);
}

static int open_engines;

int32_t blood_vk_open(uint32_t depth, const uint8_t *dir, size_t nd, const uint8_t *cache, size_t nc,
                      uint32_t *id, uint32_t *gen) {
    if (!depth || depth > DEPTH || !nd || nd >= PATH_MAX || nc >= PATH_MAX ||
        memchr(dir, 0, nd) || (nc && memchr(cache, 0, nc))) return INVALID;
    char shaders[PATH_MAX] = {0}, path[PATH_MAX] = {0};
    memcpy(shaders, dir, nd);
    if (nc) memcpy(path, cache, nc);
    Engine *e = calloc(1, sizeof(*e));
    if (!e) return FAULT;
    e->depth = depth;
    int rc = discover(e);
    if (!rc) rc = create_device(e);
    if (!rc) rc = build(e, shaders, path);
    if (!rc) rc = init_frames(e);
    if (rc) { destroy(e); return rc; }
    pthread_once(&slot_once, init_slots);
    for (unsigned i = 0; i < ENGINES; ++i) {
        Slot *s = &slots[i];
        if (pthread_mutex_trylock(&s->mutex)) continue;
        if (!s->engine && s->gen < UINT32_MAX) {
            s->engine = e;
            *id = i;
            *gen = ++s->gen;
            __atomic_add_fetch(&open_engines, 1, __ATOMIC_SEQ_CST);
            return unlock(i, 0);
        }
        unlock(i, 0);
    }
    destroy(e);
    return FAULT;
}

int32_t blood_vk_close(uint32_t id, uint32_t gen) {
    Engine *e = lock_engine(id, gen);
    if (!e) return STALE;
    slots[id].engine = NULL;
    destroy(e);
    int rc = unlock(id, 0);
    int left = __atomic_sub_fetch(&open_engines, 1, __ATOMIC_SEQ_CST);
    (void)left;
#ifdef __GLIBC__
    /* Release freed per-thread arena heaps (e.g. driver/LLVM shader buffers)
     * so repeated engine restarts across worker-pool threads do not retain RSS. */
    if (!left) (void)malloc_trim(0);
#endif
    return rc;
}
