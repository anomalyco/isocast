#ifndef BLOOD_METAL_COMPOSITOR_H
#define BLOOD_METAL_COMPOSITOR_H

#include <stddef.h>
#include <stdint.h>

#ifdef __cplusplus
extern "C" {
#endif

enum {
    BLOOD_METAL_OK             =  0,
    BLOOD_METAL_ERR_INVALID    = -1,
    BLOOD_METAL_ERR_NO_DEVICE  = -2,
    BLOOD_METAL_ERR_SHADER     = -3,
    BLOOD_METAL_ERR_ENGINE     = -4,
    BLOOD_METAL_ERR_SURFACE    = -5,
    BLOOD_METAL_ERR_FORMAT     = -6,
    BLOOD_METAL_ERR_GPU         = -7,
    BLOOD_METAL_ERR_DEVICE_LOST = -8
};

typedef struct {
    uint32_t max_width;
    uint32_t max_height;
    uint32_t supports_tile_shader;
    uint32_t preferred_tile_size;
    uint32_t supports_fp16;
    uint32_t supports_p010;
    uint32_t supports_lanczos3;
    uint32_t supports_key_alpha;
    uint32_t apple_family;
    uint32_t pad0;
} BloodMetalCaps;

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
    uint32_t kind;          /* 0=Solid, 1=Rgb, 2=Nv12, 3=P010, 4=Ramp10Bit, 5=TestPattern */
    uint32_t blend;         /* 0=Normal, 1=Additive, 2=Multiply, 3=Subtract, 4=Screen, 5=Lighten, 6=Darken */
    uint32_t matrix;        /* 0=Rgb, 1=Bt709, 2=Bt601, 3=Bt2020Ncl */
    uint32_t range;         /* 0=Limited, 1=Full */
    uint32_t filter_tag;
    uint32_t seed;
    uint64_t token_bits;
    uint64_t frame_index;
    float    dst_x;
    float    dst_y;
    float    dst_w;
    float    dst_h;
    float    src_u;
    float    src_v;
    float    src_uw;
    float    src_vh;
    float    r;
    float    g;
    float    b;
    float    a;
    float    corner_radius;
    float    opacity;
    float    rotation_rad;
    float    pad0;
    LayerEffects fx;
    uint64_t mask_token;
    uint32_t mask_kind;
    uint32_t mask_matrix;
    uint32_t mask_range;
    uint32_t mask_pad;
    float    mask_u;
    float    mask_v;
    float    mask_uw;
    float    mask_vh;
} BloodMetalLayer;

typedef struct {
    uint32_t id;
    uint32_t route;         /* 0=Passthrough, 1=DirectCanvas, 2=Render */
    uint32_t width;
    uint32_t height;
    uint32_t format;        /* 0=Bgra8, 1=Rgba8, 2=Rgba16Float, 3=Nv12, 4=P010, 5=Gray8 */
    uint32_t matrix;        /* 0=Rgb, 1=Bt709, 2=Bt601, 3=Bt2020Ncl */
    uint32_t range;         /* 0=Limited, 1=Full */
    uint32_t chroma_site;   /* 0=Left, 1=Center, 2=TopLeft */
    uint32_t transfer;      /* 0=Srgb, 1=Bt709, 2=Pq, 3=Hlg, 4=Linear */
    uint32_t scale_filter;  /* 0=Bilinear, 1=Area, 2=Lanczos3 */
    uint32_t key_fill;      /* 0=None, 1=Fill, 2=KeyAlpha */
    uint32_t pad0;
    uint64_t target_token;
    uint64_t source_token;
} BloodMetalOutput;

typedef struct {
    uint32_t path;                 /* 0=SkipStatic, 1=Passthrough, 2=TileSinglePass, 3=RenderPyramid */
    uint32_t tile_size;            /* 16 or 32 */
    uint32_t logical_width;
    uint32_t logical_height;
    uint32_t render_width;
    uint32_t render_height;
    uint32_t intermediate_format;  /* 0=Bgra8, 2=Rgba16Float */
    uint32_t direct_output_idx;    /* 0xFFFFFFFF if none */
    float    bg_r;
    float    bg_g;
    float    bg_b;
    float    bg_a;
} BloodMetalPlanHeader;

typedef struct {
    uint64_t last_gpu_ns;
    uint64_t cmd_buffers_submitted;
    uint64_t pso_build_ns;
    uint64_t pso_archive_save_ns;
    uint64_t phys_footprint_bytes;
    uint64_t resident_bytes;
    uint32_t pso_warm_loaded;
    uint32_t tex_cache_entries;
    uint32_t tex_cache_evictions;
    uint32_t gpu_errors;
} BloodMetalStats;

int32_t blood_metal_comp_probe_caps(BloodMetalCaps *out);

int32_t blood_metal_comp_open(uint32_t max_inflight,
                              const uint8_t *metallib_path, size_t metallib_len,
                              const uint8_t *archive_path,  size_t archive_len,
                              uint32_t *out_slot, uint32_t *out_gen);

int32_t blood_metal_comp_execute(uint32_t slot, uint32_t gen,
                                 const BloodMetalPlanHeader *hdr,
                                 const BloodMetalLayer *layers, size_t layer_count,
                                 const CanvasPool *pool, const CanvasPass *stages, size_t stage_count,
                                 const DelaySpec *delays, size_t delay_count,
                                 const BloodMetalOutput *outputs, size_t output_count,
                                 uint64_t *out_fence, uint64_t *out_gpu_ns);

int32_t blood_metal_comp_poll_fence(uint32_t slot, uint32_t gen,
                                    uint64_t fence, uint32_t *out_done);

int32_t blood_metal_comp_wait_fence(uint32_t slot, uint32_t gen, uint64_t fence);

int32_t blood_metal_comp_close(uint32_t slot, uint32_t gen);

int32_t blood_metal_comp_last_stats(uint32_t slot, uint32_t gen, BloodMetalStats *out);

#ifdef __cplusplus
}
#endif

#endif /* BLOOD_METAL_COMPOSITOR_H */
