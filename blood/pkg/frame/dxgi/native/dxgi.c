#define WIN32_LEAN_AND_MEAN
#define COBJMACROS
#include <initguid.h>
#include "blood_dxgi.h"
#include <string.h>

typedef struct {
    BloodDxgiSurface surface;
    uint32_t generation;
    BOOL active;
} Slot;

typedef struct {
    Slot slots[BLOOD_DXGI_MAX_SLOTS];
    ID3D11Texture2D *staging[2];
    uint16_t name, count;
    BOOL external;
} Bank;

static Bank banks[BLOOD_DXGI_MAX_BANKS];
static SRWLOCK registry = SRWLOCK_INIT;
static SRWLOCK submit = SRWLOCK_INIT;
static ID3D11Device *device;
static ID3D11DeviceContext *context;
static uint64_t adapter;
static SRWLOCK info_lock = SRWLOCK_INIT;
static uint64_t last_adapter;
static char last_adapter_name[256];
static int32_t last_adapter_warp;
static int32_t last_adapter_opened;
static unsigned pins;
static int native_planar_cache[2]; /* 0 = unknown, 1 = no, 2 = yes (NV12, P010) */
static HANDLE exports[BLOOD_DXGI_MAX_BANKS * BLOOD_DXGI_MAX_SLOTS];

void blood_dxgi_lock_context(void) { AcquireSRWLockExclusive(&submit); }
void blood_dxgi_unlock_context(void) { ReleaseSRWLockExclusive(&submit); }

static uint64_t pack_luid(LUID id) {
    return ((uint64_t)(uint32_t)id.HighPart << 32) | id.LowPart;
}

static HRESULT make_device(IDXGIAdapter *a, D3D_DRIVER_TYPE type) {
    const D3D_FEATURE_LEVEL levels[] = {D3D_FEATURE_LEVEL_11_1, D3D_FEATURE_LEVEL_11_0};
    /* Hardware video MFTs and native P010 require VIDEO_SUPPORT where the
     * adapter exposes a WDDM 1.2 video DDI; retry without it on WARP/older. */
    HRESULT hr = D3D11CreateDevice(a, type, NULL,
                                   D3D11_CREATE_DEVICE_BGRA_SUPPORT | D3D11_CREATE_DEVICE_VIDEO_SUPPORT,
                                   levels, ARRAYSIZE(levels), D3D11_SDK_VERSION, &device, NULL, &context);
    if (hr == E_INVALIDARG || hr == DXGI_ERROR_UNSUPPORTED || hr == E_FAIL) {
        hr = D3D11CreateDevice(a, type, NULL, D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                               levels, ARRAYSIZE(levels), D3D11_SDK_VERSION, &device, NULL, &context);
        if (hr == E_INVALIDARG) {
            hr = D3D11CreateDevice(a, type, NULL, D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                                   &levels[1], 1, D3D11_SDK_VERSION, &device, NULL, &context);
        }
    }
    return hr;
}

static void drop_device(void) {
    ID3D11DeviceContext_Release(context);
    ID3D11Device_Release(device);
    context = NULL;
    device = NULL;
    adapter = 0;
    native_planar_cache[0] = native_planar_cache[1] = 0;
    AcquireSRWLockExclusive(&info_lock);
    last_adapter_opened = 0;
    ReleaseSRWLockExclusive(&info_lock);
}

static int pin(uint64_t requested) {
    if (pins) {
        if (requested && requested != adapter) return BLOOD_DXGI_ADAPTER;
        ++pins;
        return 0;
    }
    IDXGIFactory1 *factory = NULL;
    if (SUCCEEDED(CreateDXGIFactory1(&IID_IDXGIFactory1, (void **)&factory))) {
        IDXGIAdapter1 *a;
        for (UINT i = 0; SUCCEEDED(IDXGIFactory1_EnumAdapters1(factory, i, &a)); ++i) {
            DXGI_ADAPTER_DESC1 d;
            if (SUCCEEDED(IDXGIAdapter1_GetDesc1(a, &d)) &&
                !(d.Flags & DXGI_ADAPTER_FLAG_SOFTWARE) &&
                !(d.VendorId == 0x1414 && d.DeviceId == 0x008c) &&
                (!requested || requested == pack_luid(d.AdapterLuid))) {
                make_device((IDXGIAdapter *)a, D3D_DRIVER_TYPE_UNKNOWN);
            }
            IDXGIAdapter1_Release(a);
            if (device) break;
        }
        IDXGIFactory1_Release(factory);
    }
    BOOL used_warp = FALSE;
    if (!device) {
        if (FAILED(make_device(NULL, D3D_DRIVER_TYPE_WARP))) return BLOOD_DXGI_ALLOC;
        used_warp = TRUE;
    }
    IDXGIDevice *dx = NULL;
    IDXGIAdapter *a = NULL;
    DXGI_ADAPTER_DESC desc;
    BOOL has_desc = FALSE;
    if (SUCCEEDED(ID3D11Device_QueryInterface(device, &IID_IDXGIDevice, (void **)&dx))) {
        IDXGIDevice_SetGPUThreadPriority(dx, 7);
        if (SUCCEEDED(IDXGIDevice_GetAdapter(dx, &a))) {
            if (SUCCEEDED(IDXGIAdapter_GetDesc(a, &desc))) {
                adapter = pack_luid(desc.AdapterLuid);
                has_desc = TRUE;
            }
            IDXGIAdapter_Release(a);
        }
        IDXGIDevice_Release(dx);
    }
    if (!adapter || (requested && requested != adapter)) {
        drop_device();
        return BLOOD_DXGI_ADAPTER;
    }
    pins = 1;
    AcquireSRWLockExclusive(&info_lock);
    last_adapter = adapter;
    last_adapter_opened = 1;
    if (has_desc) {
        last_adapter_warp = (used_warp || (desc.VendorId == 0x1414 && desc.DeviceId == 0x008c)) ? 1 : 0;
        int wn = WideCharToMultiByte(CP_UTF8, 0, desc.Description, -1, last_adapter_name, (int)sizeof(last_adapter_name), NULL, NULL);
        if (wn <= 0) last_adapter_name[0] = 0;
    }
    ReleaseSRWLockExclusive(&info_lock);
    return 0;
}

static void unpin(void) {
    if (--pins == 0) drop_device();
}

int32_t blood_dxgi_acquire(uint64_t luid, ID3D11Device **d, ID3D11DeviceContext **c) {
    if (!d || !c) return BLOOD_DXGI_INVALID;
    AcquireSRWLockExclusive(&registry);
    int rc = pin(luid);
    *d = rc ? NULL : device;
    *c = rc ? NULL : context;
    ReleaseSRWLockExclusive(&registry);
    return rc;
}

void blood_dxgi_release(void) {
    AcquireSRWLockExclusive(&registry);
    unpin();
    ReleaseSRWLockExclusive(&registry);
}

uint64_t blood_dxgi_adapter_luid(void) {
    AcquireSRWLockExclusive(&registry);
    uint64_t id = 0;
    if (!pin(0)) {
        id = adapter;
        unpin();
    }
    ReleaseSRWLockExclusive(&registry);
    return id;
}

int32_t blood_dxgi_adapter_info(uint64_t *luid, char *name, size_t cap, int32_t *warp, int32_t *opened) {
    AcquireSRWLockShared(&info_lock);
    int32_t has = last_adapter != 0 ? 1 : 0;
    if (luid) *luid = last_adapter;
    if (warp) *warp = last_adapter_warp;
    if (opened) *opened = last_adapter_opened;
    if (name && cap > 0) {
        size_t len = strlen(last_adapter_name);
        if (len >= cap) len = cap - 1;
        memcpy(name, last_adapter_name, len);
        name[len] = 0;
    }
    ReleaseSRWLockShared(&info_lock);
    return has;
}

static BOOL planar(DXGI_FORMAT f) { return f == DXGI_FORMAT_NV12 || f == DXGI_FORMAT_P010; }

static BOOL supported(DXGI_FORMAT f) {
    return planar(f) || f == DXGI_FORMAT_B8G8R8A8_UNORM || f == DXGI_FORMAT_R16G16B16A16_FLOAT;
}

static void release_surface(BloodDxgiSurface *s) {
    for (unsigned i = 0; i < 2; ++i) {
        if (s->texture[i]) ID3D11Texture2D_Release(s->texture[i]);
        s->texture[i] = NULL;
    }
}

static void reset_bank(Bank *b) {
    for (unsigned i = 0; i < b->count; ++i) release_surface(&b->slots[i].surface);
    for (unsigned i = 0; i < 2; ++i) {
        if (b->staging[i]) ID3D11Texture2D_Release(b->staging[i]);
    }
    memset(b, 0, sizeof(*b));
    unpin();
}

static HRESULT native_views(ID3D11Texture2D *texture, DXGI_FORMAT f) {
    /* OPTIONS2 has no per-format RTV flag. Create and release each typed view,
     * including the chroma plane, matching compositor.d3d11's D3D11.3 path. */
    ID3D11Device3 *v3 = NULL;
    D3D11_FEATURE_DATA_D3D11_OPTIONS2 options;
    if (SUCCEEDED(ID3D11Device_CheckFeatureSupport(device, D3D11_FEATURE_D3D11_OPTIONS2,
                                                   &options, sizeof(options)))) {
        ID3D11Device_QueryInterface(device, &IID_ID3D11Device3, (void **)&v3);
    }
    HRESULT hr = S_OK;
    ID3D11Resource *r = (ID3D11Resource *)texture;
    for (unsigned p = 0; p < 2 && SUCCEEDED(hr); ++p) {
        DXGI_FORMAT fmt = f == DXGI_FORMAT_P010
            ? (p ? DXGI_FORMAT_R16G16_UNORM : DXGI_FORMAT_R16_UNORM)
            : (p ? DXGI_FORMAT_R8G8_UNORM : DXGI_FORMAT_R8_UNORM);
        if (v3) {
            D3D11_SHADER_RESOURCE_VIEW_DESC1 sd = {0};
            sd.Format = fmt;
            sd.ViewDimension = D3D11_SRV_DIMENSION_TEXTURE2D;
            sd.Texture2D.MipLevels = 1;
            sd.Texture2D.PlaneSlice = p;
            D3D11_RENDER_TARGET_VIEW_DESC1 rd = {0};
            rd.Format = fmt;
            rd.ViewDimension = D3D11_RTV_DIMENSION_TEXTURE2D;
            rd.Texture2D.PlaneSlice = p;
            ID3D11ShaderResourceView1 *sv = NULL;
            ID3D11RenderTargetView1 *rv = NULL;
            hr = ID3D11Device3_CreateShaderResourceView1(v3, r, &sd, &sv);
            if (SUCCEEDED(hr)) hr = ID3D11Device3_CreateRenderTargetView1(v3, r, &rd, &rv);
            if (rv) ID3D11RenderTargetView1_Release(rv);
            if (sv) ID3D11ShaderResourceView1_Release(sv);
        } else {
            D3D11_SHADER_RESOURCE_VIEW_DESC sd = {0};
            sd.Format = fmt;
            sd.ViewDimension = D3D11_SRV_DIMENSION_TEXTURE2D;
            sd.Texture2D.MipLevels = 1;
            D3D11_RENDER_TARGET_VIEW_DESC rd = {0};
            rd.Format = fmt;
            rd.ViewDimension = D3D11_RTV_DIMENSION_TEXTURE2D;
            ID3D11ShaderResourceView *sv = NULL;
            ID3D11RenderTargetView *rv = NULL;
            hr = ID3D11Device_CreateShaderResourceView(device, r, &sd, &sv);
            if (SUCCEEDED(hr)) hr = ID3D11Device_CreateRenderTargetView(device, r, &rd, &rv);
            if (rv) ID3D11RenderTargetView_Release(rv);
            if (sv) ID3D11ShaderResourceView_Release(sv);
        }
    }
    if (v3) ID3D11Device3_Release(v3);
    return hr;
}

int32_t blood_dxgi_native_format(uint32_t format) {
    DXGI_FORMAT f = (DXGI_FORMAT)format;
    if (!supported(f)) return 0;
    AcquireSRWLockExclusive(&registry);
    int rc = 0;
    if (!pin(0)) {
        int slot = f == DXGI_FORMAT_NV12 ? 0 : f == DXGI_FORMAT_P010 ? 1 : -1;
        if (slot >= 0 && native_planar_cache[slot]) {
            rc = native_planar_cache[slot] == 2;
        } else {
            D3D11_TEXTURE2D_DESC d = {64, 64, 1, 1, f, {1, 0}, D3D11_USAGE_DEFAULT,
                D3D11_BIND_SHADER_RESOURCE | D3D11_BIND_RENDER_TARGET, 0, 0};
            ID3D11Texture2D *tex = NULL;
            HRESULT hr = ID3D11Device_CreateTexture2D(device, &d, NULL, &tex);
            if (SUCCEEDED(hr)) {
                hr = planar(f) ? native_views(tex, f) : S_OK;
                rc = SUCCEEDED(hr);
                ID3D11Texture2D_Release(tex);
            }
            if (slot >= 0 && hr != E_OUTOFMEMORY) native_planar_cache[slot] = rc ? 2 : 1;
        }
        unpin();
    }
    ReleaseSRWLockExclusive(&registry);
    return rc;
}

static int allocate(BloodDxgiSurface *s, UINT w, UINT h, DXGI_FORMAT f, BOOL shared) {
    s->width = w;
    s->height = h;
    s->format = f;
    D3D11_TEXTURE2D_DESC d = {w, h, 1, 1, f, {1, 0}, D3D11_USAGE_DEFAULT,
        D3D11_BIND_SHADER_RESOURCE | D3D11_BIND_RENDER_TARGET, 0, 0};
    if (shared) d.MiscFlags = D3D11_RESOURCE_MISC_SHARED_NTHANDLE | D3D11_RESOURCE_MISC_SHARED_KEYEDMUTEX;
    HRESULT hr = ID3D11Device_CreateTexture2D(device, &d, NULL, &s->texture[0]);
    if (SUCCEEDED(hr)) {
        hr = planar(f) ? native_views(s->texture[0], f) : S_OK;
        if (SUCCEEDED(hr)) return 0;
        release_surface(s);
    }
    if (hr == E_OUTOFMEMORY) return BLOOD_DXGI_ALLOC;
    if (!planar(f) || shared) return BLOOD_DXGI_UNSUPPORTED;

    /* Some drivers cannot create P010 at all. Keep both planes on the GPU.
     * Never pass a single-plane texture off as a native shareable resource. */
    for (unsigned p = 0; p < 2; ++p) {
        d.Width = w >> p;
        d.Height = h >> p;
        d.Format = f == DXGI_FORMAT_P010
            ? (p ? DXGI_FORMAT_R16G16_UNORM : DXGI_FORMAT_R16_UNORM)
            : (p ? DXGI_FORMAT_R8G8_UNORM : DXGI_FORMAT_R8_UNORM);
        if (FAILED(ID3D11Device_CreateTexture2D(device, &d, NULL, &s->texture[p])))
            return BLOOD_DXGI_ALLOC;
    }
    return 0;
}

// The upper word of a frame token is a logical name. Limit the number of
// live banks, not the names the engine may choose. Caller holds registry.
static Bank *named_bank(uint16_t name) {
    Bank *empty = NULL;
    for (unsigned i = 0; i < BLOOD_DXGI_MAX_BANKS; ++i) {
        Bank *b = &banks[i];
        if (b->count && b->name == name) return b;
        if (!b->count && !empty) empty = b;
    }
    return empty;
}

int32_t blood_dxgi_alloc_bank(uint16_t n, uint16_t count, uint32_t w, uint32_t h,
                              uint32_t format, uint32_t flags, uint64_t luid) {
    DXGI_FORMAT f = (DXGI_FORMAT)format;
    if (!supported(f)) return BLOOD_DXGI_UNSUPPORTED;
    if (!count || count > BLOOD_DXGI_MAX_SLOTS ||
        !w || !h || w > 16384 || h > 16384 || (flags & ~BLOOD_DXGI_SHARED) ||
        (planar(f) && ((w | h) & 1))) return BLOOD_DXGI_INVALID;
    AcquireSRWLockExclusive(&registry);
    Bank *b = named_bank(n);
    int rc = !b || b->count ? BLOOD_DXGI_IN_USE : pin(luid);
    if (!rc) {
        b->name = n;
        b->count = count;
        for (unsigned i = 0; i < count; ++i) {
            rc = allocate(&b->slots[i].surface, w, h, f, flags & BLOOD_DXGI_SHARED);
            if (rc) {
                reset_bank(b);
                break;
            }
        }
    }
    ReleaseSRWLockExclusive(&registry);
    return rc;
}

int32_t blood_dxgi_free_bank(uint16_t n) {
    AcquireSRWLockExclusive(&registry);
    Bank *b = named_bank(n);
    int rc = b && b->count ? 0 : BLOOD_DXGI_STALE;
    if (!rc) reset_bank(b);
    ReleaseSRWLockExclusive(&registry);
    return rc;
}

static Bank *bank_for(uint64_t t) {
    return (uint16_t)(t >> 32) < BLOOD_DXGI_MAX_SLOTS && (uint32_t)t ? named_bank((uint16_t)(t >> 48)) : NULL;
}

static Slot *lookup(uint64_t t) {
    Bank *b = bank_for(t);
    uint16_t i = (uint16_t)(t >> 32);
    if (!b || i >= b->count) return NULL;
    Slot *s = &b->slots[i];
    return s->active && s->generation == (uint32_t)t ? s : NULL;
}

static int activate(Slot *s, uint32_t gen) {
    if (s->active) return s->generation == gen ? BLOOD_DXGI_IN_USE : BLOOD_DXGI_STALE;
    if (gen <= s->generation) return BLOOD_DXGI_STALE;
    s->generation = gen;
    s->active = TRUE;
    return 0;
}

int32_t blood_dxgi_activate(uint64_t t) {
    AcquireSRWLockExclusive(&registry);
    Bank *b = bank_for(t);
    uint16_t i = (uint16_t)(t >> 32);
    int rc = b && !b->external && i < b->count
        ? activate(&b->slots[i], (uint32_t)t) : BLOOD_DXGI_INVALID;
    ReleaseSRWLockExclusive(&registry);
    return rc;
}

static int retire(uint64_t t, BOOL external) {
    AcquireSRWLockExclusive(&registry);
    Slot *s = lookup(t);
    int rc = !s ? BLOOD_DXGI_STALE : bank_for(t)->external != external ? BLOOD_DXGI_INVALID : 0;
    if (!rc) {
        s->active = FALSE;
        if (external) release_surface(&s->surface);
    }
    ReleaseSRWLockExclusive(&registry);
    return rc;
}

int32_t blood_dxgi_deactivate(uint64_t t) { return retire(t, FALSE); }
int32_t blood_dxgi_unbind(uint64_t t) { return retire(t, TRUE); }

static void retain_surface(BloodDxgiSurface *s) {
    ID3D11Texture2D_AddRef(s->texture[0]);
    if (s->texture[1]) ID3D11Texture2D_AddRef(s->texture[1]);
}

static int bind(uint64_t t, BloodDxgiSurface surface) {
    Bank *b = bank_for(t);
    if (!b) return BLOOD_DXGI_INVALID;
    if (b->count && !b->external) return BLOOD_DXGI_IN_USE;
    if (!b->count) {
        ++pins;
        b->name = (uint16_t)(t >> 48);
        b->external = TRUE;
        b->count = BLOOD_DXGI_MAX_SLOTS;
    }
    Slot *s = &b->slots[(uint16_t)(t >> 32)];
    int rc = activate(s, (uint32_t)t);
    if (!rc) {
        s->surface = surface;
        retain_surface(&s->surface);
    }
    return rc;
}

static int bind_texture(uint64_t t, ID3D11Texture2D *tex) {
    D3D11_TEXTURE2D_DESC d;
    ID3D11Texture2D_GetDesc(tex, &d);
    if (!supported(d.Format) || d.MipLevels != 1 || d.ArraySize != 1 || d.SampleDesc.Count != 1)
        return BLOOD_DXGI_UNSUPPORTED;
    ID3D11Device *owner;
    ID3D11Texture2D_GetDevice(tex, &owner);
    BOOL same = owner == device;
    ID3D11Device_Release(owner);
    if (!same) return BLOOD_DXGI_ADAPTER;
    return bind(t, (BloodDxgiSurface){{tex, NULL}, d.Format, d.Width, d.Height});
}

int32_t blood_dxgi_bind_external(uint64_t t, ID3D11Texture2D *tex) {
    if (!tex) return BLOOD_DXGI_INVALID;
    AcquireSRWLockExclusive(&registry);
    int rc = device ? bind_texture(t, tex) : BLOOD_DXGI_ADAPTER;
    ReleaseSRWLockExclusive(&registry);
    return rc;
}

int32_t blood_dxgi_alias_external(uint64_t dst, uint64_t src) {
    AcquireSRWLockExclusive(&registry);
    Slot *s = lookup(src);
    int rc = s ? bind(dst, s->surface) : BLOOD_DXGI_STALE;
    ReleaseSRWLockExclusive(&registry);
    return rc;
}

int32_t blood_dxgi_copy_surface(uint64_t t, BloodDxgiSurface *out) {
    if (!out) return BLOOD_DXGI_INVALID;
    AcquireSRWLockShared(&registry);
    Slot *s = lookup(t);
    if (s) {
        *out = s->surface;
        retain_surface(out);
    } else memset(out, 0, sizeof(*out));
    ReleaseSRWLockShared(&registry);
    return s ? 0 : BLOOD_DXGI_STALE;
}

ID3D11Texture2D *blood_dxgi_copy_texture(uint64_t t) {
    AcquireSRWLockShared(&registry);
    Slot *s = lookup(t);
    ID3D11Texture2D *tex = s && !s->surface.texture[1] ? s->surface.texture[0] : NULL;
    if (tex) ID3D11Texture2D_AddRef(tex);
    ReleaseSRWLockShared(&registry);
    return tex;
}

int32_t blood_dxgi_is_split(uint64_t t) {
    AcquireSRWLockShared(&registry);
    Slot *s = lookup(t);
    int rc = s ? s->surface.texture[1] != NULL : BLOOD_DXGI_STALE;
    ReleaseSRWLockShared(&registry);
    return rc;
}

int32_t blood_dxgi_create_shared_handle(uint64_t t, uint64_t *out) {
    if (!out) return BLOOD_DXGI_INVALID;
    *out = 0;
    AcquireSRWLockExclusive(&registry);
    Slot *s = lookup(t);
    int rc = !s ? BLOOD_DXGI_STALE : BLOOD_DXGI_UNSUPPORTED;
    IDXGIResource1 *r = NULL;
    if (s && !s->surface.texture[1] && SUCCEEDED(ID3D11Texture2D_QueryInterface(
            s->surface.texture[0], &IID_IDXGIResource1, (void **)&r))) {
        size_t i = 0;
        while (i < ARRAYSIZE(exports) && exports[i]) ++i;
        if (i == ARRAYSIZE(exports)) rc = BLOOD_DXGI_ALLOC;
        else if (SUCCEEDED(IDXGIResource1_CreateSharedHandle(r, NULL,
                     DXGI_SHARED_RESOURCE_READ | DXGI_SHARED_RESOURCE_WRITE, NULL, &exports[i]))) {
            *out = (uintptr_t)exports[i];
            rc = 0;
        }
        IDXGIResource1_Release(r);
    }
    ReleaseSRWLockExclusive(&registry);
    return rc;
}

int32_t blood_dxgi_close_shared_handle(uint64_t h) {
    if (!h) return BLOOD_DXGI_INVALID;
    AcquireSRWLockExclusive(&registry);
    int rc = BLOOD_DXGI_STALE;
    for (size_t i = 0; i < ARRAYSIZE(exports); ++i) {
        if ((uintptr_t)exports[i] == h) {
            rc = CloseHandle(exports[i]) ? 0 : BLOOD_DXGI_INVALID;
            exports[i] = NULL;
            break;
        }
    }
    ReleaseSRWLockExclusive(&registry);
    return rc;
}

int32_t blood_dxgi_import_shared_handle(uint64_t t, uint64_t h) {
    if (!h || (uint16_t)(t >> 32) >= BLOOD_DXGI_MAX_SLOTS || !(uint32_t)t) return BLOOD_DXGI_INVALID;
    AcquireSRWLockExclusive(&registry);
    int rc = pin(0);
    if (!rc) {
        ID3D11Device1 *v1 = NULL;
        rc = BLOOD_DXGI_UNSUPPORTED;
        if (SUCCEEDED(ID3D11Device_QueryInterface(device, &IID_ID3D11Device1, (void **)&v1))) {
            ID3D11Texture2D *tex = NULL;
            if (SUCCEEDED(ID3D11Device1_OpenSharedResource1(v1, (HANDLE)(uintptr_t)h,
                                                           &IID_ID3D11Texture2D, (void **)&tex))) {
                rc = bind_texture(t, tex);
                ID3D11Texture2D_Release(tex);
            }
            ID3D11Device1_Release(v1);
        }
        unpin();
    }
    ReleaseSRWLockExclusive(&registry);
    return rc;
}

static int sync_key(uint64_t t, uint64_t key, BOOL acquire, UINT timeout) {
    BloodDxgiSurface s;
    int rc = blood_dxgi_copy_surface(t, &s);
    if (rc) return rc;
    IDXGIKeyedMutex *mutex = NULL;
    rc = BLOOD_DXGI_UNSUPPORTED;
    if (SUCCEEDED(ID3D11Texture2D_QueryInterface(s.texture[0], &IID_IDXGIKeyedMutex, (void **)&mutex))) {
        HRESULT hr = acquire ? IDXGIKeyedMutex_AcquireSync(mutex, key, timeout)
                             : IDXGIKeyedMutex_ReleaseSync(mutex, key);
        rc = hr == S_OK ? 0 : hr == WAIT_TIMEOUT ? BLOOD_DXGI_TIMEOUT : BLOOD_DXGI_INVALID;
        IDXGIKeyedMutex_Release(mutex);
    }
    release_surface(&s);
    return rc;
}

int32_t blood_dxgi_acquire_key(uint64_t t, uint64_t key, uint32_t timeout) {
    return sync_key(t, key, TRUE, timeout);
}

int32_t blood_dxgi_release_key(uint64_t t, uint64_t key) {
    return sync_key(t, key, FALSE, 0);
}

static int layout(Slot *slot, UINT p, UINT *w, UINT *h, UINT *pitch) {
    if (!slot) return BLOOD_DXGI_STALE;
    BloodDxgiSurface *s = &slot->surface;
    if (p > (unsigned)planar(s->format)) return BLOOD_DXGI_INVALID;
    *w = s->width >> p;
    *h = s->height >> p;
    unsigned bytes = s->format == DXGI_FORMAT_NV12 ? 1 : s->format == DXGI_FORMAT_P010 ? 2 :
                     s->format == DXGI_FORMAT_B8G8R8A8_UNORM ? 4 : 8;
    *pitch = s->width * bytes;
    return 0;
}

int32_t blood_dxgi_plane_info(uint64_t t, uint32_t p, uint32_t *w, uint32_t *h, uint32_t *pitch) {
    if (!w || !h || !pitch) return BLOOD_DXGI_INVALID;
    AcquireSRWLockShared(&registry);
    int rc = layout(lookup(t), p, w, h, pitch);
    ReleaseSRWLockShared(&registry);
    return rc;
}

static int transfer(uint64_t t, UINT p, uint8_t *dst, const uint8_t *src, size_t len,
                    UINT stride, UINT *pitch, UINT *height) {
    Slot *slot = lookup(t);
    UINT w;
    int rc = layout(slot, p, &w, height, pitch);
    if (rc) return rc;
    if (!src) stride = *pitch;
    if (stride < *pitch || len < (size_t)(*height - 1) * stride + *pitch) return BLOOD_DXGI_RANGE;
    BloodDxgiSurface *s = &slot->surface;
    unsigned index = s->texture[1] ? p : 0;
    ID3D11Texture2D *tex = s->texture[index];
    ID3D11Texture2D **stage = &bank_for(t)->staging[index];
    D3D11_TEXTURE2D_DESC d;
    ID3D11Texture2D_GetDesc(tex, &d);
    if (*stage) {
        D3D11_TEXTURE2D_DESC old;
        ID3D11Texture2D_GetDesc(*stage, &old);
        if (old.Width != d.Width || old.Height != d.Height || old.Format != d.Format) {
            ID3D11Texture2D_Release(*stage);
            *stage = NULL;
        }
    }
    if (!*stage) {
        d.Usage = D3D11_USAGE_STAGING;
        d.BindFlags = d.MiscFlags = 0;
        d.CPUAccessFlags = D3D11_CPU_ACCESS_READ | D3D11_CPU_ACCESS_WRITE;
        if (FAILED(ID3D11Device_CreateTexture2D(device, &d, NULL, stage))) return BLOOD_DXGI_ALLOC;
    }
    ID3D11Resource *gpu = (ID3D11Resource *)tex;
    ID3D11Resource *cpu = (ID3D11Resource *)*stage;
    /* The other plane must survive an upload into a native planar texture. */
    BOOL packed = planar(d.Format);
    if (!src || packed) ID3D11DeviceContext_CopySubresourceRegion(context, cpu, 0, 0, 0, 0, gpu, 0, NULL);
    D3D11_MAPPED_SUBRESOURCE m;
    if (FAILED(ID3D11DeviceContext_Map(context, cpu, 0, src ? D3D11_MAP_READ_WRITE : D3D11_MAP_READ, 0, &m)))
        return BLOOD_DXGI_ALLOC;
    uint8_t *row = (uint8_t *)m.pData;
    if (packed && p) row += (size_t)m.RowPitch * d.Height;
    for (unsigned y = 0; y < *height; ++y, row += m.RowPitch) {
        if (src) memcpy(row, src + (size_t)y * stride, *pitch);
        else memcpy(dst + (size_t)y * stride, row, *pitch);
    }
    ID3D11DeviceContext_Unmap(context, cpu, 0);
    if (src) ID3D11DeviceContext_CopySubresourceRegion(context, gpu, 0, 0, 0, 0, cpu, 0, NULL);
    return 0;
}

int32_t blood_dxgi_read_plane(uint64_t t, uint32_t p, uint8_t *dst,
                              size_t len, uint32_t *pitch, uint32_t *height) {
    if (!dst || !pitch || !height) return BLOOD_DXGI_INVALID;
    blood_dxgi_lock_context();
    AcquireSRWLockExclusive(&registry);
    int rc = transfer(t, p, dst, NULL, len, 0, pitch, height);
    ReleaseSRWLockExclusive(&registry);
    blood_dxgi_unlock_context();
    return rc;
}

int32_t blood_dxgi_write_plane(uint64_t t, uint32_t p, const uint8_t *src, size_t len, uint32_t stride) {
    if (!src) return BLOOD_DXGI_INVALID;
    UINT pitch, height;
    blood_dxgi_lock_context();
    AcquireSRWLockExclusive(&registry);
    int rc = transfer(t, p, NULL, src, len, stride, &pitch, &height);
    ReleaseSRWLockExclusive(&registry);
    blood_dxgi_unlock_context();
    return rc;
}
