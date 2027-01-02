#define WIN32_LEAN_AND_MEAN
#define COBJMACROS
#include <initguid.h>
#include "../../../frame/dxgi/include/blood_dxgi.h"
#include <stddef.h>
#include <stdlib.h>
#include <string.h>

enum { INVALID = -1, DISABLED = -2, LIBRARY = -3, ENGINE = -4, GPU = -5, FORMAT = -6 };
enum { MAX_ENGINES = 16, MAX_FRAMES = 16, MAX_LAYERS = 2048, MAX_OUTPUTS = 32, MAX_DELAY_SLOTS = 1280 };
enum { PS_LAYER, PS_SCALE, PS_Y, PS_UV, PS_RGB, PS_COUNT };

/* Borrowed Blood slices and repr(C) records. */
typedef struct {
    uint32_t width, height, fp16, p010;
} Caps;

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
    uint32_t kind, blend, matrix, range, format, seed;
    uint64_t token, frame_index;
    float dst[4], crop[4], color[4], radius, opacity, rotation;
    uint32_t width, height, padding;
    LayerEffects fx;
    uint64_t mask_token;
    uint32_t mask_kind, mask_matrix, mask_range, mask_format, mask_width, mask_height;
    float mask_crop[4];
} Layer;

typedef struct {
    uint32_t route, width, height, format, matrix, range, siting, transfer, filter, key;
    uint64_t target, source;
} Output;

typedef struct {
    uint32_t path, logical_width, logical_height, width, height, format, direct, padding;
    float background[4];
} Plan;

typedef struct {
    uint64_t last_gpu_ns, submissions, draws, last_draws;
    uint32_t gpu_errors, split_outputs, native_planar_outputs, scale_passes;
} Stats;

typedef struct {
    float dst[4], crop[4], color[4], canvas[2], radius, opacity, rotation;
    uint32_t kind, matrix, range, frame_lo, frame_hi, seed, ten_bit;
    uint32_t siting, key, filter, transfer, src[2], size[2];
    LayerEffects fx;
} Constants;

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

_Static_assert(sizeof(Constants) == 496 && sizeof(Constants) % 16 == 0 &&
               offsetof(Constants, dst) == 0 && offsetof(Constants, crop) == 16 &&
               offsetof(Constants, color) == 32 && offsetof(Constants, canvas) == 48 &&
               offsetof(Constants, radius) == 56 && offsetof(Constants, opacity) == 60 &&
               offsetof(Constants, rotation) == 64 && offsetof(Constants, kind) == 68 &&
               offsetof(Constants, matrix) == 72 && offsetof(Constants, range) == 76 &&
               offsetof(Constants, frame_lo) == 80 && offsetof(Constants, frame_hi) == 84 &&
               offsetof(Constants, seed) == 88 && offsetof(Constants, ten_bit) == 92 &&
               offsetof(Constants, siting) == 96 && offsetof(Constants, key) == 100 &&
               offsetof(Constants, filter) == 104 && offsetof(Constants, transfer) == 108 &&
               offsetof(Constants, src) == 112 && offsetof(Constants, size) == 120 &&
               offsetof(Constants, fx) == 128, "Shader Model 5 constants");
_Static_assert(sizeof(Layer) == 528 && offsetof(Layer, fx) == 112 && offsetof(Layer, mask_token) == 480 && sizeof(Output) == 56 &&
               sizeof(Plan) == 48 && sizeof(Stats) == 48, "D3D11 ABI");

typedef struct {
    ID3D11ShaderResourceView *srv[2];
    ID3D11RenderTargetView *rtv[2];
    ID3D11Texture2D *resource; /* borrowed from the SRV or RTV */
    UINT width, height;
    DXGI_FORMAT format;
    BOOL split;
} Views;

typedef struct {
    ID3D11Query *start, *end, *disjoint, *event;
} Timing;

typedef struct {
    uint32_t generation, depth;
    ID3D11Device *device;
    ID3D11Device3 *v3;
    ID3D11DeviceContext *context;
    ID3D11VertexShader *layer, *full;
    ID3D11PixelShader *ps[PS_COUNT];
    ID3D11BlendState *blend[7];
    ID3D11SamplerState *sampler;
    ID3D11Buffer *constants;
    Views canvas, scaled, filters[3], delays[MAX_DELAY_SLOTS];
    DXGI_FORMAT filter_format;
    Timing queue[MAX_FRAMES];
    uint64_t completed;
    Stats stats;
} Engine;

/* Lock order: engines, immediate context, registry. The immediate context
 * is shared with uploads and native clients. No command list or second device. */
static SRWLOCK engines_lock = SRWLOCK_INIT;
static Engine engines[MAX_ENGINES];

static Engine *find_engine(uint32_t slot, uint32_t gen) {
    if (slot >= MAX_ENGINES || !engines[slot].device || engines[slot].generation != gen) return NULL;
    return &engines[slot];
}

static BOOL can_render(ID3D11Device *d, DXGI_FORMAT fmt) {
    UINT flags;
    UINT required = D3D11_FORMAT_SUPPORT_TEXTURE2D | D3D11_FORMAT_SUPPORT_SHADER_SAMPLE |
                    D3D11_FORMAT_SUPPORT_RENDER_TARGET;
    return SUCCEEDED(ID3D11Device_CheckFormatSupport(d, fmt, &flags)) && (flags & required) == required;
}

int32_t blood_d3d11_probe_caps(Caps *out) {
    if (!out) return INVALID;
    ID3D11Device *device;
    ID3D11DeviceContext *context;
    if (blood_dxgi_acquire(0, &device, &context)) return DISABLED;
    *out = (Caps){16384, 16384, can_render(device, DXGI_FORMAT_R16G16B16A16_FLOAT),
                 can_render(device, DXGI_FORMAT_R16_UNORM) && can_render(device, DXGI_FORMAT_R16G16_UNORM)};
    blood_dxgi_release();
    return 0;
}

static void release_views(Views *v) {
    for (unsigned i = 0; i < 2; ++i) {
        if (v->srv[i]) ID3D11ShaderResourceView_Release(v->srv[i]);
        if (v->rtv[i]) ID3D11RenderTargetView_Release(v->rtv[i]);
    }
    memset(v, 0, sizeof(*v));
}

static BOOL planar(DXGI_FORMAT f) { return f == DXGI_FORMAT_NV12 || f == DXGI_FORMAT_P010; }

static DXGI_FORMAT typed_format(DXGI_FORMAT fmt, unsigned plane) {
    if (fmt == DXGI_FORMAT_NV12) return plane ? DXGI_FORMAT_R8G8_UNORM : DXGI_FORMAT_R8_UNORM;
    if (fmt == DXGI_FORMAT_P010) return plane ? DXGI_FORMAT_R16G16_UNORM : DXGI_FORMAT_R16_UNORM;
    return fmt;
}

static int make_views(Engine *e, Views *v, BloodDxgiSurface *s, BOOL read, BOOL write) {
    if (read || write) v->resource = s->texture[0];
    v->width = s->width;
    v->height = s->height;
    v->format = s->format;
    v->split = s->texture[1] != NULL;
    for (unsigned i = 0; i < (planar(s->format) ? 2u : 1u); ++i) {
        ID3D11Resource *res = (ID3D11Resource *)s->texture[v->split ? i : 0];
        DXGI_FORMAT format = typed_format(s->format, i);
        /* D3D11.3 plane slices are explicit. D3D11.1 infers the slice from
         * the view format. Separate R/RG resources each have only slice 0. */
        if (e->v3 && planar(s->format) && !v->split) {
            if (read) {
                D3D11_SHADER_RESOURCE_VIEW_DESC1 d = {0};
                d.Format = format;
                d.ViewDimension = D3D11_SRV_DIMENSION_TEXTURE2D;
                d.Texture2D.MipLevels = 1;
                d.Texture2D.PlaneSlice = i;
                ID3D11ShaderResourceView1 *view = NULL;
                if (FAILED(ID3D11Device3_CreateShaderResourceView1(e->v3, res, &d, &view))) return FORMAT;
                v->srv[i] = (ID3D11ShaderResourceView *)view;
            }
            if (write) {
                D3D11_RENDER_TARGET_VIEW_DESC1 d = {0};
                d.Format = format;
                d.ViewDimension = D3D11_RTV_DIMENSION_TEXTURE2D;
                d.Texture2D.PlaneSlice = i;
                ID3D11RenderTargetView1 *view = NULL;
                if (FAILED(ID3D11Device3_CreateRenderTargetView1(e->v3, res, &d, &view))) return FORMAT;
                v->rtv[i] = (ID3D11RenderTargetView *)view;
            }
        } else {
            if (read) {
                D3D11_SHADER_RESOURCE_VIEW_DESC d = {0};
                d.Format = format;
                d.ViewDimension = D3D11_SRV_DIMENSION_TEXTURE2D;
                d.Texture2D.MipLevels = 1;
                if (FAILED(ID3D11Device_CreateShaderResourceView(e->device, res, &d, &v->srv[i]))) return FORMAT;
            }
            if (write) {
                D3D11_RENDER_TARGET_VIEW_DESC d = {0};
                d.Format = format;
                d.ViewDimension = D3D11_RTV_DIMENSION_TEXTURE2D;
                if (FAILED(ID3D11Device_CreateRenderTargetView(e->device, res, &d, &v->rtv[i]))) return FORMAT;
            }
        }
    }
    return 0;
}

static int token_views(Engine *e, Views *v, uint64_t token, UINT w, UINT h, DXGI_FORMAT format,
                       BOOL read, BOOL write) {
    BloodDxgiSurface s;
    if (blood_dxgi_copy_surface(token, &s)) return INVALID;
    int rc = s.width == w && s.height == h && s.format == format
        ? make_views(e, v, &s, read, write) : FORMAT;
    ID3D11Texture2D_Release(s.texture[0]);
    if (s.texture[1]) ID3D11Texture2D_Release(s.texture[1]);
    return rc;
}

static int scratch(Engine *e, Views *v, UINT w, UINT h, DXGI_FORMAT fmt) {
    if (v->width == w && v->height == h && v->format == fmt) return 0;
    release_views(v);
    D3D11_TEXTURE2D_DESC desc = {w, h, 1, 1, fmt, {1, 0}, D3D11_USAGE_DEFAULT,
        D3D11_BIND_SHADER_RESOURCE | D3D11_BIND_RENDER_TARGET, 0, 0};
    BloodDxgiSurface s = {{NULL, NULL}, fmt, w, h};
    if (FAILED(ID3D11Device_CreateTexture2D(e->device, &desc, NULL, &s.texture[0]))) return GPU;
    int rc = make_views(e, v, &s, TRUE, TRUE);
    ID3D11Texture2D_Release(s.texture[0]);
    if (rc) release_views(v);
    return rc;
}

/* Only load the seven offline DXBC blobs. No compiler is needed at run time. */
static int load_shaders(Engine *e, const uint8_t *dir, size_t len) {
    static const wchar_t *names[] = {
        L"vs_layer.cso", L"vs_full.cso", L"ps_layer.cso", L"ps_scale.cso",
        L"ps_y.cso", L"ps_uv.cso", L"ps_rgb.cso"
    };
    wchar_t path[32768];
    if (!dir || !len || len > 32767 || memchr(dir, 0, len)) return LIBRARY;
    int n = MultiByteToWideChar(CP_UTF8, MB_ERR_INVALID_CHARS, (const char *)dir,
                                (int)len, path, ARRAYSIZE(path) - 32);
    if (!n) return LIBRARY;
    path[n++] = L'\\';
    for (unsigned i = 0; i < ARRAYSIZE(names); ++i) {
        memcpy(path + n, names[i], (wcslen(names[i]) + 1) * sizeof(wchar_t));
        HANDLE file = CreateFileW(path, GENERIC_READ, FILE_SHARE_READ, NULL, OPEN_EXISTING, 0, NULL);
        if (file == INVALID_HANDLE_VALUE) return LIBRARY;
        LARGE_INTEGER size;
        DWORD bytes = 0;
        uint8_t *data = NULL;
        if (GetFileSizeEx(file, &size) && size.QuadPart >= 32 && size.QuadPart <= 1048576)
            data = malloc((size_t)size.QuadPart);
        BOOL ok = data && ReadFile(file, data, size.LowPart, &bytes, NULL) &&
                  bytes == size.LowPart && !memcmp(data, "DXBC", 4);
        CloseHandle(file);
        HRESULT hr = E_FAIL;
        if (ok && i < 2) {
            hr = ID3D11Device_CreateVertexShader(e->device, data, bytes, NULL, i ? &e->full : &e->layer);
        } else if (ok) {
            hr = ID3D11Device_CreatePixelShader(e->device, data, bytes, NULL, &e->ps[i - 2]);
        }
        free(data);
        if (FAILED(hr)) return LIBRARY;
    }
    return 0;
}

static int create_query(Engine *e, D3D11_QUERY kind, ID3D11Query **q) {
    D3D11_QUERY_DESC desc = {kind, 0};
    return FAILED(ID3D11Device_CreateQuery(e->device, &desc, q)) ? GPU : 0;
}

static int pipeline(Engine *e) {
    D3D11_FEATURE_DATA_D3D11_OPTIONS2 options;
    if (SUCCEEDED(ID3D11Device_CheckFeatureSupport(e->device, D3D11_FEATURE_D3D11_OPTIONS2,
                                                   &options, sizeof(options))))
        ID3D11Device_QueryInterface(e->device, &IID_ID3D11Device3, (void **)&e->v3);
    D3D11_BUFFER_DESC buf = {sizeof(Constants), D3D11_USAGE_DYNAMIC, D3D11_BIND_CONSTANT_BUFFER,
                             D3D11_CPU_ACCESS_WRITE, 0, 0};
    if (FAILED(ID3D11Device_CreateBuffer(e->device, &buf, NULL, &e->constants))) return GPU;
    D3D11_SAMPLER_DESC sampler = {0};
    sampler.Filter = D3D11_FILTER_MIN_MAG_LINEAR_MIP_POINT;
    sampler.AddressU = sampler.AddressV = sampler.AddressW = D3D11_TEXTURE_ADDRESS_CLAMP;
    sampler.ComparisonFunc = D3D11_COMPARISON_NEVER;
    sampler.MaxAnisotropy = 1;
    sampler.MaxLOD = D3D11_FLOAT32_MAX;
    if (FAILED(ID3D11Device_CreateSamplerState(e->device, &sampler, &e->sampler))) return GPU;
    for (unsigned i = 0; i < 7; ++i) {
        D3D11_BLEND_DESC desc = {0};
        D3D11_RENDER_TARGET_BLEND_DESC *b = &desc.RenderTarget[0];
        b->BlendEnable = TRUE;
        b->BlendOp = b->BlendOpAlpha = D3D11_BLEND_OP_ADD;
        /* Blend.code: normal, additive, multiply, subtract, screen, lighten, darken. */
        BOOL keep = i == 2 || i == 3 || i == 6;
        b->SrcBlendAlpha = keep ? D3D11_BLEND_ZERO : D3D11_BLEND_ONE;
        b->DestBlendAlpha = keep ? D3D11_BLEND_ONE : D3D11_BLEND_INV_SRC_ALPHA;
        b->SrcBlend = D3D11_BLEND_ONE;
        b->DestBlend = D3D11_BLEND_INV_SRC_ALPHA;
        switch (i) {
            case 1: b->DestBlend = D3D11_BLEND_ONE; break;
            case 2: b->SrcBlend = D3D11_BLEND_DEST_COLOR; break;
            case 3:
                b->BlendOp = D3D11_BLEND_OP_REV_SUBTRACT;
                b->DestBlend = D3D11_BLEND_ONE;
                break;
            case 4:
                b->SrcBlend = D3D11_BLEND_ONE;
                b->DestBlend = D3D11_BLEND_INV_SRC_COLOR;
                break;
            case 5:
            case 6:
                b->BlendOp = i == 5 ? D3D11_BLEND_OP_MAX : D3D11_BLEND_OP_MIN;
                b->SrcBlend = b->DestBlend = D3D11_BLEND_ONE;
                break;
        }
        b->RenderTargetWriteMask = D3D11_COLOR_WRITE_ENABLE_ALL;
        if (FAILED(ID3D11Device_CreateBlendState(e->device, &desc, &e->blend[i]))) return GPU;
    }
    for (unsigned i = 0; i < e->depth; ++i) {
        Timing *q = &e->queue[i];
        if (create_query(e, D3D11_QUERY_TIMESTAMP, &q->start) ||
            create_query(e, D3D11_QUERY_TIMESTAMP, &q->end) ||
            create_query(e, D3D11_QUERY_TIMESTAMP_DISJOINT, &q->disjoint) ||
            create_query(e, D3D11_QUERY_EVENT, &q->event)) return GPU;
    }
    return 0;
}

static void destroy(Engine *e) {
    for (unsigned i = 0; i < e->depth; ++i) {
        Timing *q = &e->queue[i];
        if (q->start) ID3D11Query_Release(q->start);
        if (q->end) ID3D11Query_Release(q->end);
        if (q->disjoint) ID3D11Query_Release(q->disjoint);
        if (q->event) ID3D11Query_Release(q->event);
    }
    release_views(&e->canvas);
    release_views(&e->scaled);
    for (unsigned i = 0; i < 3; ++i) release_views(&e->filters[i]);
    for (unsigned i = 0; i < MAX_DELAY_SLOTS; ++i) release_views(&e->delays[i]);
    if (e->constants) ID3D11Buffer_Release(e->constants);
    if (e->sampler) ID3D11SamplerState_Release(e->sampler);
    for (unsigned i = 0; i < 7; ++i) {
        if (e->blend[i]) ID3D11BlendState_Release(e->blend[i]);
    }
    for (unsigned i = 0; i < PS_COUNT; ++i) {
        if (e->ps[i]) ID3D11PixelShader_Release(e->ps[i]);
    }
    if (e->layer) ID3D11VertexShader_Release(e->layer);
    if (e->full) ID3D11VertexShader_Release(e->full);
    if (e->v3) ID3D11Device3_Release(e->v3);
    if (e->device) blood_dxgi_release();
    uint32_t generation = e->generation;
    memset(e, 0, sizeof(*e));
    e->generation = generation;
}

int32_t blood_d3d11_open(uint32_t depth, const uint8_t *dir, size_t len, uint32_t *slot, uint32_t *gen) {
    if (!depth || depth > MAX_FRAMES || !slot || !gen) return INVALID;
    AcquireSRWLockExclusive(&engines_lock);
    int rc = ENGINE;
    for (unsigned i = 0; i < MAX_ENGINES; ++i) {
        Engine *e = &engines[i];
        if (e->device || e->generation == UINT32_MAX) continue;
        e->depth = depth;
        rc = blood_dxgi_acquire(0, &e->device, &e->context) ? DISABLED : 0;
        if (!rc) rc = load_shaders(e, dir, len);
        if (!rc) rc = pipeline(e);
        if (rc) destroy(e);
        else {
            *slot = i;
            *gen = ++e->generation;
        }
        break;
    }
    ReleaseSRWLockExclusive(&engines_lock);
    return rc;
}

static HRESULT data(Engine *e, ID3D11Query *q, void *out, UINT size) {
    return ID3D11DeviceContext_GetData(e->context, (ID3D11Asynchronous *)q, out, size,
                                      D3D11_ASYNC_GETDATA_DONOTFLUSH);
}

/* Collect in submission order. Never recycle an in-flight query. The event
 * establishes completion; a disjoint clock invalidates only the duration. */
static int collect(Engine *e, uint64_t fence, BOOL wait) {
    if (fence > e->stats.submissions) return INVALID;
    if (blood_dxgi_device_removed(e->device)) return GPU;
    ULONGLONG begin = GetTickCount64();
    while (e->completed < fence) {
        if (blood_dxgi_device_removed(e->device)) return GPU;
        Timing *q = &e->queue[e->completed % e->depth];
        BOOL done = FALSE;
        HRESULT hr = data(e, q->event, &done, sizeof(done));
        if (FAILED(hr)) { (void)blood_dxgi_device_removed(e->device); return GPU; }
        if (hr == S_FALSE || !done) {
            if (!wait) break;
            if (blood_dxgi_device_removed(e->device)) return GPU;
            if (GetTickCount64() - begin > 30000) return GPU;
            Sleep(1);
            continue;
        }
        D3D11_QUERY_DATA_TIMESTAMP_DISJOINT clock;
        UINT64 start, end;
        e->stats.last_gpu_ns = 0;
        if (data(e, q->disjoint, &clock, sizeof(clock)) == S_OK && !clock.Disjoint && clock.Frequency &&
            data(e, q->start, &start, sizeof(start)) == S_OK &&
            data(e, q->end, &end, sizeof(end)) == S_OK && end >= start)
            e->stats.last_gpu_ns = (uint64_t)((double)(end - start) * 1e9 / (double)clock.Frequency);
        ++e->completed;
    }
    return 0;
}

static int fence_status(uint32_t slot, uint32_t gen, uint64_t fence, BOOL wait, uint32_t *done) {
    AcquireSRWLockExclusive(&engines_lock);
    Engine *e = find_engine(slot, gen);
    int rc = ENGINE;
    if (e) {
        blood_dxgi_lock_context();
        rc = collect(e, fence, wait);
        if (done) *done = !rc && e->completed >= fence;
        blood_dxgi_unlock_context();
    }
    ReleaseSRWLockExclusive(&engines_lock);
    return rc;
}

int32_t blood_d3d11_poll_fence(uint32_t slot, uint32_t gen, uint64_t fence, uint32_t *done) {
    return done ? fence_status(slot, gen, fence, FALSE, done) : INVALID;
}

int32_t blood_d3d11_wait_fence(uint32_t slot, uint32_t gen, uint64_t fence) {
    return fence_status(slot, gen, fence, TRUE, NULL);
}

int32_t blood_d3d11_close(uint32_t slot, uint32_t gen) {
    AcquireSRWLockExclusive(&engines_lock);
    Engine *e = find_engine(slot, gen);
    int rc = ENGINE;
    if (e) {
        blood_dxgi_lock_context();
        rc = collect(e, e->stats.submissions, TRUE);
        destroy(e);
        blood_dxgi_unlock_context();
    }
    ReleaseSRWLockExclusive(&engines_lock);
    return rc;
}

int32_t blood_d3d11_last_stats(uint32_t slot, uint32_t gen, Stats *out) {
    if (!out) return INVALID;
    AcquireSRWLockShared(&engines_lock);
    Engine *e = find_engine(slot, gen);
    if (e) *out = e->stats;
    ReleaseSRWLockShared(&engines_lock);
    return e ? 0 : ENGINE;
}

static int prepare_delays(Engine *e, const DelaySpec *delays, size_t delay_count) {
    BOOL drained = FALSE;
    for (size_t i = 0; i < delay_count; ++i) {
        uint32_t s = delays[i].slot;
        if (s == 0 || s > MAX_DELAY_SLOTS) return INVALID;
        Views *v = &e->delays[s - 1];
        UINT w = delays[i].width, h = delays[i].height;
        if (v->resource && w == v->width && h == v->height) continue;
        if (!v->resource && (!w || !h)) continue;
        if (v->resource && !drained) {
            int rc = collect(e, e->stats.submissions, TRUE);
            if (rc) return rc;
            drained = TRUE;
        }
        if (!w || !h) {
            if (v->resource) release_views(v);
            continue;
        }
        int rc = scratch(e, v, w, h, DXGI_FORMAT_B8G8R8A8_UNORM);
        if (rc) return rc;
    }
    return 0;
}

static int prepare_filters(Engine *e, const CanvasPool *pool) {
    for (unsigned i = 0; i < 3; ++i) {
        UINT w = pool->width[i], h = pool->height[i];
        /* A resize retires the previous users. Same-sized frames stay asynchronous. */
        if (e->filters[i].resource && (w != e->filters[i].width || h != e->filters[i].height)) {
            int rc = collect(e, e->stats.submissions, TRUE);
            if (rc) return rc;
        }
        if (!w || !h) {
            if (e->filters[i].resource) release_views(&e->filters[i]);
            continue;
        }
        if (!e->filter_format) e->filter_format = can_render(e->device, DXGI_FORMAT_R16G16B16A16_FLOAT)
            ? DXGI_FORMAT_R16G16B16A16_FLOAT : DXGI_FORMAT_B8G8R8A8_UNORM;
        int rc = scratch(e, &e->filters[i], w, h, e->filter_format);
        if (rc) return rc;
    }
    return 0;
}

static int draw(Engine *e, Constants *u, Views *input, Views *base, Views *combine_base, Views *target, unsigned ps, unsigned blend) {
    ID3D11DeviceContext *c = e->context;
    D3D11_MAPPED_SUBRESOURCE mapped;
    if (FAILED(ID3D11DeviceContext_Map(c, (ID3D11Resource *)e->constants, 0,
                                      D3D11_MAP_WRITE_DISCARD, 0, &mapped))) return GPU;
    memcpy(mapped.pData, u, sizeof(*u));
    ID3D11DeviceContext_Unmap(c, (ID3D11Resource *)e->constants, 0);
    unsigned plane = ps == PS_UV;
    D3D11_VIEWPORT vp = {0, 0, (float)(target->width >> plane), (float)(target->height >> plane), 0, 1};
    if (ps == PS_LAYER) { vp.Width = u->canvas[0]; vp.Height = u->canvas[1]; }
    ID3D11DeviceContext_RSSetViewports(c, 1, &vp);
    ID3D11DeviceContext_OMSetRenderTargets(c, 1, &target->rtv[plane], NULL);
    ID3D11DeviceContext_OMSetBlendState(c, ps == PS_LAYER ? e->blend[blend] : NULL, NULL, UINT_MAX);
    ID3D11DeviceContext_IASetPrimitiveTopology(c, ps == PS_LAYER ? D3D11_PRIMITIVE_TOPOLOGY_TRIANGLESTRIP
                                                                : D3D11_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
    ID3D11DeviceContext_VSSetShader(c, ps == PS_LAYER ? e->layer : e->full, NULL, 0);
    ID3D11DeviceContext_PSSetShader(c, e->ps[ps], NULL, 0);
    ID3D11ShaderResourceView *textures[4] = {
        input->srv[0], input->srv[1],
        base ? base->srv[0] : NULL,
        combine_base ? combine_base->srv[0] : NULL
    };
    ID3D11DeviceContext_PSSetShaderResources(c, 0, 4, textures);
    ID3D11DeviceContext_Draw(c, ps == PS_LAYER ? 4 : 3, 0);
    ID3D11ShaderResourceView *empty[4] = {0};
    ID3D11DeviceContext_PSSetShaderResources(c, 0, 4, empty);
    ID3D11DeviceContext_OMSetRenderTargets(c, 0, NULL, NULL);
    ++e->stats.draws;
    ++e->stats.last_draws;
    return 0;
}

static int composite(Engine *e, const Plan *p, Views *canvas, const Layer *layers, size_t count,
                     const CanvasPass *stages, size_t stage_count, Views *inputs, Views *masks, Views *aux_views, const size_t *aux_map) {
    size_t next = 0;
    float sx = (float)p->width / (float)p->logical_width;
    float sy = (float)p->height / (float)p->logical_height;
    ID3D11DeviceContext_ClearRenderTargetView(e->context, canvas->rtv[0], p->background);
    for (size_t i = 0; i < count; ++i) {
        const Layer *l = &layers[i];
        Constants u = {0};
        u.dst[0] = l->dst[0] * sx;
        u.dst[1] = l->dst[1] * sy;
        u.dst[2] = l->dst[2] * sx;
        u.dst[3] = l->dst[3] * sy;
        memcpy(u.crop, l->crop, sizeof(u.crop));
        memcpy(u.color, l->color, sizeof(u.color));
        u.canvas[0] = (float)p->width;
        u.canvas[1] = (float)p->height;
        u.radius = l->radius * (sx < sy ? sx : sy);
        u.opacity = l->opacity;
        u.rotation = l->rotation;
        u.kind = l->kind;
        u.matrix = l->matrix;
        u.range = l->range;
        u.frame_lo = (uint32_t)l->frame_index;
        u.frame_hi = (uint32_t)(l->frame_index >> 32);
        u.seed = l->seed;
        u.fx = l->fx;
        u.fx.width *= sx < sy ? sx : sy;
        u.fx.offset_x *= sx;
        u.fx.offset_y *= sy;
        if (u.fx.flags & 512u) for (int j = 0; j < 4; ++j) u.fx.corners[j] *= sx < sy ? sx : sy;
        Views *input = &inputs[i];
        size_t first = next;
        while (next < stage_count && stages[next].layer == i) {
            size_t stage_idx = next;
            const CanvasPass *p = &stages[next];
            if (p->target >= 3 || p->base >= 3) return INVALID;
            Views *target = &e->filters[p->target];
            if (!target->rtv[0] || p->width > target->width || p->height > target->height) return INVALID;
            if (next > first && p->op[0][0] == 21.0f) {
                if (l->mask_kind < 1 || l->mask_kind > 3 || !masks[i].srv[0] || input == target) return INVALID;
                Constants op = {0};
                op.dst[2] = op.canvas[0] = (float)p->width;
                op.dst[3] = op.canvas[1] = (float)p->height;
                memcpy(op.crop, l->mask_crop, sizeof(op.crop));
                op.opacity = 1.0f;
                op.kind = l->mask_kind;
                op.matrix = l->mask_matrix;
                op.range = l->mask_range;
                const float clear[4] = {0};
                ID3D11DeviceContext_ClearRenderTargetView(e->context, target->rtv[0], clear);
                int rc = draw(e, &op, &masks[i], NULL, NULL, target, PS_LAYER, 0);
                if (rc) return rc;
                ++next;
                continue;
            }
            BOOL decode = next == first;
            Views *real_base = decode ? NULL : &e->filters[p->base];
            Views *base = real_base;
            if (input == target || real_base == target || (real_base && !real_base->srv[0])) return INVALID;
            Constants op = u;
            op.dst[0] = op.dst[1] = 0;
            op.dst[2] = op.canvas[0] = (float)p->width;
            op.dst[3] = op.canvas[1] = (float)p->height;
            op.crop[0] = op.crop[1] = 0;
            op.crop[2] = op.crop[3] = op.opacity = 1;
            op.radius = op.rotation = 0;
            op.fx.flags = decode ? (u.fx.flags & (64u | 8192u)) : 4096u;
            if (!decode) memcpy(op.fx.stage, p->op, sizeof(p->op));
            const float clear[4] = {0};
            if (!decode && p->op[0][0] == 13.0f) {
                if (p->delay_write > 0u) {
                    if (p->delay_write > MAX_DELAY_SLOTS) return INVALID;
                    Views *wtex = &e->delays[p->delay_write - 1];
                    if (!wtex->rtv[0] || p->width > wtex->width || p->height > wtex->height) return INVALID;
                    ID3D11DeviceContext_ClearRenderTargetView(e->context, wtex->rtv[0], clear);
                    int rc = draw(e, &op, input, NULL, NULL, wtex, PS_LAYER, 0);
                    if (rc) return rc;
                }
                ID3D11DeviceContext_ClearRenderTargetView(e->context, target->rtv[0], clear);
                /* Active temporal item with no buffered frame stays transparent; never leak live. */
                if (p->delay_read > 0u || !(p->op[0][3] == 1.0f && p->op[1][3] != 2.0f)) {
                    Views *rtex = input;
                    if (p->delay_read > 0u) {
                        if (p->delay_read > MAX_DELAY_SLOTS) return INVALID;
                        rtex = &e->delays[p->delay_read - 1];
                        if (!rtex->srv[0] || !rtex->width || !rtex->height) return INVALID;
                        if (rtex->width != p->width || rtex->height != p->height) {
                            /* Resample a held frame whose source resized using bilinear scale (opcode 7). */
                            memset(op.fx.stage, 0, sizeof(op.fx.stage));
                            op.fx.stage[0][0] = 7.0f;
                            op.fx.stage[0][1] = (float)rtex->width;
                            op.fx.stage[0][2] = (float)rtex->height;
                            op.fx.stage[0][3] = 1.0f;
                            op.fx.stage[1][0] = (float)p->width;
                            op.fx.stage[1][1] = (float)p->height;
                            op.fx.stage[1][2] = 1.0f;
                        }
                    }
                    int rc = draw(e, &op, rtex, NULL, NULL, target, PS_LAYER, 0);
                    if (rc) return rc;
                }
                input = target;
                ++next;
                continue;
            }
            if (!decode && p->aux_token != 0ull) {
                if (!aux_views || !aux_map || aux_map[stage_idx] == SIZE_MAX) return INVALID;
                base = &aux_views[aux_map[stage_idx]];
                if (!base->srv[0]) return INVALID;
            }
            ID3D11DeviceContext_ClearRenderTargetView(e->context, target->rtv[0], clear);
            int rc = draw(e, &op, input, base, real_base, target, PS_LAYER, 0);
            if (rc) return rc;
            input = target;
            ++next;
        }
        if (((u.fx.flags & 1024u) != 0) != (next != first)) return INVALID;
        int rc = draw(e, &u, input, NULL, NULL, canvas, PS_LAYER, l->blend);
        if (rc) return rc;
    }
    return 0;
}

static int outputs(Engine *e, Views *canvas, const Output *specs, size_t count, Views *targets) {
    const Output *scaled = NULL;
    for (size_t i = 0; i < count; ++i) {
        const Output *o = &specs[i];
        if (o->route != 2) continue;
        Constants u = {0};
        u.matrix = o->matrix;
        u.range = o->range;
        u.siting = o->siting;
        u.ten_bit = o->format == DXGI_FORMAT_P010;
        u.key = o->key;
        u.filter = o->filter;
        u.transfer = o->transfer;
        u.src[0] = canvas->width;
        u.src[1] = canvas->height;
        u.size[0] = o->width;
        u.size[1] = o->height;
        Views *image = canvas;
        int rc;
        if (o->width != canvas->width || o->height != canvas->height) {
            /* Reuse the scaled image for fill and key, including alpha. */
            image = &e->scaled;
            if (!scaled || scaled->width != o->width || scaled->height != o->height ||
                scaled->filter != o->filter || scaled->transfer != o->transfer) {
                rc = scratch(e, image, o->width, o->height, canvas->format);
                if (rc) return rc;
                rc = draw(e, &u, canvas, NULL, NULL, image, PS_SCALE, 0);
                if (rc) return rc;
                scaled = o;
                ++e->stats.scale_passes;
            }
        }
        if (planar(o->format)) {
            rc = draw(e, &u, image, NULL, NULL, &targets[i], PS_Y, 0);
            if (!rc) rc = draw(e, &u, image, NULL, NULL, &targets[i], PS_UV, 0);
            if (targets[i].split) ++e->stats.split_outputs;
            else ++e->stats.native_planar_outputs;
        } else rc = draw(e, &u, image, NULL, NULL, &targets[i], PS_RGB, 0);
        if (rc) return rc;
    }
    return 0;
}

static int submit(Engine *e, const Plan *p, const Layer *layers, size_t nl,
                  const CanvasPass *stages, size_t stage_count, const Output *specs,
                  size_t no, Views *inputs, Views *masks, Views *targets, Views *aux_views, const size_t *aux_map,
                  const CanvasPass *aux_specs, size_t aux_count) {
    e->stats.last_draws = 0;
    if (p->path == 0) return 0;
    if (p->path != 1 && p->path != 3) return FORMAT;
    if (!no) return INVALID;
    /* Resolve all live tokens before modifying any destination. Passthrough
     * references the planner's source token; the target need not be allocated. */
    Views *canvas = &e->canvas;
    for (size_t i = 0; i < no; ++i) {
        const Output *o = &specs[i];
        if (o->route > 2 || (p->path == 1 && o->route)) return INVALID;
        if (o->route == 1) {
            if (p->direct != i || o->width != p->width || o->height != p->height ||
                o->format != p->format || o->key) return INVALID;
            canvas = &targets[i];
        }
        if (o->filter > 1 && o->route) return FORMAT;
        int rc = token_views(e, &targets[i], o->route ? o->target : o->source,
                             o->width, o->height, o->format, o->route == 1 && no > 1, o->route != 0);
        if (rc) return rc;
        /* Aliases can give one native destination multiple token values. */
        if (o->route) {
            for (size_t j = 0; j < i; ++j) {
                if (specs[j].route && targets[i].resource == targets[j].resource) return INVALID;
            }
        }
    }
    if (p->path == 1) return 0;
    if (!p->logical_width || !p->logical_height || !p->width || !p->height ||
        (p->format != DXGI_FORMAT_B8G8R8A8_UNORM && p->format != DXGI_FORMAT_R16G16B16A16_FLOAT))
        return INVALID;
    for (size_t i = 0; i < nl; ++i) {
        const Layer *l = &layers[i];
        if (l->blend >= 7 || l->kind > 5 || l->mask_kind > 3) return INVALID;
        if (l->kind >= 1 && l->kind <= 3) {
            int rc = token_views(e, &inputs[i], l->token, l->width, l->height, l->format, TRUE, FALSE);
            if (rc) return rc;
            if (canvas != &e->canvas && inputs[i].resource == canvas->resource) return INVALID;
        }
        if (l->mask_kind >= 1 && l->mask_kind <= 3) {
            int rc = token_views(e, &masks[i], l->mask_token, l->mask_width, l->mask_height, l->mask_format, TRUE, FALSE);
            if (rc) return rc;
            if (canvas != &e->canvas && masks[i].resource == canvas->resource) return INVALID;
        }
    }
    for (size_t i = 0; i < aux_count; ++i) {
        int rc = token_views(e, &aux_views[i], aux_specs[i].aux_token, aux_specs[i].aux_width,
                             aux_specs[i].aux_height, DXGI_FORMAT_B8G8R8A8_UNORM, TRUE, FALSE);
        if (rc) return rc;
        if (canvas != &e->canvas && aux_views[i].resource == canvas->resource) return INVALID;
    }
    if (canvas == &e->canvas) {
        int rc = scratch(e, canvas, p->width, p->height, p->format);
        if (rc) return rc;
    }
    int rc = collect(e, e->stats.submissions, FALSE);
    if (!rc && e->stats.submissions - e->completed == e->depth) rc = collect(e, e->completed + 1, TRUE);
    if (rc) return rc;
    Timing *q = &e->queue[e->stats.submissions % e->depth];
    ID3D11DeviceContext *c = e->context;
    ID3D11DeviceContext_ClearState(c);
    ID3D11DeviceContext_Begin(c, (ID3D11Asynchronous *)q->disjoint);
    ID3D11DeviceContext_End(c, (ID3D11Asynchronous *)q->start);
    ID3D11DeviceContext_VSSetConstantBuffers(c, 0, 1, &e->constants);
    ID3D11DeviceContext_PSSetConstantBuffers(c, 0, 1, &e->constants);
    ID3D11DeviceContext_PSSetSamplers(c, 0, 1, &e->sampler);
    rc = composite(e, p, canvas, layers, nl, stages, stage_count, inputs, masks, aux_views, aux_map);
    if (!rc) rc = outputs(e, canvas, specs, no, targets);
    ID3D11DeviceContext_End(c, (ID3D11Asynchronous *)q->end);
    ID3D11DeviceContext_End(c, (ID3D11Asynchronous *)q->disjoint);
    ID3D11DeviceContext_End(c, (ID3D11Asynchronous *)q->event);
    ID3D11DeviceContext_ClearState(c);
    ID3D11DeviceContext_Flush(c);
    ++e->stats.submissions;
    if (blood_dxgi_device_removed(e->device)) return GPU;
    return rc;
}

int32_t blood_d3d11_execute(uint32_t slot, uint32_t gen, const Plan *plan,
                            const Layer *layers, size_t nl, const CanvasPool *pool, const CanvasPass *stages,
                            size_t stage_count, const DelaySpec *delays, size_t delay_count,
                            const Output *specs, size_t no, uint64_t *fence, uint64_t *gpu_ns) {
    if (!pool || (stage_count && !stages) || (delay_count && !delays)) return INVALID;
    if (!plan || !fence || !gpu_ns || (nl && !layers) || (no && !specs) ||
        nl > MAX_LAYERS || no > MAX_OUTPUTS ||
        nl > SIZE_MAX / (2 * sizeof(Views)) || no > SIZE_MAX / sizeof(Views) - 2 * nl) return INVALID;
    size_t aux_map_local[64];
    size_t *aux_map = stage_count <= ARRAYSIZE(aux_map_local) ? aux_map_local : malloc(stage_count * sizeof(size_t));
    CanvasPass aux_specs_local[16];
    CanvasPass *aux_specs = aux_specs_local;
    size_t aux_count = 0, aux_cap = ARRAYSIZE(aux_specs_local);
    if (stage_count > ARRAYSIZE(aux_map_local) && !aux_map) return GPU;
    for (size_t i = 0; i < stage_count; ++i) {
        aux_map[i] = SIZE_MAX;
        if (stages[i].aux_token == 0ull) continue;
        size_t found = SIZE_MAX;
        for (size_t j = 0; j < aux_count; ++j) {
            if (aux_specs[j].aux_token == stages[i].aux_token && aux_specs[j].aux_width == stages[i].aux_width &&
                aux_specs[j].aux_height == stages[i].aux_height) { found = j; break; }
        }
        if (found == SIZE_MAX) {
            if (aux_count == aux_cap) {
                size_t next_cap = aux_cap * 2;
                CanvasPass *next = malloc(next_cap * sizeof(CanvasPass));
                if (!next) {
                    if (aux_specs != aux_specs_local) free(aux_specs);
                    if (aux_map != aux_map_local) free(aux_map);
                    return GPU;
                }
                memcpy(next, aux_specs, aux_count * sizeof(CanvasPass));
                if (aux_specs != aux_specs_local) free(aux_specs);
                aux_specs = next;
                aux_cap = next_cap;
            }
            found = aux_count;
            aux_specs[aux_count++] = stages[i];
        }
        aux_map[i] = found;
    }
    if (aux_count > SIZE_MAX / sizeof(Views) - (2 * nl + no)) {
        if (aux_specs != aux_specs_local) free(aux_specs);
        if (aux_map != aux_map_local) free(aux_map);
        return INVALID;
    }
    size_t total_views = 2 * nl + no + aux_count;
    Views local[48] = {0};
    Views *views = total_views <= ARRAYSIZE(local) ? local : calloc(total_views, sizeof(Views));
    if (!views) {
        if (aux_specs != aux_specs_local) free(aux_specs);
        if (aux_map != aux_map_local) free(aux_map);
        return GPU;
    }
    AcquireSRWLockExclusive(&engines_lock);
    Engine *e = find_engine(slot, gen);
    int rc = ENGINE;
    if (e) {
        blood_dxgi_lock_context();
        rc = prepare_filters(e, pool);
        if (!rc) rc = prepare_delays(e, delays, delay_count);
        if (!rc) rc = submit(e, plan, layers, nl, stages, stage_count, specs, no, views, views + nl, views + 2 * nl,
                             views + 2 * nl + no, aux_map, aux_specs, aux_count);
        if (rc == GPU) ++e->stats.gpu_errors;
        *fence = e->stats.submissions;
        *gpu_ns = plan->path == 3 ? e->stats.last_gpu_ns : 0;
        blood_dxgi_unlock_context();
    }
    ReleaseSRWLockExclusive(&engines_lock);
    for (size_t i = 0; i < total_views; ++i) release_views(&views[i]);
    if (views != local) free(views);
    if (aux_specs != aux_specs_local) free(aux_specs);
    if (aux_map != aux_map_local) free(aux_map);
    return rc;
}
