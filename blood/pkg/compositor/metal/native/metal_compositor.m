/* Render-only Metal 3 compositor backend (zero compute encoders, zero runtime shader compilation).
 * Links against pkg/frame/iosurface via blood_iosurf_copy_pixel_buffer / blood_iosurf_bank_version. */
#import <Foundation/Foundation.h>
#import <Metal/Metal.h>
#import <CoreVideo/CoreVideo.h>
#import <IOSurface/IOSurface.h>
#include <libproc.h>
#include <mach/mach_time.h>
#include <os/lock.h>
#include <stdatomic.h>
#include <stdbool.h>
#include <stdlib.h>
#include <string.h>
#include <unistd.h>

#include "metal_compositor.h"

/* Linked from pkg/frame/iosurface (include/blood_iosurface.h). */
extern CVPixelBufferRef blood_iosurf_copy_pixel_buffer(uint64_t token_bits);
extern uint64_t blood_iosurf_bank_version(void);

enum {
    MAX_ENGINES      = 8,
    MAX_INFLIGHT     = 16,
    MAX_LAYERS       = 2048,
    MAX_OUTPUTS      = 32,
    TEX_CACHE_CAP              = 128,
    TEX_CACHE_PER_SLOT         = 24,
    TEX_CACHE_MIN_SLOT_RESERVE = 4,
    TEX_CACHE_MAX_IDLE_FRAMES  = 45,
    SCALE_CACHE_CAP  = 4,
    MAX_FRAME_SCALES = 4,
    MAX_DELAY_SLOTS  = 1280
};

/* Distinct retained IOSurface allocation cap (matches clip.m's 512 MiB budget). */
static const size_t TEX_CACHE_MAX_BYTES = (size_t)512u * 1024u * 1024u;

/* Shader uniform layouts matching shaders/compositor.metal exactly. */
typedef struct {
    float dst_px[4];
    float src_uv[4];
    float solid_rgba[4];
    float canvas_px[2];
    float corner_radius;
    float opacity;
    float rotation_rad;
    uint32_t kind;
    uint32_t matrix;
    uint32_t range;
    uint32_t frame_lo;
    uint32_t frame_hi;
    uint32_t seed;
    uint32_t filter_tag;
    LayerEffects fx;
} ShaderLayerUniforms;

_Static_assert(sizeof(BloodMetalLayer) == 512 && offsetof(BloodMetalLayer, fx) == 104 && offsetof(BloodMetalLayer, mask_token) == 472, "layer ABI");
_Static_assert(sizeof(ShaderLayerUniforms) == 464 && offsetof(ShaderLayerUniforms, dst_px) == 0 &&
               offsetof(ShaderLayerUniforms, src_uv) == 16 && offsetof(ShaderLayerUniforms, solid_rgba) == 32 &&
               offsetof(ShaderLayerUniforms, canvas_px) == 48 && offsetof(ShaderLayerUniforms, corner_radius) == 56 &&
               offsetof(ShaderLayerUniforms, opacity) == 60 && offsetof(ShaderLayerUniforms, rotation_rad) == 64 &&
               offsetof(ShaderLayerUniforms, kind) == 68 && offsetof(ShaderLayerUniforms, matrix) == 72 &&
               offsetof(ShaderLayerUniforms, range) == 76 && offsetof(ShaderLayerUniforms, frame_lo) == 80 &&
               offsetof(ShaderLayerUniforms, frame_hi) == 84 && offsetof(ShaderLayerUniforms, seed) == 88 &&
               offsetof(ShaderLayerUniforms, filter_tag) == 92 && offsetof(ShaderLayerUniforms, fx) == 96,
               "Metal layer uniforms");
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

typedef struct {
    uint32_t width;
    uint32_t height;
    uint32_t matrix;
    uint32_t range;
    uint32_t siting;
    uint32_t is_10bit;
    uint32_t key_fill;
    uint32_t pad0;
} ShaderPackParams;

typedef struct {
    uint32_t src_width;
    uint32_t src_height;
    uint32_t dst_width;
    uint32_t dst_height;
    uint32_t filter_mode;
    uint32_t transfer;
    uint32_t pad0;
    uint32_t pad1;
} ShaderScaleParams;

typedef struct {
    uint8_t  valid;
    uint8_t  plane;
    uint8_t  usage_kind; /* 0=ShaderRead, 1=RenderTarget, 2=ShaderWrite, 3=RenderTarget|ShaderRead */
    uint8_t  pad0;
    uint16_t bank;
    uint16_t slot;
    uint32_t surface_id;
    uint32_t mtl_format;
    uint32_t width;
    uint32_t height;
    uint64_t lru_tick;
    uint64_t last_frame;
    size_t   surf_bytes; /* IOSurfaceGetAllocSize(surf); counted once per unique surf */
    IOSurfaceRef surf; /* retained while valid so pointer/ID cannot be recycled */
    __strong id<MTLTexture> tex;
} TexCacheEntry;

typedef struct {
    uint32_t width;
    uint32_t height;
    uint32_t mtl_format;
    uint32_t pad0;
    __strong id<MTLTexture> tex;
} ScaleScratchEntry;

typedef struct {
    uint64_t fence;
    __strong id<MTLCommandBuffer> cmd;
    atomic_uint_fast32_t done;
    atomic_int_fast32_t  err;
    atomic_uint_fast64_t gpu_ns;
} InflightSlot;

typedef struct {
    os_unfair_lock lock;
    uint8_t  live;
    uint32_t gen;
    uint32_t max_inflight;
    uint64_t last_bank_version;
    uint64_t lru_clock;
    uint64_t frame_tick;

    __strong id<MTLDevice> dev;
    __strong id<MTLCommandQueue> queue;
    __strong id<MTLLibrary> lib;

    /* 2 intermediate formats (0=RGBA16Float, 1=BGRA8Unorm) x 7 blend modes x plain/ordered */
    __strong id<MTLRenderPipelineState> pso_layer[2][7][2];
    /* Path A tile pack YUV PSOs for RGBA16Float and BGRA8Unorm */
    __strong id<MTLRenderPipelineState> pso_tile[2];
    /* Path B-RT scale pyramid PSOs */
    __strong id<MTLRenderPipelineState> pso_scale[2];
    /* Path B-RT ColorAttachment Y/UV pack PSOs (0=8-bit, 1=10-bit) */
    __strong id<MTLRenderPipelineState> pso_pack_y[2];
    __strong id<MTLRenderPipelineState> pso_pack_uv[2];
    /* Path B-RT ColorAttachment RGB/KeyAlpha output PSOs (0=BGRA8, 1=RGBA8, 2=RGBA16F, 3=Gray8) */
    __strong id<MTLRenderPipelineState> pso_pack_rgb[4];

    /* Lazily allocated intermediate canvas targets (never touched on Path C / SkipStatic!) */
    __strong id<MTLTexture> canvas_private;
    uint32_t canvas_private_w;
    uint32_t canvas_private_h;
    uint32_t canvas_private_fmt;

    __strong id<MTLTexture> canvas_memoryless;
    uint32_t canvas_mem_w;
    uint32_t canvas_mem_h;
    uint32_t canvas_mem_fmt;

    __strong id<MTLTexture> filters[3];
    __strong id<MTLTexture> delays[MAX_DELAY_SLOTS];
    ScaleScratchEntry scale_scratch[SCALE_CACHE_CAP];
    TexCacheEntry     tex_cache[TEX_CACHE_CAP];
    InflightSlot      inflight[MAX_INFLIGHT];

    uint64_t next_fence;
    uint64_t completed_watermark;
    atomic_uint_fast64_t last_gpu_ns;
    atomic_uint_fast32_t gpu_errors;
    atomic_uint_fast32_t lost;
    uint64_t cmd_buffers_submitted;
    uint64_t pso_build_ns;
    uint64_t pso_archive_save_ns;
    uint32_t pso_warm_loaded;
    uint32_t tex_cache_evictions;
    size_t   tex_cache_bytes;
} MetalEngine;

static os_unfair_lock g_table_lock = OS_UNFAIR_LOCK_INIT;
static MetalEngine    g_engines[MAX_ENGINES];
static mach_timebase_info_data_t g_tb = {0, 0};

static uint64_t now_ns(void) {
    if (g_tb.denom == 0) mach_timebase_info(&g_tb);
    uint64_t t = mach_absolute_time();
    return (uint64_t)((__uint128_t)t * g_tb.numer / g_tb.denom);
}

static void read_footprint(uint64_t *out_fp, uint64_t *out_rss) {
    struct rusage_info_v4 ri;
    memset(&ri, 0, sizeof(ri));
    if (proc_pid_rusage(getpid(), RUSAGE_INFO_V4, (rusage_info_t *)&ri) == 0) {
        if (out_fp) *out_fp = ri.ri_phys_footprint;
        if (out_rss) *out_rss = ri.ri_resident_size;
    }
}

static uint32_t detect_apple_family(id<MTLDevice> dev) {
    if ([dev supportsFamily:(MTLGPUFamily)1010]) return 10u;
    if ([dev supportsFamily:MTLGPUFamilyApple9]) return 9u;
    if ([dev supportsFamily:MTLGPUFamilyApple8]) return 8u;
    if ([dev supportsFamily:MTLGPUFamilyApple7]) return 7u;
    return 0u;
}

static MTLPixelFormat intermediate_mtl_fmt(uint32_t fmt_code) {
    return (fmt_code == 2u) ? MTLPixelFormatRGBA16Float : MTLPixelFormatBGRA8Unorm;
}

static int intermediate_idx(uint32_t fmt_code) {
    return (fmt_code == 2u) ? 0 : 1;
}

static MTLRenderPipelineDescriptor *make_layer_desc(id<MTLFunction> vs,
                                                    id<MTLFunction> fs,
                                                    MTLPixelFormat color_fmt,
                                                    uint32_t blend_mode) {
    MTLRenderPipelineDescriptor *rd = [MTLRenderPipelineDescriptor new];
    rd.vertexFunction = vs;
    rd.fragmentFunction = fs;
    MTLRenderPipelineColorAttachmentDescriptor *att = rd.colorAttachments[0];
    att.pixelFormat = color_fmt;
    att.blendingEnabled = YES;
    /* All modes take premultiplied RGB. Multiply, subtract and darken keep destination alpha. */
    bool keep = blend_mode == 2u || blend_mode == 3u || blend_mode == 6u;
    att.alphaBlendOperation = MTLBlendOperationAdd;
    att.sourceAlphaBlendFactor = keep ? MTLBlendFactorZero : MTLBlendFactorOne;
    att.destinationAlphaBlendFactor = keep ? MTLBlendFactorOne : MTLBlendFactorOneMinusSourceAlpha;
    att.rgbBlendOperation = MTLBlendOperationAdd;
    att.sourceRGBBlendFactor = MTLBlendFactorOne;
    att.destinationRGBBlendFactor = MTLBlendFactorOneMinusSourceAlpha;
    switch (blend_mode) {
        case 1: /* Additive */
            att.destinationRGBBlendFactor = MTLBlendFactorOne;
            break;
        case 2: /* Multiply */
            att.sourceRGBBlendFactor = MTLBlendFactorDestinationColor;
            break;
        case 3: /* Subtract */
            att.rgbBlendOperation = MTLBlendOperationReverseSubtract;
            att.destinationRGBBlendFactor = MTLBlendFactorOne;
            break;
        case 4: /* Screen */
            att.sourceRGBBlendFactor = MTLBlendFactorOne;
            att.destinationRGBBlendFactor = MTLBlendFactorOneMinusSourceColor;
            break;
        case 5: /* Lighten */
        case 6: /* Darken */
            att.rgbBlendOperation = blend_mode == 5u ? MTLBlendOperationMax : MTLBlendOperationMin;
            att.sourceRGBBlendFactor = att.destinationRGBBlendFactor = MTLBlendFactorOne;
            break;
    }
    return rd;
}

static MTLTileRenderPipelineDescriptor *make_tile_desc(id<MTLFunction> fn, MTLPixelFormat color_fmt) {
    MTLTileRenderPipelineDescriptor *td = [MTLTileRenderPipelineDescriptor new];
    td.tileFunction = fn;
    td.colorAttachments[0].pixelFormat = color_fmt;
    td.threadgroupSizeMatchesTileSize = YES;
    td.rasterSampleCount = 1;
    return td;
}

static MTLRenderPipelineDescriptor *make_full_desc(id<MTLFunction> vs,
                                                   id<MTLFunction> fs,
                                                   MTLPixelFormat out_fmt) {
    MTLRenderPipelineDescriptor *rd = [MTLRenderPipelineDescriptor new];
    rd.vertexFunction = vs;
    rd.fragmentFunction = fs;
    rd.colorAttachments[0].pixelFormat = out_fmt;
    return rd;
}

static bool build_all_psos(MetalEngine *e, id<MTLBinaryArchive> archive, id<MTLBinaryArchive> save_archive) {
    id<MTLFunction> vs_quad = [e->lib newFunctionWithName:@"vs_quad"];
    id<MTLFunction> vs_full = [e->lib newFunctionWithName:@"vs_fullscreen"];
    // Specialize away the filter kernels on ordinary layers. A
    // uniform branch alone still reserves their per-thread scratch space.
    id<MTLFunction> fs_layer[2];
    for (int i = 0; i < 2; ++i) {
        bool ordered = i != 0;
        MTLFunctionConstantValues *values = [MTLFunctionConstantValues new];
        [values setConstantValue:&ordered type:MTLDataTypeBool atIndex:0];
        fs_layer[i] = [e->lib newFunctionWithName:@"fs_layer" constantValues:values error:NULL];
        if (!fs_layer[i]) return false;
    }
    bool tile = detect_apple_family(e->dev) >= 7u;
    id<MTLFunction> fn_tile = tile ? [e->lib newFunctionWithName:@"tile_pack_yuv"] : nil;
    id<MTLFunction> fs_scale = [e->lib newFunctionWithName:@"fs_scale"];
    id<MTLFunction> fs_y = [e->lib newFunctionWithName:@"fs_pack_y_rt"];
    id<MTLFunction> fs_uv = [e->lib newFunctionWithName:@"fs_pack_uv_rt"];
    id<MTLFunction> fs_rgb = [e->lib newFunctionWithName:@"fs_pack_rgb_key"];
    if (!vs_quad || !vs_full || (tile && !fn_tile) || !fs_scale || !fs_y || !fs_uv || !fs_rgb) {
        return false;
    }

    NSArray<id<MTLBinaryArchive>> *archives = archive ? @[archive] : nil;
    MTLPixelFormat inter_fmts[2] = { MTLPixelFormatRGBA16Float, MTLPixelFormatBGRA8Unorm };
    NSError *err = nil;

    for (int f = 0; f < 2; f++) {
        for (uint32_t b = 0; b < 7; b++) {
            for (int i = 0; i < 2; ++i) {
                MTLRenderPipelineDescriptor *rd = make_layer_desc(vs_quad, fs_layer[i], inter_fmts[f], b);
                rd.binaryArchives = archives;
                e->pso_layer[f][b][i] = [e->dev newRenderPipelineStateWithDescriptor:rd error:&err];
                if (!e->pso_layer[f][b][i]) return false;
                if (save_archive) [save_archive addRenderPipelineFunctionsWithDescriptor:rd error:&err];
            }
        }

        if (tile) {
            MTLTileRenderPipelineDescriptor *td = make_tile_desc(fn_tile, inter_fmts[f]);
            td.binaryArchives = archives;
            e->pso_tile[f] = [e->dev newRenderPipelineStateWithTileDescriptor:td options:0 reflection:nil error:&err];
            if (!e->pso_tile[f]) return false;
            if (save_archive) [save_archive addTileRenderPipelineFunctionsWithDescriptor:td error:&err];
        }

        MTLRenderPipelineDescriptor *sd = make_full_desc(vs_full, fs_scale, inter_fmts[f]);
        sd.binaryArchives = archives;
        e->pso_scale[f] = [e->dev newRenderPipelineStateWithDescriptor:sd error:&err];
        if (!e->pso_scale[f]) return false;
        if (save_archive) [save_archive addRenderPipelineFunctionsWithDescriptor:sd error:&err];
    }

    MTLPixelFormat y_fmts[2]  = { MTLPixelFormatR8Unorm,  MTLPixelFormatR16Unorm };
    MTLPixelFormat uv_fmts[2] = { MTLPixelFormatRG8Unorm, MTLPixelFormatRG16Unorm };
    for (int b = 0; b < 2; b++) {
        MTLRenderPipelineDescriptor *yd = make_full_desc(vs_full, fs_y, y_fmts[b]);
        yd.binaryArchives = archives;
        e->pso_pack_y[b] = [e->dev newRenderPipelineStateWithDescriptor:yd error:&err];
        if (!e->pso_pack_y[b]) return false;
        if (save_archive) [save_archive addRenderPipelineFunctionsWithDescriptor:yd error:&err];

        MTLRenderPipelineDescriptor *ud = make_full_desc(vs_full, fs_uv, uv_fmts[b]);
        ud.binaryArchives = archives;
        e->pso_pack_uv[b] = [e->dev newRenderPipelineStateWithDescriptor:ud error:&err];
        if (!e->pso_pack_uv[b]) return false;
        if (save_archive) [save_archive addRenderPipelineFunctionsWithDescriptor:ud error:&err];
    }

    MTLPixelFormat rgb_fmts[4] = {
        MTLPixelFormatBGRA8Unorm,
        MTLPixelFormatRGBA8Unorm,
        MTLPixelFormatRGBA16Float,
        MTLPixelFormatR8Unorm
    };
    for (int k = 0; k < 4; k++) {
        MTLRenderPipelineDescriptor *kd = make_full_desc(vs_full, fs_rgb, rgb_fmts[k]);
        kd.binaryArchives = archives;
        e->pso_pack_rgb[k] = [e->dev newRenderPipelineStateWithDescriptor:kd error:&err];
        if (!e->pso_pack_rgb[k]) return false;
        if (save_archive) [save_archive addRenderPipelineFunctionsWithDescriptor:kd error:&err];
    }
    return true;
}

static bool tex_cache_has_surf(const MetalEngine *e, IOSurfaceRef surf) {
    if (!surf) return false;
    for (size_t i = 0; i < TEX_CACHE_CAP; i++) {
        if (e->tex_cache[i].valid && e->tex_cache[i].surf == surf) return true;
    }
    return false;
}

static void clear_tex_cache_entry(MetalEngine *e, TexCacheEntry *c) {
    IOSurfaceRef old = c->surf;
    size_t old_bytes = c->surf_bytes;
    uint8_t was_valid = c->valid;
    c->valid = 0;
    c->surf = NULL;
    c->surf_bytes = 0;
    c->tex = nil;
    if (old) {
        if (was_valid && !tex_cache_has_surf(e, old)) {
            e->tex_cache_bytes = (e->tex_cache_bytes >= old_bytes) ? (e->tex_cache_bytes - old_bytes) : 0u;
        }
        CFRelease(old);
    }
}

static void clear_tex_cache(MetalEngine *e) {
    for (size_t i = 0; i < TEX_CACHE_CAP; i++) {
        TexCacheEntry *c = &e->tex_cache[i];
        c->valid = 0;
        c->surf_bytes = 0;
        c->tex = nil;
        if (c->surf) {
            CFRelease(c->surf);
            c->surf = NULL;
        }
    }
    e->tex_cache_bytes = 0;
}

static void prune_tex_cache(MetalEngine *e) {
    uint64_t now = e->frame_tick;
    for (size_t i = 0; i < TEX_CACHE_CAP; i++) {
        TexCacheEntry *c = &e->tex_cache[i];
        if (c->valid && now > c->last_frame && (now - c->last_frame) > TEX_CACHE_MAX_IDLE_FRAMES) {
            clear_tex_cache_entry(e, c);
        }
    }
}

/* Pick the most-recently-used entry of the largest (bank, slot, plane, usage)
 * bucket exceeding TEX_CACHE_MIN_SLOT_RESERVE so a newly seen small pool
 * (still or render target) can enter a full cache without triggering LRU
 * thrashing on cyclic pools. Returns -1 when no bucket can donate. */
static int pick_tex_cache_donor(const MetalEngine *e, IOSurfaceRef exclude_surf) {
    int best_count = TEX_CACHE_MIN_SLOT_RESERVE;
    int best_idx = -1;
    uint64_t best_mru = 0;
    for (int i = 0; i < TEX_CACHE_CAP; i++) {
        const TexCacheEntry *a = &e->tex_cache[i];
        if (!a->valid || a->surf == exclude_surf) continue;
        int cnt = 0;
        for (int j = 0; j < TEX_CACHE_CAP; j++) {
            const TexCacheEntry *b = &e->tex_cache[j];
            if (b->valid && b->bank == a->bank && b->slot == a->slot &&
                b->plane == a->plane && b->usage_kind == a->usage_kind) {
                cnt++;
            }
        }
        if (cnt > best_count || (cnt == best_count && best_idx >= 0 && a->lru_tick > best_mru)) {
            best_count = cnt;
            best_idx = i;
            best_mru = a->lru_tick;
        }
    }
    return best_idx;
}

static id<MTLTexture> cached_iosurf_texture(MetalEngine *e,
                                            uint64_t token_bits,
                                            IOSurfaceRef surf,
                                            uint32_t plane,
                                            MTLPixelFormat mtl_fmt,
                                            uint8_t usage_kind) {
    uint16_t bank = (uint16_t)(token_bits >> 48);
    uint16_t slot = (uint16_t)((token_bits >> 32) & 0xFFFFu);
    uint32_t sid  = (uint32_t)IOSurfaceGetID(surf);
    if (sid == 0) return nil;
    size_t planes = IOSurfaceGetPlaneCount(surf);
    if (planes == 0 ? (plane != 0u) : ((size_t)plane >= planes)) return nil;
    size_t w = (planes == 0) ? IOSurfaceGetWidth(surf) : IOSurfaceGetWidthOfPlane(surf, plane);
    size_t h = (planes == 0) ? IOSurfaceGetHeight(surf) : IOSurfaceGetHeightOfPlane(surf, plane);
    if (w == 0 || h == 0 || w > UINT32_MAX || h > UINT32_MAX) return nil;

    e->lru_clock++;
    int empty_idx = -1;
    int slot_count = 0;
    bool surf_present = false;

    for (int i = 0; i < TEX_CACHE_CAP; i++) {
        TexCacheEntry *c = &e->tex_cache[i];
        if (!c->valid) {
            if (empty_idx < 0) empty_idx = i;
            continue;
        }
        /* Match the exact retained IOSurfaceRef + ID + plane/usage/format/size so
         * rotating CVPixelBufferPool buffers on one (bank, slot) hit without
         * ever serving a stale, resized, or recycled surface. */
        if (c->surf == surf && c->surface_id == sid && c->plane == (uint8_t)plane &&
            c->usage_kind == usage_kind && c->mtl_format == (uint32_t)mtl_fmt &&
            c->width == (uint32_t)w && c->height == (uint32_t)h && c->tex != nil) {
            c->bank = bank;
            c->slot = slot;
            c->lru_tick = e->lru_clock;
            c->last_frame = e->frame_tick;
            return c->tex;
        }
        if (c->bank == bank && c->slot == slot && c->usage_kind == usage_kind) {
            if ((planes == 0 && c->plane > 0) ||
                (c->plane == (uint8_t)plane &&
                 (c->width != (uint32_t)w || c->height != (uint32_t)h ||
                  c->mtl_format != (uint32_t)mtl_fmt))) {
                clear_tex_cache_entry(e, c);
                if (empty_idx < 0) empty_idx = i;
                continue;
            }
            if (c->plane == (uint8_t)plane) slot_count++;
        }
        if (c->surf == surf) surf_present = true;
    }

    MTLTextureDescriptor *td = [MTLTextureDescriptor texture2DDescriptorWithPixelFormat:mtl_fmt
                                                                                  width:w
                                                                                 height:h
                                                                              mipmapped:NO];
    td.storageMode = MTLStorageModeShared;
    if (usage_kind == 0)      td.usage = MTLTextureUsageShaderRead;
    else if (usage_kind == 1) td.usage = MTLTextureUsageRenderTarget;
    else if (usage_kind == 2) td.usage = MTLTextureUsageShaderWrite;
    else                      td.usage = MTLTextureUsageRenderTarget | MTLTextureUsageShaderRead;

    id<MTLTexture> tex = [e->dev newTextureWithDescriptor:td iosurface:surf plane:plane];
    if (!tex) return nil;

    /* Graceful degradation when more surfaces rotate than fit in the per-slot,
     * global, or byte cap: pure LRU hits 0% on a cyclic pool of size N > C.
     * Dead entries are already removed by prune_tex_cache (after
     * TEX_CACHE_MAX_IDLE_FRAMES), format/size change, and bank_version; once
     * the cache is full of active entries, return the extra texture uncached so
     * the resident subset keeps hitting at C/N (only letting a slot below
     * TEX_CACHE_MIN_SLOT_RESERVE borrow from a larger bucket). */
    size_t surf_bytes = IOSurfaceGetAllocSize(surf);
    if (surf_bytes > TEX_CACHE_MAX_BYTES || slot_count >= TEX_CACHE_PER_SLOT) {
        return tex;
    }
    size_t add_bytes = surf_present ? 0u : surf_bytes;
    while (empty_idx < 0 || add_bytes > TEX_CACHE_MAX_BYTES - e->tex_cache_bytes) {
        if (slot_count >= TEX_CACHE_MIN_SLOT_RESERVE) return tex;
        bool need_bytes = add_bytes > TEX_CACHE_MAX_BYTES - e->tex_cache_bytes;
        int donor = pick_tex_cache_donor(e, surf);
        if (donor < 0) return tex;
        if (need_bytes) {
            /* Drop all planes sharing the donor IOSurface so its bytes are freed. */
            IOSurfaceRef vsurf = e->tex_cache[donor].surf;
            for (int i = 0; i < TEX_CACHE_CAP; i++) {
                if (e->tex_cache[i].valid && e->tex_cache[i].surf == vsurf) {
                    clear_tex_cache_entry(e, &e->tex_cache[i]);
                    e->tex_cache_evictions++;
                    if (empty_idx < 0) empty_idx = i;
                }
            }
        } else {
            clear_tex_cache_entry(e, &e->tex_cache[donor]);
            e->tex_cache_evictions++;
            empty_idx = donor;
        }
    }

    TexCacheEntry *dst = &e->tex_cache[empty_idx];
    dst->valid = 1;
    dst->plane = (uint8_t)plane;
    dst->usage_kind = usage_kind;
    dst->bank = bank;
    dst->slot = slot;
    dst->surface_id = sid;
    dst->mtl_format = (uint32_t)mtl_fmt;
    dst->width = (uint32_t)w;
    dst->height = (uint32_t)h;
    dst->lru_tick = e->lru_clock;
    dst->last_frame = e->frame_tick;
    dst->surf_bytes = surf_bytes;
    dst->surf = (IOSurfaceRef)CFRetain(surf);
    dst->tex = tex;
    e->tex_cache_bytes += add_bytes;
    return tex;
}

static id<MTLTexture> ensure_private_canvas(MetalEngine *e, uint32_t w, uint32_t h, MTLPixelFormat fmt) {
    if (e->canvas_private && e->canvas_private_w == w &&
        e->canvas_private_h == h && e->canvas_private_fmt == (uint32_t)fmt) {
        return e->canvas_private;
    }
    MTLTextureDescriptor *td = [MTLTextureDescriptor texture2DDescriptorWithPixelFormat:fmt
                                                                                  width:w
                                                                                 height:h
                                                                              mipmapped:NO];
    td.storageMode = MTLStorageModePrivate;
    td.usage = MTLTextureUsageRenderTarget | MTLTextureUsageShaderRead;
    e->canvas_private = [e->dev newTextureWithDescriptor:td];
    e->canvas_private_w = w;
    e->canvas_private_h = h;
    e->canvas_private_fmt = (uint32_t)fmt;
    return e->canvas_private;
}

static id<MTLTexture> ensure_memoryless_canvas(MetalEngine *e, uint32_t w, uint32_t h, MTLPixelFormat fmt) {
    if (e->canvas_memoryless && e->canvas_mem_w == w &&
        e->canvas_mem_h == h && e->canvas_mem_fmt == (uint32_t)fmt) {
        return e->canvas_memoryless;
    }
    MTLTextureDescriptor *td = [MTLTextureDescriptor texture2DDescriptorWithPixelFormat:fmt
                                                                                  width:w
                                                                                 height:h
                                                                              mipmapped:NO];
    td.storageMode = MTLStorageModeMemoryless;
    td.usage = MTLTextureUsageRenderTarget;
    e->canvas_memoryless = [e->dev newTextureWithDescriptor:td];
    e->canvas_mem_w = w;
    e->canvas_mem_h = h;
    e->canvas_mem_fmt = (uint32_t)fmt;
    return e->canvas_memoryless;
}

static id<MTLTexture> ensure_scale_scratch(MetalEngine *e, uint32_t w, uint32_t h, MTLPixelFormat fmt) {
    for (int i = 0; i < SCALE_CACHE_CAP; i++) {
        if (e->scale_scratch[i].tex &&
            e->scale_scratch[i].width == w &&
            e->scale_scratch[i].height == h &&
            e->scale_scratch[i].mtl_format == (uint32_t)fmt) {
            return e->scale_scratch[i].tex;
        }
    }
    int dst = 0;
    for (int i = 0; i < SCALE_CACHE_CAP; i++) {
        if (!e->scale_scratch[i].tex) { dst = i; break; }
    }
    MTLTextureDescriptor *td = [MTLTextureDescriptor texture2DDescriptorWithPixelFormat:fmt
                                                                                  width:w
                                                                                 height:h
                                                                              mipmapped:NO];
    td.storageMode = MTLStorageModePrivate;
    td.usage = MTLTextureUsageRenderTarget | MTLTextureUsageShaderRead;
    id<MTLTexture> tex = [e->dev newTextureWithDescriptor:td];
    if (!tex) return nil;
    e->scale_scratch[dst].width = w;
    e->scale_scratch[dst].height = h;
    e->scale_scratch[dst].mtl_format = (uint32_t)fmt;
    e->scale_scratch[dst].tex = tex;
    return tex;
}

static MTLPixelFormat rgb_output_mtl_fmt(uint32_t fmt_code, int *out_pso_idx) {
    switch (fmt_code) {
        case 0u: *out_pso_idx = 0; return MTLPixelFormatBGRA8Unorm;
        case 1u: *out_pso_idx = 1; return MTLPixelFormatRGBA8Unorm;
        case 2u: *out_pso_idx = 2; return MTLPixelFormatRGBA16Float;
        case 5u: *out_pso_idx = 3; return MTLPixelFormatR8Unorm;
        default: *out_pso_idx = -1; return MTLPixelFormatInvalid;
    }
}

static MetalEngine *lookup_engine(uint32_t slot, uint32_t gen) {
    if (slot >= MAX_ENGINES || gen == 0) return NULL;
    MetalEngine *e = &g_engines[slot];
    if (!e->live || e->gen != gen) return NULL;
    return e;
}

int32_t blood_metal_comp_probe_caps(BloodMetalCaps *out) {
    if (!out) return BLOOD_METAL_ERR_INVALID;
    @autoreleasepool {
        id<MTLDevice> dev = MTLCreateSystemDefaultDevice();
        if (!dev) return BLOOD_METAL_ERR_NO_DEVICE;
        uint32_t fam = detect_apple_family(dev);
        memset(out, 0, sizeof(*out));
        out->max_width = 16384u;
        out->max_height = 16384u;
        out->supports_tile_shader = (fam >= 7u) ? 1u : 0u;
        out->preferred_tile_size = (fam >= 7u) ? 32u : 16u;
        out->supports_fp16 = 1u;
        out->supports_p010 = 1u;
        out->supports_lanczos3 = 1u;
        out->supports_key_alpha = 1u;
        out->apple_family = fam;
        return BLOOD_METAL_OK;
    }
}

int32_t blood_metal_comp_open(uint32_t max_inflight,
                              const uint8_t *metallib_path, size_t metallib_len,
                              const uint8_t *archive_path,  size_t archive_len,
                              uint32_t *out_slot, uint32_t *out_gen) {
    if (!out_slot || !out_gen || max_inflight == 0 || max_inflight > MAX_INFLIGHT) {
        return BLOOD_METAL_ERR_INVALID;
    }
    if (!metallib_path || metallib_len == 0) return BLOOD_METAL_ERR_SHADER;

    @autoreleasepool {
        id<MTLDevice> dev = MTLCreateSystemDefaultDevice();
        if (!dev) return BLOOD_METAL_ERR_NO_DEVICE;

        id<MTLCommandQueue> queue = [dev newCommandQueue];
        if (!queue) return BLOOD_METAL_ERR_NO_DEVICE;

        NSString *mlStr = [[NSString alloc] initWithBytes:metallib_path
                                                   length:metallib_len
                                                 encoding:NSUTF8StringEncoding];
        if (!mlStr) return BLOOD_METAL_ERR_SHADER;
        NSError *err = nil;
        id<MTLLibrary> lib = [dev newLibraryWithURL:[NSURL fileURLWithPath:mlStr] error:&err];
        if (!lib) return BLOOD_METAL_ERR_SHADER;

        os_unfair_lock_lock(&g_table_lock);
        uint32_t slot = MAX_ENGINES;
        for (uint32_t i = 0; i < MAX_ENGINES; i++) {
            if (!g_engines[i].live && g_engines[i].gen < UINT32_MAX - 1) {
                slot = i;
                break;
            }
        }
        if (slot >= MAX_ENGINES) {
            os_unfair_lock_unlock(&g_table_lock);
            return BLOOD_METAL_ERR_ENGINE;
        }
        MetalEngine *e = &g_engines[slot];
        e->gen++;
        e->live = 1;
        e->max_inflight = max_inflight;
        e->dev = dev;
        e->queue = queue;
        e->lib = lib;
        e->last_bank_version = blood_iosurf_bank_version();
        e->lru_clock = 0;
        e->frame_tick = 0;
        e->next_fence = 0;
        e->completed_watermark = 0;
        e->cmd_buffers_submitted = 0;
        e->pso_build_ns = 0;
        e->pso_archive_save_ns = 0;
        e->pso_warm_loaded = 0;
        e->tex_cache_evictions = 0;
        e->tex_cache_bytes = 0;
        atomic_store(&e->last_gpu_ns, 0);
        atomic_store(&e->gpu_errors, 0);
        atomic_store(&e->lost, 0);
        uint32_t gen = e->gen;
        os_unfair_lock_unlock(&g_table_lock);

        id<MTLBinaryArchive> loaded_archive = nil;
        id<MTLBinaryArchive> save_archive = nil;
        NSURL *archURL = nil;

        if (archive_path && archive_len > 0) {
            NSString *archStr = [[NSString alloc] initWithBytes:archive_path
                                                         length:archive_len
                                                       encoding:NSUTF8StringEncoding];
            if (archStr) {
                archURL = [NSURL fileURLWithPath:archStr];
                if ([[NSFileManager defaultManager] fileExistsAtPath:archStr]) {
                    MTLBinaryArchiveDescriptor *ad = [MTLBinaryArchiveDescriptor new];
                    ad.url = archURL;
                    loaded_archive = [dev newBinaryArchiveWithDescriptor:ad error:&err];
                    if (loaded_archive) e->pso_warm_loaded = 1u;
                }
                if (!loaded_archive) {
                    MTLBinaryArchiveDescriptor *sd = [MTLBinaryArchiveDescriptor new];
                    save_archive = [dev newBinaryArchiveWithDescriptor:sd error:&err];
                }
            }
        }

        uint64_t t0 = now_ns();
        bool ok = build_all_psos(e, loaded_archive, save_archive);
        uint64_t t1 = now_ns();
        e->pso_build_ns = (t1 >= t0) ? (t1 - t0) : 0;

        if (!ok) {
            blood_metal_comp_close(slot, gen);
            return BLOOD_METAL_ERR_SHADER;
        }

        if (save_archive && archURL) {
            uint64_t ts0 = now_ns();
            [save_archive serializeToURL:archURL error:&err];
            uint64_t ts1 = now_ns();
            e->pso_archive_save_ns = (ts1 >= ts0) ? (ts1 - ts0) : 0;
        }

        *out_slot = slot;
        *out_gen = gen;
        return BLOOD_METAL_OK;
    }
}

typedef struct {
    uint32_t width;
    uint32_t height;
    uint32_t filter;
    uint32_t transfer;
    __strong id<MTLTexture> tex;
} FrameScaleMemo;

typedef struct {
    CVPixelBufferRef *items;
    size_t count;
    size_t cap;
    CVPixelBufferRef stack[64];
} RetainedPbs;

static bool retain_pb(RetainedPbs *r, CVPixelBufferRef pb) {
    if (r->count == r->cap) {
        size_t next_cap = r->cap ? r->cap * 2 : 128;
        CVPixelBufferRef *next = (CVPixelBufferRef *)malloc(next_cap * sizeof(CVPixelBufferRef));
        if (!next) {
            CVPixelBufferRelease(pb);
            return false;
        }
        if (r->count) memcpy(next, r->items, r->count * sizeof(CVPixelBufferRef));
        if (r->items != r->stack) free(r->items);
        r->items = next;
        r->cap = next_cap;
    }
    r->items[r->count++] = pb;
    return true;
}

static void drain_inflight(MetalEngine *e) {
    for (unsigned j = 0; j < MAX_INFLIGHT; ++j) {
        InflightSlot *flight = &e->inflight[j];
        if (flight->cmd && !atomic_load(&flight->done)) [flight->cmd waitUntilCompleted];
    }
}

// Tracked textures on a single queue need no host wait for ordinary reuse.
// Drain old users on resize so growth cannot stack a pool per flight.
static bool prepare_filters(MetalEngine *e, const CanvasPool *pool) {
    bool drained = false;
    for (unsigned i = 0; i < 3; ++i) {
        uint32_t w = pool->width[i], h = pool->height[i];
        if (e->filters[i].width == w && e->filters[i].height == h) continue;
        if (e->filters[i] && !drained) {
            drain_inflight(e);
            drained = true;
        }
        e->filters[i] = nil;
        if (!w || !h) continue;
        MTLTextureDescriptor *td = [MTLTextureDescriptor texture2DDescriptorWithPixelFormat:MTLPixelFormatRGBA16Float
                                                                                     width:w height:h mipmapped:NO];
        td.storageMode = MTLStorageModePrivate;
        td.usage = MTLTextureUsageShaderRead | MTLTextureUsageRenderTarget;
        e->filters[i] = [e->dev newTextureWithDescriptor:td];
        if (!e->filters[i]) return false;
    }
    return true;
}

static bool prepare_delays(MetalEngine *e, const DelaySpec *delays, size_t delay_count) {
    bool drained = false;
    for (size_t i = 0; i < delay_count; ++i) {
        uint32_t s = delays[i].slot;
        if (s == 0 || s > MAX_DELAY_SLOTS) return false;
        uint32_t w = delays[i].width, h = delays[i].height;
        id<MTLTexture> cur = e->delays[s - 1];
        if (cur && cur.width == w && cur.height == h) continue;
        if (!cur && (!w || !h)) continue;
        if (cur && !drained) {
            drain_inflight(e);
            drained = true;
        }
        e->delays[s - 1] = nil;
        if (!w || !h) continue;
        MTLTextureDescriptor *td = [MTLTextureDescriptor texture2DDescriptorWithPixelFormat:MTLPixelFormatBGRA8Unorm
                                                                                     width:w height:h mipmapped:NO];
        td.storageMode = MTLStorageModePrivate;
        td.usage = MTLTextureUsageShaderRead | MTLTextureUsageRenderTarget;
        e->delays[s - 1] = [e->dev newTextureWithDescriptor:td];
        if (!e->delays[s - 1]) return false;
    }
    return true;
}

static bool encode_filter_pass(id<MTLCommandBuffer> cmd, id<MTLRenderPipelineState> pso,
                               id<MTLTexture> target, uint32_t w, uint32_t h,
                               const ShaderLayerUniforms *u, id<MTLTexture> t0, id<MTLTexture> t1,
                               id<MTLTexture> t2) {
    MTLRenderPassDescriptor *r = [MTLRenderPassDescriptor renderPassDescriptor];
    r.colorAttachments[0].texture = target;
    r.colorAttachments[0].loadAction = MTLLoadActionClear;
    r.colorAttachments[0].clearColor = MTLClearColorMake(0, 0, 0, 0);
    r.colorAttachments[0].storeAction = MTLStoreActionStore;
    r.renderTargetWidth = w;
    r.renderTargetHeight = h;
    id<MTLRenderCommandEncoder> enc = [cmd renderCommandEncoderWithDescriptor:r];
    if (!enc) return false;
    [enc setViewport:(MTLViewport){0, 0, w, h, 0, 1}];
    [enc setRenderPipelineState:pso];
    [enc setVertexBytes:u length:sizeof(*u) atIndex:0];
    [enc setFragmentBytes:u length:sizeof(*u) atIndex:0];
    if (t0) [enc setFragmentTexture:t0 atIndex:0];
    if (t1) [enc setFragmentTexture:t1 atIndex:1];
    if (t2) [enc setFragmentTexture:t2 atIndex:2];
    [enc drawPrimitives:MTLPrimitiveTypeTriangle vertexStart:0 vertexCount:6];
    [enc endEncoding];
    return true;
}

static bool resolve_surface_tex(MetalEngine *e, uint64_t token_bits, uint32_t kind,
                                RetainedPbs *retained, id<MTLTexture> *out0, id<MTLTexture> *out1) {
    CVPixelBufferRef pb = blood_iosurf_copy_pixel_buffer(token_bits);
    if (!pb) return false;
    if (!retain_pb(retained, pb)) return false;
    IOSurfaceRef surf = CVPixelBufferGetIOSurface(pb);
    if (!surf) return false;
    if (kind == 1u) {
        OSType cvf = CVPixelBufferGetPixelFormatType(pb);
        MTLPixelFormat mf = MTLPixelFormatBGRA8Unorm;
        if (cvf == kCVPixelFormatType_64RGBAHalf) mf = MTLPixelFormatRGBA16Float;
        else if (cvf == kCVPixelFormatType_32RGBA) mf = MTLPixelFormatRGBA8Unorm;
        else if (cvf == kCVPixelFormatType_OneComponent8) mf = MTLPixelFormatR8Unorm;
        *out0 = cached_iosurf_texture(e, token_bits, surf, 0, mf, 0);
        return *out0 != nil;
    } else if (kind == 2u) {
        *out0 = cached_iosurf_texture(e, token_bits, surf, 0, MTLPixelFormatR8Unorm, 0);
        *out1 = cached_iosurf_texture(e, token_bits, surf, 1, MTLPixelFormatRG8Unorm, 0);
        return *out0 != nil && *out1 != nil;
    } else {
        *out0 = cached_iosurf_texture(e, token_bits, surf, 0, MTLPixelFormatR16Unorm, 0);
        *out1 = cached_iosurf_texture(e, token_bits, surf, 1, MTLPixelFormatRG16Unorm, 0);
        return *out0 != nil && *out1 != nil;
    }
}

static id<MTLTexture> draw_filters(id<MTLCommandBuffer> cmd, MetalEngine *e, ShaderLayerUniforms source,
                                   const BloodMetalLayer *layer,
                                   id<MTLTexture> t0, id<MTLTexture> t1,
                                   id<MTLTexture> mt0, id<MTLTexture> mt1,
                                   const CanvasPass *passes, size_t count,
                                   RetainedPbs *retained) {
    id<MTLTexture> input = nil;
    for (size_t i = 0; i < count; ++i) {
        const CanvasPass *p = &passes[i];
        if (p->target >= 3 || p->base >= 3) return nil;
        id<MTLTexture> target = e->filters[p->target];
        if (!target || p->width > target.width || p->height > target.height) return nil;
        bool decode_mask = i > 0 && p->op[0][0] == 21.0f;
        ShaderLayerUniforms u = source;
        u.dst_px[0] = u.dst_px[1] = 0;
        u.dst_px[2] = u.canvas_px[0] = p->width;
        u.dst_px[3] = u.canvas_px[1] = p->height;
        u.src_uv[0] = u.src_uv[1] = 0;
        u.src_uv[2] = u.src_uv[3] = u.opacity = 1;
        u.corner_radius = u.rotation_rad = 0;
        id<MTLTexture> s0 = t0;
        id<MTLTexture> s1 = t1;
        id<MTLTexture> s2 = nil;
        int ordered = 0;
        if (decode_mask) {
            if (!mt0 || layer->mask_kind < 1u || layer->mask_kind > 3u) return nil;
            u.kind = layer->mask_kind;
            u.matrix = layer->mask_matrix;
            u.range = layer->mask_range;
            u.src_uv[0] = layer->mask_u;
            u.src_uv[1] = layer->mask_v;
            u.src_uv[2] = layer->mask_uw;
            u.src_uv[3] = layer->mask_vh;
            u.fx.flags = 0u;
            s0 = mt0;
            s1 = mt1;
            ordered = 0;
        } else if (i == 0) {
            u.fx.flags = source.fx.flags & (64u | 8192u);
            ordered = 0;
        } else {
            u.fx.flags = 4096u;
            memcpy(u.fx.stage, p->op, sizeof(p->op));
            if (p->op[0][0] == 13.0f) {
                if (!input || input == target) return nil;
                if (p->delay_write > 0u) {
                    if (p->delay_write > MAX_DELAY_SLOTS) return nil;
                    id<MTLTexture> wtex = e->delays[p->delay_write - 1];
                    if (!wtex || p->width > wtex.width || p->height > wtex.height) return nil;
                    if (!encode_filter_pass(cmd, e->pso_layer[1][0][1], wtex, p->width, p->height, &u, input, nil, nil))
                        return nil;
                }
                if (p->delay_read == 0u && p->op[0][3] == 1.0f && p->op[1][3] != 2.0f) {
                    /* Active temporal item with no buffered frame: clear transparent, never leak live. */
                    MTLRenderPassDescriptor *cr = [MTLRenderPassDescriptor renderPassDescriptor];
                    cr.colorAttachments[0].texture = target;
                    cr.colorAttachments[0].loadAction = MTLLoadActionClear;
                    cr.colorAttachments[0].clearColor = MTLClearColorMake(0, 0, 0, 0);
                    cr.colorAttachments[0].storeAction = MTLStoreActionStore;
                    cr.renderTargetWidth = p->width;
                    cr.renderTargetHeight = p->height;
                    id<MTLRenderCommandEncoder> cenc = [cmd renderCommandEncoderWithDescriptor:cr];
                    if (!cenc) return nil;
                    [cenc endEncoding];
                } else {
                    id<MTLTexture> rtex = input;
                    if (p->delay_read > 0u) {
                        if (p->delay_read > MAX_DELAY_SLOTS) return nil;
                        rtex = e->delays[p->delay_read - 1];
                        if (!rtex || rtex.width == 0 || rtex.height == 0) return nil;
                        if (rtex.width != p->width || rtex.height != p->height) {
                            /* Resample a held frame whose source resized using bilinear scale (opcode 7). */
                            memset(u.fx.stage, 0, sizeof(u.fx.stage));
                            u.fx.stage[0][0] = 7.0f;
                            u.fx.stage[0][1] = (float)rtex.width;
                            u.fx.stage[0][2] = (float)rtex.height;
                            u.fx.stage[0][3] = 1.0f;
                            u.fx.stage[1][0] = (float)p->width;
                            u.fx.stage[1][1] = (float)p->height;
                            u.fx.stage[1][2] = 1.0f;
                        }
                    }
                    if (!encode_filter_pass(cmd, e->pso_layer[0][0][1], target, p->width, p->height, &u, rtex, nil, nil))
                        return nil;
                }
                input = target;
                continue;
            }
            s0 = input;
            if (p->aux_token != 0ull) {
                CVPixelBufferRef apb = blood_iosurf_copy_pixel_buffer(p->aux_token);
                if (!apb) return nil;
                if (!retain_pb(retained, apb)) return nil;
                IOSurfaceRef asurf = CVPixelBufferGetIOSurface(apb);
                if (!asurf) return nil;
                OSType cvf = CVPixelBufferGetPixelFormatType(apb);
                MTLPixelFormat mf = MTLPixelFormatBGRA8Unorm;
                if (cvf == kCVPixelFormatType_32RGBA) mf = MTLPixelFormatRGBA8Unorm;
                else if (cvf == kCVPixelFormatType_64RGBAHalf) mf = MTLPixelFormatRGBA16Float;
                s1 = cached_iosurf_texture(e, p->aux_token, asurf, 0, mf, 0);
                if (!s1 || p->aux_width > s1.width || p->aux_height > s1.height) return nil;
                s2 = e->filters[p->base];
                if (!s2 || s2 == target) return nil;
            } else {
                s1 = e->filters[p->base];
            }
            if (!s0 || !s1 || s0 == target || s1 == target) return nil;
            ordered = 1;
        }
        if (!encode_filter_pass(cmd, e->pso_layer[0][0][ordered], target, p->width, p->height, &u, s0, s1, s2))
            return nil;
        if (!decode_mask) input = target;
    }
    return input;
}

static id<MTLRenderCommandEncoder> encode_layers(id<MTLCommandBuffer> cmd, MTLRenderPassDescriptor *rpd,
                          MetalEngine *e,
                          int inter_idx,
                          const BloodMetalPlanHeader *hdr,
                          const BloodMetalLayer *layers,
                          size_t layer_count, const CanvasPass *stages, size_t stage_count,
                          RetainedPbs *retained) {
    float sx = (float)hdr->render_width / (float)(hdr->logical_width ? hdr->logical_width : 1u);
    float sy = (float)hdr->render_height / (float)(hdr->logical_height ? hdr->logical_height : 1u);
    float sr = (sx < sy) ? sx : sy;

    id<MTLRenderCommandEncoder> enc = nil;
    size_t next = 0;
    for (size_t i = 0; i < layer_count; i++) {
        const BloodMetalLayer *l = &layers[i];
        size_t first = next;
        while (next < stage_count && stages[next].layer == i) ++next;
        if (((l->fx.flags & 1024u) != 0u) != (first != next)) {
            [enc endEncoding];
            return nil;
        }
        id<MTLTexture> t0 = nil;
        id<MTLTexture> t1 = nil;
        id<MTLTexture> mt0 = nil;
        id<MTLTexture> mt1 = nil;

        if (l->kind == 1u || l->kind == 2u || l->kind == 3u) {
            if (!resolve_surface_tex(e, l->token_bits, l->kind, retained, &t0, &t1))
                continue;
        }
        if (l->mask_kind == 1u || l->mask_kind == 2u || l->mask_kind == 3u) {
            if (!resolve_surface_tex(e, l->mask_token, l->mask_kind, retained, &mt0, &mt1))
                continue;
        }

        ShaderLayerUniforms u;
        memset(&u, 0, sizeof(u));
        u.dst_px[0] = l->dst_x * sx;
        u.dst_px[1] = l->dst_y * sy;
        u.dst_px[2] = l->dst_w * sx;
        u.dst_px[3] = l->dst_h * sy;
        u.src_uv[0] = l->src_u;
        u.src_uv[1] = l->src_v;
        u.src_uv[2] = l->src_uw;
        u.src_uv[3] = l->src_vh;
        u.solid_rgba[0] = l->r;
        u.solid_rgba[1] = l->g;
        u.solid_rgba[2] = l->b;
        u.solid_rgba[3] = l->a;
        u.canvas_px[0] = (float)hdr->render_width;
        u.canvas_px[1] = (float)hdr->render_height;
        u.corner_radius = l->corner_radius * sr;
        u.opacity = l->opacity;
        u.rotation_rad = l->rotation_rad;
        u.kind = l->kind;
        u.matrix = l->matrix;
        u.range = l->range;
        u.frame_lo = (uint32_t)(l->frame_index & 0xFFFFFFFFull);
        u.frame_hi = (uint32_t)(l->frame_index >> 32);
        u.seed = l->seed;
        u.filter_tag = l->filter_tag;
        u.fx = l->fx;
        u.fx.width *= sr;
        u.fx.offset_x *= sx;
        u.fx.offset_y *= sy;
        if (u.fx.flags & 512u) for (int j = 0; j < 4; ++j) u.fx.corners[j] *= sr;

        if (first != next) {
            // Finish blending earlier layers before reusing their scratch.
            // Only a stored canvas can be resumed; tile plans have no filters.
            if (enc) {
                [enc endEncoding];
                enc = nil;
                rpd.colorAttachments[0].loadAction = MTLLoadActionLoad;
            }
            t0 = draw_filters(cmd, e, u, l, t0, t1, mt0, mt1, stages + first, next - first, retained);
            if (!t0) return nil;
            t1 = t0;
        }
        if (!enc) enc = [cmd renderCommandEncoderWithDescriptor:rpd];
        if (!enc) return nil;
        [enc setRenderPipelineState:e->pso_layer[inter_idx][l->blend][(l->fx.flags & 1024u) != 0u]];
        [enc setVertexBytes:&u length:sizeof(u) atIndex:0];
        [enc setFragmentBytes:&u length:sizeof(u) atIndex:0];
        if (t0) [enc setFragmentTexture:t0 atIndex:0];
        if (t1) [enc setFragmentTexture:t1 atIndex:1];
        [enc drawPrimitives:MTLPrimitiveTypeTriangle vertexStart:0 vertexCount:6];
    }
    return enc ? enc : [cmd renderCommandEncoderWithDescriptor:rpd];
}

static int32_t classify_cmd_error(id<MTLCommandBuffer> cb) {
    NSError *err = cb ? cb.error : nil;
    if (err != nil && [err.domain isEqualToString:MTLCommandBufferErrorDomain]) {
        NSInteger code = err.code;
        if (code == MTLCommandBufferErrorDeviceRemoved ||
            code == MTLCommandBufferErrorTimeout ||
            code == MTLCommandBufferErrorAccessRevoked) {
            return BLOOD_METAL_ERR_DEVICE_LOST;
        }
    }
    return BLOOD_METAL_ERR_GPU;
}

int32_t blood_metal_comp_execute(uint32_t slot, uint32_t gen,
                                 const BloodMetalPlanHeader *hdr,
                                 const BloodMetalLayer *layers, size_t layer_count,
                                 const CanvasPool *pool, const CanvasPass *stages, size_t stage_count,
                                 const DelaySpec *delays, size_t delay_count,
                                 const BloodMetalOutput *outputs, size_t output_count,
                                 uint64_t *out_fence, uint64_t *out_gpu_ns) {
    if (!pool || (stage_count && (!stages || !hdr || hdr->path != 3u)) || (delay_count && !delays)) return BLOOD_METAL_ERR_INVALID;
    if (!hdr || !out_fence || !out_gpu_ns || (layer_count && !layers)) return BLOOD_METAL_ERR_INVALID;
    if (layer_count > MAX_LAYERS || output_count > MAX_OUTPUTS) return BLOOD_METAL_ERR_INVALID;
    for (size_t i = 0; i < layer_count; ++i) {
        if (layers[i].blend >= 7u) return BLOOD_METAL_ERR_INVALID;
    }

    os_unfair_lock_lock(&g_table_lock);
    MetalEngine *e = lookup_engine(slot, gen);
    os_unfair_lock_unlock(&g_table_lock);
    if (!e) return BLOOD_METAL_ERR_ENGINE;

    os_unfair_lock_lock(&e->lock);
    if (!e->live || e->gen != gen) {
        os_unfair_lock_unlock(&e->lock);
        return BLOOD_METAL_ERR_ENGINE;
    }
    if (atomic_load(&e->lost) != 0) {
        os_unfair_lock_unlock(&e->lock);
        return BLOOD_METAL_ERR_DEVICE_LOST;
    }

    @autoreleasepool {
        if (!prepare_filters(e, pool) || !prepare_delays(e, delays, delay_count)) {
            os_unfair_lock_unlock(&e->lock);
            return BLOOD_METAL_ERR_GPU;
        }
        /* Invalidate and prune before the SkipStatic / all-Passthrough early
         * return so retained IOSurfaces from closed clips are still released. */
        uint64_t cur_bank_ver = blood_iosurf_bank_version();
        if (cur_bank_ver != e->last_bank_version) {
            clear_tex_cache(e);
            e->last_bank_version = cur_bank_ver;
        }
        e->frame_tick++;
        prune_tex_cache(e);
    }

    /* Zero-GPU paths (SkipStatic or all-Passthrough): 0 command buffers, no AGX render set! */
    if (hdr->path == 0u || hdr->path == 1u) {
        e->next_fence++;
        uint64_t f = e->next_fence;
        e->completed_watermark = f;
        *out_fence = f;
        *out_gpu_ns = 0;
        os_unfair_lock_unlock(&e->lock);
        return BLOOD_METAL_OK;
    }

    if (hdr->render_width == 0 || hdr->render_height == 0 || output_count == 0 || !outputs) {
        os_unfair_lock_unlock(&e->lock);
        return BLOOD_METAL_ERR_INVALID;
    }

    @autoreleasepool {
        RetainedPbs retained = { .items = NULL, .count = 0, .cap = 64 };
        retained.items = retained.stack;
        int32_t rc = BLOOD_METAL_OK;
        id<MTLCommandBuffer> old_cmd = nil;

        MTLPixelFormat inter_fmt = intermediate_mtl_fmt(hdr->intermediate_format);
        int inter_idx = intermediate_idx(hdr->intermediate_format);

        id<MTLCommandBuffer> cmd = [e->queue commandBuffer];
        if (!cmd) {
            rc = BLOOD_METAL_ERR_GPU;
            goto done_unlock;
        }

        if (hdr->path == 2u) {
            if (!e->pso_tile[inter_idx]) { rc = BLOOD_METAL_ERR_FORMAT; goto done_unlock; }
            /* Path A: TBDR Memoryless Canvas + 32x32 (or 16x16) Tile Shader -> single YUV output */
            const BloodMetalOutput *target = NULL;
            for (size_t i = 0; i < output_count; i++) {
                if (outputs[i].route != 0u) { target = &outputs[i]; break; }
            }
            if (!target || (target->format != 3u && target->format != 4u)) {
                rc = BLOOD_METAL_ERR_FORMAT;
                goto done_unlock;
            }
            CVPixelBufferRef dst_pb = blood_iosurf_copy_pixel_buffer(target->target_token);
            if (!dst_pb) { rc = BLOOD_METAL_ERR_SURFACE; goto done_unlock; }
            if (!retain_pb(&retained, dst_pb)) { rc = BLOOD_METAL_ERR_GPU; goto done_unlock; }
            IOSurfaceRef dst_surf = CVPixelBufferGetIOSurface(dst_pb);
            if (!dst_surf) { rc = BLOOD_METAL_ERR_SURFACE; goto done_unlock; }

            uint32_t is_10bit = (target->format == 4u) ? 1u : 0u;
            id<MTLTexture> outY  = cached_iosurf_texture(e, target->target_token, dst_surf, 0,
                                                         is_10bit ? MTLPixelFormatR16Unorm : MTLPixelFormatR8Unorm, 2);
            id<MTLTexture> outUV = cached_iosurf_texture(e, target->target_token, dst_surf, 1,
                                                         is_10bit ? MTLPixelFormatRG16Unorm : MTLPixelFormatRG8Unorm, 2);
            id<MTLTexture> canvas = ensure_memoryless_canvas(e, hdr->render_width, hdr->render_height, inter_fmt);
            if (!outY || !outUV || !canvas) { rc = BLOOD_METAL_ERR_SURFACE; goto done_unlock; }

            uint32_t ts = (hdr->tile_size == 32u) ? 32u : 16u;
            MTLRenderPassDescriptor *rpd = [MTLRenderPassDescriptor renderPassDescriptor];
            rpd.colorAttachments[0].texture = canvas;
            rpd.colorAttachments[0].loadAction = MTLLoadActionClear;
            rpd.colorAttachments[0].clearColor = MTLClearColorMake(hdr->bg_r, hdr->bg_g, hdr->bg_b, hdr->bg_a);
            rpd.colorAttachments[0].storeAction = MTLStoreActionDontCare;
            rpd.tileWidth = ts;
            rpd.tileHeight = ts;
            /* Leave imageblockSampleLength = 0 for implicit imageblock layout! */

            id<MTLRenderCommandEncoder> enc = encode_layers(cmd, rpd, e, inter_idx, hdr, layers, layer_count,
                stages, stage_count, &retained);
            if (!enc) { rc = BLOOD_METAL_ERR_GPU; goto done_unlock; }

            ShaderPackParams pp = {
                hdr->render_width, hdr->render_height,
                target->matrix, target->range, 1u, is_10bit, target->key_fill, 0u
            };
            [enc setRenderPipelineState:e->pso_tile[inter_idx]];
            [enc setTileTexture:outY atIndex:0];
            [enc setTileTexture:outUV atIndex:1];
            [enc setTileBytes:&pp length:sizeof(pp) atIndex:0];
            [enc dispatchThreadsPerTile:MTLSizeMake(ts, ts, 1)];
            [enc endEncoding];
        } else {
            /* Path B-RT: 100% Render-Pass-Only Multi-Scale Output Pyramid (ZERO compute encoders!) */
            id<MTLTexture> canvas = nil;
            if (hdr->direct_output_idx != 0xFFFFFFFFu && hdr->direct_output_idx < output_count) {
                const BloodMetalOutput *direct_out = &outputs[hdr->direct_output_idx];
                CVPixelBufferRef dpb = blood_iosurf_copy_pixel_buffer(direct_out->target_token);
                if (!dpb) { rc = BLOOD_METAL_ERR_SURFACE; goto done_unlock; }
                if (!retain_pb(&retained, dpb)) { rc = BLOOD_METAL_ERR_GPU; goto done_unlock; }
                IOSurfaceRef dsurf = CVPixelBufferGetIOSurface(dpb);
                if (!dsurf) { rc = BLOOD_METAL_ERR_SURFACE; goto done_unlock; }
                canvas = cached_iosurf_texture(e, direct_out->target_token, dsurf, 0, inter_fmt, 3);
            } else {
                canvas = ensure_private_canvas(e, hdr->render_width, hdr->render_height, inter_fmt);
            }
            if (!canvas) { rc = BLOOD_METAL_ERR_SURFACE; goto done_unlock; }

            /* Pass 0: Composite all layers onto canvas */
            MTLRenderPassDescriptor *rpd = [MTLRenderPassDescriptor renderPassDescriptor];
            rpd.colorAttachments[0].texture = canvas;
            rpd.colorAttachments[0].loadAction = MTLLoadActionClear;
            rpd.colorAttachments[0].clearColor = MTLClearColorMake(hdr->bg_r, hdr->bg_g, hdr->bg_b, hdr->bg_a);
            rpd.colorAttachments[0].storeAction = MTLStoreActionStore;

            id<MTLRenderCommandEncoder> enc = encode_layers(cmd, rpd, e, inter_idx, hdr, layers, layer_count,
                stages, stage_count, &retained);
            if (!enc) { rc = BLOOD_METAL_ERR_GPU; goto done_unlock; }
            [enc endEncoding];

            /* Pyramid scale memo for this command buffer: shared across same-size outputs! */
            FrameScaleMemo memos[MAX_FRAME_SCALES];
            size_t memo_count = 0;

            for (size_t i = 0; i < output_count; i++) {
                const BloodMetalOutput *out = &outputs[i];
                if (out->route == 0u || out->route == 1u) continue; /* Passthrough or DirectCanvas done */

                id<MTLTexture> src_tex = canvas;
                if (out->width != hdr->render_width || out->height != hdr->render_height) {
                    id<MTLTexture> found = nil;
                    for (size_t m = 0; m < memo_count; m++) {
                        if (memos[m].width == out->width && memos[m].height == out->height &&
                            memos[m].filter == out->scale_filter && memos[m].transfer == out->transfer) {
                            found = memos[m].tex;
                            break;
                        }
                    }
                    if (!found) {
                        found = ensure_scale_scratch(e, out->width, out->height, inter_fmt);
                        if (!found) { rc = BLOOD_METAL_ERR_SURFACE; goto done_unlock; }
                        MTLRenderPassDescriptor *srpd = [MTLRenderPassDescriptor renderPassDescriptor];
                        srpd.colorAttachments[0].texture = found;
                        srpd.colorAttachments[0].loadAction = MTLLoadActionDontCare;
                        srpd.colorAttachments[0].storeAction = MTLStoreActionStore;
                        id<MTLRenderCommandEncoder> senc = [cmd renderCommandEncoderWithDescriptor:srpd];
                        ShaderScaleParams sp = {
                            hdr->render_width, hdr->render_height,
                            out->width, out->height,
                            out->scale_filter, out->transfer, 0u, 0u
                        };
                        [senc setRenderPipelineState:e->pso_scale[inter_idx]];
                        [senc setFragmentTexture:canvas atIndex:0];
                        [senc setFragmentBytes:&sp length:sizeof(sp) atIndex:0];
                        [senc drawPrimitives:MTLPrimitiveTypeTriangle vertexStart:0 vertexCount:3];
                        [senc endEncoding];
                        if (memo_count < MAX_FRAME_SCALES) {
                            memos[memo_count].width = out->width;
                            memos[memo_count].height = out->height;
                            memos[memo_count].filter = out->scale_filter;
                            memos[memo_count].transfer = out->transfer;
                            memos[memo_count].tex = found;
                            memo_count++;
                        }
                    }
                    src_tex = found;
                }

                CVPixelBufferRef dst_pb = blood_iosurf_copy_pixel_buffer(out->target_token);
                if (!dst_pb) { rc = BLOOD_METAL_ERR_SURFACE; goto done_unlock; }
                if (!retain_pb(&retained, dst_pb)) { rc = BLOOD_METAL_ERR_SURFACE; goto done_unlock; }
                IOSurfaceRef dst_surf = CVPixelBufferGetIOSurface(dst_pb);
                if (!dst_surf) { rc = BLOOD_METAL_ERR_SURFACE; goto done_unlock; }

                if (out->format == 3u || out->format == 4u) {
                    /* NV12 or P010: two ColorAttachment-only render passes (Y + UV) */
                    uint32_t is_10bit = (out->format == 4u) ? 1u : 0u;
                    id<MTLTexture> outY  = cached_iosurf_texture(e, out->target_token, dst_surf, 0,
                                                                 is_10bit ? MTLPixelFormatR16Unorm : MTLPixelFormatR8Unorm, 1);
                    id<MTLTexture> outUV = cached_iosurf_texture(e, out->target_token, dst_surf, 1,
                                                                 is_10bit ? MTLPixelFormatRG16Unorm : MTLPixelFormatRG8Unorm, 1);
                    if (!outY || !outUV) { rc = BLOOD_METAL_ERR_SURFACE; goto done_unlock; }

                    ShaderPackParams pp = {
                        out->width, out->height,
                        out->matrix, out->range, out->chroma_site,
                        is_10bit, out->key_fill, 0u
                    };

                    MTLRenderPassDescriptor *ry = [MTLRenderPassDescriptor renderPassDescriptor];
                    ry.colorAttachments[0].texture = outY;
                    ry.colorAttachments[0].loadAction = MTLLoadActionDontCare;
                    ry.colorAttachments[0].storeAction = MTLStoreActionStore;
                    id<MTLRenderCommandEncoder> ey = [cmd renderCommandEncoderWithDescriptor:ry];
                    [ey setRenderPipelineState:e->pso_pack_y[is_10bit]];
                    [ey setFragmentTexture:src_tex atIndex:0];
                    [ey setFragmentBytes:&pp length:sizeof(pp) atIndex:0];
                    [ey drawPrimitives:MTLPrimitiveTypeTriangle vertexStart:0 vertexCount:3];
                    [ey endEncoding];

                    MTLRenderPassDescriptor *ruv = [MTLRenderPassDescriptor renderPassDescriptor];
                    ruv.colorAttachments[0].texture = outUV;
                    ruv.colorAttachments[0].loadAction = MTLLoadActionDontCare;
                    ruv.colorAttachments[0].storeAction = MTLStoreActionStore;
                    id<MTLRenderCommandEncoder> euv = [cmd renderCommandEncoderWithDescriptor:ruv];
                    [euv setRenderPipelineState:e->pso_pack_uv[is_10bit]];
                    [euv setFragmentTexture:src_tex atIndex:0];
                    [euv setFragmentBytes:&pp length:sizeof(pp) atIndex:0];
                    [euv drawPrimitives:MTLPrimitiveTypeTriangle vertexStart:0 vertexCount:3];
                    [euv endEncoding];
                } else {
                    int pso_idx = -1;
                    MTLPixelFormat mf = rgb_output_mtl_fmt(out->format, &pso_idx);
                    if (pso_idx < 0) { rc = BLOOD_METAL_ERR_FORMAT; goto done_unlock; }
                    id<MTLTexture> outTex = cached_iosurf_texture(e, out->target_token, dst_surf, 0, mf, 1);
                    if (!outTex) { rc = BLOOD_METAL_ERR_SURFACE; goto done_unlock; }

                    ShaderPackParams pp = {
                        out->width, out->height,
                        out->matrix, out->range, out->chroma_site,
                        0u, out->key_fill, 0u
                    };
                    MTLRenderPassDescriptor *rrgb = [MTLRenderPassDescriptor renderPassDescriptor];
                    rrgb.colorAttachments[0].texture = outTex;
                    rrgb.colorAttachments[0].loadAction = MTLLoadActionDontCare;
                    rrgb.colorAttachments[0].storeAction = MTLStoreActionStore;
                    id<MTLRenderCommandEncoder> ergb = [cmd renderCommandEncoderWithDescriptor:rrgb];
                    [ergb setRenderPipelineState:e->pso_pack_rgb[pso_idx]];
                    [ergb setFragmentTexture:src_tex atIndex:0];
                    [ergb setFragmentBytes:&pp length:sizeof(pp) atIndex:0];
                    [ergb drawPrimitives:MTLPrimitiveTypeTriangle vertexStart:0 vertexCount:3];
                    [ergb endEncoding];
                }
            }
        }

        e->next_fence++;
        uint64_t fence = e->next_fence;
        uint32_t ring_idx = (uint32_t)(fence % MAX_INFLIGHT);
        InflightSlot *is = &e->inflight[ring_idx];
        if (is->cmd && atomic_load(&is->done) == 0) {
            old_cmd = is->cmd;
        }
        if (old_cmd) {
            os_unfair_lock_unlock(&e->lock);
            [old_cmd waitUntilCompleted];
            os_unfair_lock_lock(&e->lock);
        }

        is->fence = fence;
        is->cmd = cmd;
        atomic_store(&is->done, 0);
        atomic_store(&is->err, 0);
        atomic_store(&is->gpu_ns, 0);

        /* Transfer retained CVPixelBuffers into completion handler so IOSurfaces stay pinned until GPU finishes! */
        size_t cap_n = retained.count;
        CVPixelBufferRef *pb_copy = NULL;
        if (cap_n > 0) {
            if (retained.items != retained.stack) {
                pb_copy = retained.items;
                retained.items = retained.stack;
                retained.count = 0;
            } else {
                pb_copy = (CVPixelBufferRef *)malloc(cap_n * sizeof(CVPixelBufferRef));
                if (pb_copy) {
                    memcpy(pb_copy, retained.items, cap_n * sizeof(CVPixelBufferRef));
                    retained.count = 0; /* ownership transferred */
                }
            }
        }

        MetalEngine *eng_ptr = e;
        InflightSlot *slot_ptr = is;
        [cmd addCompletedHandler:^(id<MTLCommandBuffer> cb) {
            if (cb.status != MTLCommandBufferStatusCompleted || cb.error != nil) {
                int32_t code = classify_cmd_error(cb);
                if (code == BLOOD_METAL_ERR_DEVICE_LOST) atomic_store(&eng_ptr->lost, 1);
                atomic_store(&slot_ptr->err, code);
                atomic_fetch_add(&eng_ptr->gpu_errors, 1);
            } else {
                double dur = cb.GPUEndTime - cb.GPUStartTime;
                uint64_t gns = (dur > 0.0) ? (uint64_t)(dur * 1e9) : 0ull;
                atomic_store(&slot_ptr->gpu_ns, gns);
                atomic_store(&eng_ptr->last_gpu_ns, gns);
            }
            atomic_store(&slot_ptr->done, 1);
            if (pb_copy) {
                for (size_t k = 0; k < cap_n; k++) {
                    if (pb_copy[k]) CVPixelBufferRelease(pb_copy[k]);
                }
                free(pb_copy);
            }
        }];

        e->cmd_buffers_submitted++;
        [cmd commit];

        *out_fence = fence;
        *out_gpu_ns = atomic_load(&e->last_gpu_ns);

    done_unlock:
        for (size_t k = 0; k < retained.count; k++) {
            if (retained.items[k]) CVPixelBufferRelease(retained.items[k]);
        }
        if (retained.items != retained.stack) free(retained.items);
        os_unfair_lock_unlock(&e->lock);
        return rc;
    }
}

int32_t blood_metal_comp_poll_fence(uint32_t slot, uint32_t gen,
                                    uint64_t fence, uint32_t *out_done) {
    if (!out_done) return BLOOD_METAL_ERR_INVALID;
    os_unfair_lock_lock(&g_table_lock);
    MetalEngine *e = lookup_engine(slot, gen);
    os_unfair_lock_unlock(&g_table_lock);
    if (!e) return BLOOD_METAL_ERR_ENGINE;

    os_unfair_lock_lock(&e->lock);
    if (!e->live || e->gen != gen) {
        os_unfair_lock_unlock(&e->lock);
        return BLOOD_METAL_ERR_ENGINE;
    }
    if (fence == 0 || fence <= e->completed_watermark) {
        *out_done = 1u;
        os_unfair_lock_unlock(&e->lock);
        return BLOOD_METAL_OK;
    }
    if (fence > e->next_fence) {
        os_unfair_lock_unlock(&e->lock);
        return BLOOD_METAL_ERR_INVALID;
    }
    InflightSlot *is = &e->inflight[fence % MAX_INFLIGHT];
    if (is->fence != fence) {
        *out_done = 1u;
        os_unfair_lock_unlock(&e->lock);
        return BLOOD_METAL_OK;
    }
    bool handler_done = (atomic_load(&is->done) != 0);
    bool done = handler_done ||
                (is->cmd != nil && is->cmd.status >= MTLCommandBufferStatusCompleted);
    int32_t err = atomic_load(&is->err);
    if (done && err == 0 && is->cmd != nil &&
        (is->cmd.status != MTLCommandBufferStatusCompleted || is->cmd.error != nil)) {
        err = classify_cmd_error(is->cmd);
        if (err == BLOOD_METAL_ERR_DEVICE_LOST) atomic_store(&e->lost, 1);
    }
    if (done) {
        if (fence > e->completed_watermark) e->completed_watermark = fence;
        /* Keep is->cmd until addCompletedHandler finishes so close() waits on
         * it before allowing this engine slot to be reused. */
        if (handler_done) is->cmd = nil;
    }
    bool lost = atomic_load(&e->lost) != 0;
    *out_done = done ? 1u : 0u;
    os_unfair_lock_unlock(&e->lock);
    if (done && err != 0) return err;
    return lost ? BLOOD_METAL_ERR_DEVICE_LOST : BLOOD_METAL_OK;
}

int32_t blood_metal_comp_wait_fence(uint32_t slot, uint32_t gen, uint64_t fence) {
    os_unfair_lock_lock(&g_table_lock);
    MetalEngine *e = lookup_engine(slot, gen);
    os_unfair_lock_unlock(&g_table_lock);
    if (!e) return BLOOD_METAL_ERR_ENGINE;

    id<MTLCommandBuffer> cmd = nil;
    os_unfair_lock_lock(&e->lock);
    if (!e->live || e->gen != gen) {
        os_unfair_lock_unlock(&e->lock);
        return BLOOD_METAL_ERR_ENGINE;
    }
    if (fence == 0 || fence <= e->completed_watermark) {
        os_unfair_lock_unlock(&e->lock);
        return BLOOD_METAL_OK;
    }
    if (fence > e->next_fence) {
        os_unfair_lock_unlock(&e->lock);
        return BLOOD_METAL_ERR_INVALID;
    }
    InflightSlot *is = &e->inflight[fence % MAX_INFLIGHT];
    if (is->fence == fence) cmd = is->cmd;
    os_unfair_lock_unlock(&e->lock);

    if (cmd) {
        [cmd waitUntilCompleted];
    }

    os_unfair_lock_lock(&e->lock);
    int32_t rc = BLOOD_METAL_OK;
    if (e->live && e->gen == gen) {
        InflightSlot *is2 = &e->inflight[fence % MAX_INFLIGHT];
        if (is2->fence == fence) {
            if (cmd && (cmd.status != MTLCommandBufferStatusCompleted || cmd.error != nil)) {
                rc = classify_cmd_error(cmd);
                if (rc == BLOOD_METAL_ERR_DEVICE_LOST) atomic_store(&e->lost, 1);
            } else if (cmd) {
                double dur = cmd.GPUEndTime - cmd.GPUStartTime;
                uint64_t gns = (dur > 0.0) ? (uint64_t)(dur * 1e9) : 0ull;
                if (gns > 0) atomic_store(&e->last_gpu_ns, gns);
            }
            is2->cmd = nil;
        }
        if (fence > e->completed_watermark) e->completed_watermark = fence;
    }
    os_unfair_lock_unlock(&e->lock);
    return rc;
}

int32_t blood_metal_comp_close(uint32_t slot, uint32_t gen) {
    os_unfair_lock_lock(&g_table_lock);
    MetalEngine *e = lookup_engine(slot, gen);
    if (!e) {
        os_unfair_lock_unlock(&g_table_lock);
        return BLOOD_METAL_ERR_ENGINE;
    }
    os_unfair_lock_lock(&e->lock);
    e->gen++;
    os_unfair_lock_unlock(&g_table_lock);

    @autoreleasepool {
        for (int i = 0; i < MAX_INFLIGHT; i++) {
            if (e->inflight[i].cmd) {
                [e->inflight[i].cmd waitUntilCompleted];
                e->inflight[i].cmd = nil;
            }
        }
        clear_tex_cache(e);
        for (int i = 0; i < SCALE_CACHE_CAP; i++) {
            e->scale_scratch[i].tex = nil;
            e->scale_scratch[i].width = 0;
            e->scale_scratch[i].height = 0;
        }
        for (int i = 0; i < 3; ++i) e->filters[i] = nil;
        for (int i = 0; i < MAX_DELAY_SLOTS; ++i) e->delays[i] = nil;
        e->canvas_private = nil;
        e->canvas_memoryless = nil;
        for (int f = 0; f < 2; f++) {
            for (int b = 0; b < 7; b++) {
                for (int i = 0; i < 2; ++i) e->pso_layer[f][b][i] = nil;
            }
            e->pso_tile[f] = nil;
            e->pso_scale[f] = nil;
            e->pso_pack_y[f] = nil;
            e->pso_pack_uv[f] = nil;
        }
        for (int k = 0; k < 4; k++) e->pso_pack_rgb[k] = nil;
        e->lib = nil;
        e->queue = nil;
        e->dev = nil;
    }
    os_unfair_lock_unlock(&e->lock);
    os_unfair_lock_lock(&g_table_lock);
    e->live = 0;
    os_unfair_lock_unlock(&g_table_lock);
    return BLOOD_METAL_OK;
}

int32_t blood_metal_comp_last_stats(uint32_t slot, uint32_t gen, BloodMetalStats *out) {
    if (!out) return BLOOD_METAL_ERR_INVALID;
    os_unfair_lock_lock(&g_table_lock);
    MetalEngine *e = lookup_engine(slot, gen);
    os_unfair_lock_unlock(&g_table_lock);
    if (!e) return BLOOD_METAL_ERR_ENGINE;

    os_unfair_lock_lock(&e->lock);
    if (!e->live || e->gen != gen) {
        os_unfair_lock_unlock(&e->lock);
        return BLOOD_METAL_ERR_ENGINE;
    }
    memset(out, 0, sizeof(*out));
    out->last_gpu_ns = atomic_load(&e->last_gpu_ns);
    out->cmd_buffers_submitted = e->cmd_buffers_submitted;
    out->pso_build_ns = e->pso_build_ns;
    out->pso_archive_save_ns = e->pso_archive_save_ns;
    out->pso_warm_loaded = e->pso_warm_loaded;
    uint32_t used = 0;
    for (int i = 0; i < TEX_CACHE_CAP; i++) {
        if (e->tex_cache[i].valid) used++;
    }
    out->tex_cache_entries = used;
    out->tex_cache_evictions = e->tex_cache_evictions;
    out->gpu_errors = atomic_load(&e->gpu_errors);
    bool lost = atomic_load(&e->lost) != 0;
    os_unfair_lock_unlock(&e->lock);

    read_footprint(&out->phys_footprint_bytes, &out->resident_bytes);
    return lost ? BLOOD_METAL_ERR_DEVICE_LOST : BLOOD_METAL_OK;
}
