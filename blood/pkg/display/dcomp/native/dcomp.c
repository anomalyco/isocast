#define WIN32_LEAN_AND_MEAN
#define COBJMACROS
#include <initguid.h>
#include "../../../frame/dxgi/include/blood_dxgi.h"
#include <dxgi1_6.h>
#include <stdlib.h>
#include <string.h>

enum { BAD_OUTPUT = -1, CONFIG = -2, MISSING = -3, DISABLED = -4, FULL = -5 };
enum { LIVE, BLACKOUT, CLEAR, FREEZE };
enum { PAUSE, RUN, WHILE_CAPTURED };
enum { FULLSCREEN = 1, TOPMOST = 2, HIDDEN = 4 };
enum { ADDED = 1, REMOVED, CHANGED, OCCLUDED, CLOSED, RELEASED };
enum { MAX_SCREENS = 64, MAX_LEASES = 64 };

typedef struct {
    UINT id, mirror, width, height, num, den, scale, flags, length;
    int32_t x, y;
    uint8_t name[256];
} Screen;
typedef struct {
    uint64_t token;
    UINT kind, flags;
    Screen screen;
} Event;

typedef HRESULT (WINAPI *MonitorDpi)(HMONITOR, int, UINT *, UINT *);
typedef struct {
    Screen *rows;
    size_t capacity, count;
    MonitorDpi dpi;
    IDXGIFactory1 *factory;
} Screens;

static UINT screen_id(const WCHAR *name) {
    UINT hash = 2166136261u;
    for (; *name; ++name) hash = (hash ^ *name) * 16777619u;
    return hash ? hash : 1;
}

static BOOL hdr_capable(IDXGIFactory1 *factory, HMONITOR monitor) {
    if (!factory) return FALSE;
    IDXGIAdapter1 *adapter;
    for (UINT i = 0; SUCCEEDED(IDXGIFactory1_EnumAdapters1(factory, i, &adapter)); ++i) {
        IDXGIOutput *out;
        for (UINT j = 0; SUCCEEDED(IDXGIAdapter1_EnumOutputs(adapter, j, &out)); ++j) {
            DXGI_OUTPUT_DESC desc;
            if (SUCCEEDED(IDXGIOutput_GetDesc(out, &desc)) && desc.Monitor == monitor) {
                IDXGIOutput6 *six = NULL;
                BOOL hdr = FALSE;
                if (SUCCEEDED(IDXGIOutput_QueryInterface(out, &IID_IDXGIOutput6, (void **)&six))) {
                    DXGI_OUTPUT_DESC1 advanced;
                    hdr = SUCCEEDED(IDXGIOutput6_GetDesc1(six, &advanced)) &&
                          advanced.ColorSpace == DXGI_COLOR_SPACE_RGB_FULL_G2084_NONE_P2020;
                    IDXGIOutput6_Release(six);
                }
                IDXGIOutput_Release(out);
                IDXGIAdapter1_Release(adapter);
                return hdr;
            }
            IDXGIOutput_Release(out);
        }
        IDXGIAdapter1_Release(adapter);
    }
    return FALSE;
}

static BOOL CALLBACK collect(HMONITOR monitor, HDC dc, LPRECT rect, LPARAM param) {
    (void)dc;
    (void)rect;
    Screens *list = (Screens *)param;
    MONITORINFOEXW info = {0};
    info.cbSize = sizeof(info);
    if (!GetMonitorInfoW(monitor, (MONITORINFO *)&info)) return TRUE;
    if (list->count == list->capacity) { ++list->count; return FALSE; }
    Screen *s = &list->rows[list->count++];
    *s = (Screen){0};
    s->id = screen_id(info.szDevice);
    s->x = info.rcMonitor.left;
    s->y = info.rcMonitor.top;
    s->width = info.rcMonitor.right - s->x;
    s->height = info.rcMonitor.bottom - s->y;
    s->flags = (info.dwFlags & MONITORINFOF_PRIMARY) ? 1 : 0;
    if (hdr_capable(list->factory, monitor)) s->flags |= 4;
    UINT x = 96, y = 96;
    if (!list->dpi || FAILED(list->dpi(monitor, 0, &x, &y)) || !x) x = 96;
    s->scale = (x * 1000 + 48) / 96;
    DEVMODEW mode = {0};
    mode.dmSize = sizeof(mode);
    s->num = EnumDisplaySettingsW(info.szDevice, ENUM_CURRENT_SETTINGS, &mode) &&
             mode.dmDisplayFrequency > 1 ? mode.dmDisplayFrequency : 60;
    s->den = 1;
    DISPLAY_DEVICEW device = {0};
    device.cb = sizeof(device);
    const WCHAR *name = EnumDisplayDevicesW(info.szDevice, 0, &device, 0) && *device.DeviceString ?
                        device.DeviceString : info.szDevice;
    int n = WideCharToMultiByte(CP_UTF8, 0, name, -1, (char *)s->name, sizeof(s->name), NULL, NULL);
    if (n > 1) s->length = (UINT)n - 1;
    return TRUE;
}

// Keep fractional refresh rates where the display path reports one.
static void refresh_rates(Screen *rows, size_t count) {
    UINT paths, modes;
    if (GetDisplayConfigBufferSizes(QDC_ONLY_ACTIVE_PATHS, &paths, &modes) != ERROR_SUCCESS ||
        paths > 512 || modes > 2048 || !paths || !modes) return;
    DISPLAYCONFIG_PATH_INFO *path = calloc(paths, sizeof(*path));
    DISPLAYCONFIG_MODE_INFO *mode = calloc(modes, sizeof(*mode));
    if (path && mode && QueryDisplayConfig(QDC_ONLY_ACTIVE_PATHS, &paths, path, &modes, mode, NULL) == ERROR_SUCCESS) {
        for (UINT i = 0; i < paths; ++i) {
            DISPLAYCONFIG_SOURCE_DEVICE_NAME name = {0};
            name.header.type = DISPLAYCONFIG_DEVICE_INFO_GET_SOURCE_NAME;
            name.header.size = sizeof(name);
            name.header.adapterId = path[i].sourceInfo.adapterId;
            name.header.id = path[i].sourceInfo.id;
            DISPLAYCONFIG_RATIONAL rate = path[i].targetInfo.refreshRate;
            if (!rate.Numerator || !rate.Denominator || DisplayConfigGetDeviceInfo(&name.header)) continue;
            UINT id = screen_id(name.viewGdiDeviceName);
            for (size_t j = 0; j < count; ++j) {
                if (rows[j].id != id) continue;
                rows[j].num = rate.Numerator;
                rows[j].den = rate.Denominator;
            }
        }
    }
    free(path);
    free(mode);
}

int32_t blood_dcomp_list_screens(Screen *rows, size_t cap) {
    if (cap && !rows) return CONFIG;
    Screens list = {.rows = rows, .capacity = cap};
    HMODULE lib = LoadLibraryExW(L"shcore.dll", NULL, LOAD_LIBRARY_SEARCH_SYSTEM32);
    if (lib) list.dpi = (MonitorDpi)GetProcAddress(lib, "GetDpiForMonitor");
    CreateDXGIFactory1(&IID_IDXGIFactory1, (void **)&list.factory);
    DPI_AWARENESS_CONTEXT old = SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
    EnumDisplayMonitors(NULL, NULL, collect, (LPARAM)&list);
    if (old) SetThreadDpiAwarenessContext(old);
    if (list.factory) IDXGIFactory1_Release(list.factory);
    if (lib) FreeLibrary(lib);
    if (list.count > cap) return FULL;
    if (list.count) refresh_rates(rows, list.count);
    return (int32_t)list.count;
}

// dcomp.h uses C++ references and overloads. These are the public v1 COM
// prefixes through the last used method. Never link the optional DLL.
typedef struct Composition Composition;
typedef struct Target Target;
typedef struct Visual Visual;
typedef struct {
    IUnknownVtbl unknown;
    HRESULT (STDMETHODCALLTYPE *Commit)(Composition *);
    FARPROC wait, statistics;
    HRESULT (STDMETHODCALLTYPE *CreateTargetForHwnd)(Composition *, HWND, BOOL, Target **);
    HRESULT (STDMETHODCALLTYPE *CreateVisual)(Composition *, Visual **);
} CompositionVtbl;
typedef struct {
    IUnknownVtbl unknown;
    HRESULT (STDMETHODCALLTYPE *SetRoot)(Target *, Visual *);
} TargetVtbl;
typedef struct {
    IUnknownVtbl unknown;
    FARPROC offsets[4], transforms[2], parent, effect, interpolation, border, clips[2];
    HRESULT (STDMETHODCALLTYPE *SetContent)(Visual *, IUnknown *);
} VisualVtbl;
struct Composition { const CompositionVtbl *lpVtbl; };
struct Target { const TargetVtbl *lpVtbl; };
struct Visual { const VisualVtbl *lpVtbl; };
typedef HRESULT (WINAPI *CreateDevice)(IDXGIDevice *, REFIID, void **);

typedef struct {
    HMODULE library;
    Composition *device;
    Target *target;
    Visual *visual;
} Tree;

typedef struct {
    uint64_t key, minimum, epoch, front;
    uint64_t pending[MAX_LEASES];
    UINT pending_count, mode, policy, width, height, flags, target, present_flags;
    BOOL captured, hidden, occluded, visibility_event, closed, close_event, dirty, resize;
    double period, next;
    HWND hwnd;
    ID3D11Device *device;
    ID3D11DeviceContext *context;
    IDXGISwapChain1 *chain;
    Tree tree;
    Screen screens[MAX_SCREENS];
    int count;
} Output;

static void detach(Tree *t) {
    if (t->target) t->target->lpVtbl->SetRoot(t->target, NULL);
    if (t->visual) t->visual->lpVtbl->SetContent(t->visual, NULL);
    if (t->device) t->device->lpVtbl->Commit(t->device);
    if (t->visual) IUnknown_Release((IUnknown *)t->visual);
    if (t->target) IUnknown_Release((IUnknown *)t->target);
    if (t->device) IUnknown_Release((IUnknown *)t->device);
    if (t->library) FreeLibrary(t->library);
    *t = (Tree){0};
}

static BOOL composition(Output *o, IDXGIFactory2 *factory, IDXGIDevice *dx, DXGI_SWAP_CHAIN_DESC1 desc) {
    static const GUID iid = {0xc37ea93a,0xe7aa,0x450d,{0xb1,0x6f,0x97,0x46,0xcb,0x04,0x07,0xf3}};
    Tree *t = &o->tree;
    t->library = LoadLibraryExW(L"dcomp.dll", NULL, LOAD_LIBRARY_SEARCH_SYSTEM32);
    if (!t->library) return FALSE;
    CreateDevice create = (CreateDevice)GetProcAddress(t->library, "DCompositionCreateDevice");
    // Flip sequential and stretch are supported on the original composition API.
    desc.SwapEffect = DXGI_SWAP_EFFECT_FLIP_SEQUENTIAL;
    desc.AlphaMode = DXGI_ALPHA_MODE_PREMULTIPLIED;
    if (create && SUCCEEDED(create(dx, &iid, (void **)&t->device)) &&
        SUCCEEDED(t->device->lpVtbl->CreateTargetForHwnd(t->device, o->hwnd, TRUE, &t->target)) &&
        SUCCEEDED(t->device->lpVtbl->CreateVisual(t->device, &t->visual)) &&
        SUCCEEDED(IDXGIFactory2_CreateSwapChainForComposition(factory, (IUnknown *)o->device, &desc, NULL, &o->chain)) &&
        SUCCEEDED(t->visual->lpVtbl->SetContent(t->visual, (IUnknown *)o->chain)) &&
        SUCCEEDED(t->target->lpVtbl->SetRoot(t->target, t->visual)) &&
        SUCCEEDED(t->device->lpVtbl->Commit(t->device))) return TRUE;
    detach(t);
    if (o->chain) { IDXGISwapChain1_Release(o->chain); o->chain = NULL; }
    return FALSE;
}

static BOOL create_chain(Output *o) {
    IDXGIDevice *dx = NULL;
    IDXGIAdapter *adapter = NULL;
    IDXGIFactory2 *factory = NULL;
    IDXGIFactory5 *five = NULL;
    BOOL ok = FALSE;
    if (blood_dxgi_acquire(0, &o->device, &o->context) ||
        FAILED(ID3D11Device_QueryInterface(o->device, &IID_IDXGIDevice, (void **)&dx)) ||
        FAILED(IDXGIDevice_GetAdapter(dx, &adapter)) ||
        FAILED(IDXGIAdapter_GetParent(adapter, &IID_IDXGIFactory2, (void **)&factory))) goto done;
    DXGI_SWAP_CHAIN_DESC1 desc = {0};
    desc.Width = o->width;
    desc.Height = o->height;
    desc.Format = DXGI_FORMAT_B8G8R8A8_UNORM;
    desc.BufferUsage = DXGI_USAGE_RENDER_TARGET_OUTPUT;
    desc.BufferCount = 2;
    desc.SampleDesc.Count = 1;
    desc.Scaling = DXGI_SCALING_STRETCH;
    if (composition(o, factory, dx, desc)) {
        ok = TRUE;
    } else {
        BOOL tearing = FALSE;
        if (SUCCEEDED(IDXGIFactory2_QueryInterface(factory, &IID_IDXGIFactory5, (void **)&five)) &&
            SUCCEEDED(IDXGIFactory5_CheckFeatureSupport(five, DXGI_FEATURE_PRESENT_ALLOW_TEARING,
                                                        &tearing, sizeof(tearing))) && tearing) {
            desc.Flags = DXGI_SWAP_CHAIN_FLAG_ALLOW_TEARING;
            o->present_flags = DXGI_PRESENT_ALLOW_TEARING;
        }
        desc.SwapEffect = DXGI_SWAP_EFFECT_FLIP_DISCARD;
        desc.AlphaMode = DXGI_ALPHA_MODE_IGNORE;
        HRESULT hr = IDXGIFactory2_CreateSwapChainForHwnd(factory, (IUnknown *)o->device, o->hwnd,
                                                           &desc, NULL, NULL, &o->chain);
        if (FAILED(hr) && desc.Flags) {
            desc.Flags = o->present_flags = 0;
            hr = IDXGIFactory2_CreateSwapChainForHwnd(factory, (IUnknown *)o->device, o->hwnd,
                                                       &desc, NULL, NULL, &o->chain);
        }
        ok = SUCCEEDED(hr);
    }
    if (ok) IDXGIFactory2_MakeWindowAssociation(factory, o->hwnd, DXGI_MWA_NO_ALT_ENTER);
done:
    if (five) IDXGIFactory5_Release(five);
    if (factory) IDXGIFactory2_Release(factory);
    if (adapter) IDXGIAdapter_Release(adapter);
    if (dx) IDXGIDevice_Release(dx);
    return ok;
}

static void rescale(Output *o) {
    if (!o->resize) return;
    o->resize = FALSE;
    RECT r;
    if (!o->tree.device || !GetClientRect(o->hwnd, &r) || !r.right || !r.bottom) return;
    IDXGISwapChain2 *chain = NULL;
    if (SUCCEEDED(IDXGISwapChain1_QueryInterface(o->chain, &IID_IDXGISwapChain2, (void **)&chain))) {
        DXGI_MATRIX_3X2_F scale = {(float)r.right / o->width, 0, 0, (float)r.bottom / o->height, 0, 0};
        IDXGISwapChain2_SetMatrixTransform(chain, &scale);
        IDXGISwapChain2_Release(chain);
    }
}
// Only the creating thread dispatches messages or uses a swap chain. A
// thread reservation protects slot reuse without holding locks in User32.
typedef struct {
    volatile LONG thread;
    UINT generation;
    Output output;
} Slot;
static Slot slots[32];
static INIT_ONCE registered = INIT_ONCE_STATIC_INIT;
static const WCHAR class_name[] = L"Blood.Display.DComp.v1";

static BOOL mine(Slot *slot) {
    return (DWORD)InterlockedCompareExchange(&slot->thread, 0, 0) == GetCurrentThreadId();
}

static Output *lookup(uint64_t key) {
    UINT i = (UINT)key;
    if (!key || i >= ARRAYSIZE(slots) || !mine(&slots[i])) return NULL;
    Output *o = &slots[i].output;
    return o->key == key ? o : NULL;
}

static void visibility(Output *o) {
    BOOL hidden = !IsWindowVisible(o->hwnd) || IsIconic(o->hwnd) || o->occluded;
    if (hidden == o->hidden) return;
    o->hidden = hidden;
    o->visibility_event = TRUE;
}

static void finish(Output *o) {
    if (o->closed) return;
    o->closed = o->close_event = TRUE;
    if (o->front) o->pending[o->pending_count++] = o->front;
    o->front = 0;
}

static LRESULT CALLBACK window_proc(HWND hwnd, UINT msg, WPARAM wp, LPARAM lp) {
    Output *o = (Output *)GetWindowLongPtrW(hwnd, GWLP_USERDATA);
    if (msg == WM_NCCREATE) {
        o = (Output *)((CREATESTRUCTW *)lp)->lpCreateParams;
        o->hwnd = hwnd;
        SetWindowLongPtrW(hwnd, GWLP_USERDATA, (LONG_PTR)o);
    }
    if (o) {
        switch (msg) {
        case WM_DISPLAYCHANGE:
            o->dirty = TRUE;
            break;
        case WM_DPICHANGED: {
            RECT *r = (RECT *)lp;
            o->dirty = o->resize = TRUE;
            SetWindowPos(hwnd, NULL, r->left, r->top, r->right - r->left, r->bottom - r->top,
                         SWP_NOACTIVATE | SWP_NOZORDER);
            return 0;
        }
        case WM_SIZE:
            o->resize = TRUE;
            visibility(o);
            break;
        case WM_SHOWWINDOW:
        case WM_WINDOWPOSCHANGED:
            visibility(o);
            break;
        case WM_CLOSE:
            finish(o);
            ShowWindow(hwnd, SW_HIDE);
            return 0;
        case WM_NCDESTROY:
            finish(o);
            o->hwnd = NULL;
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
            break;
        }
    }
    return DefWindowProcW(hwnd, msg, wp, lp);
}

static BOOL CALLBACK register_class(PINIT_ONCE once, PVOID arg, PVOID *context) {
    (void)once;
    (void)arg;
    (void)context;
    WNDCLASSW c = {0};
    c.lpfnWndProc = window_proc;
    c.hInstance = GetModuleHandleW(NULL);
    c.hCursor = LoadCursorW(NULL, MAKEINTRESOURCEW(32512));
    c.lpszClassName = class_name;
    return RegisterClassW(&c) != 0;
}

static BOOL set_rate(Output *o, uint64_t num, uint64_t den) {
    if ((!num != !den) || (den && (double)num / den > 141120000.0)) return FALSE;
    LARGE_INTEGER freq;
    QueryPerformanceFrequency(&freq);
    o->period = num ? (double)freq.QuadPart * (double)den / (double)num : 0;
    o->next = 0;
    return TRUE;
}

static void destroy(Slot *slot) {
    Output *o = &slot->output;
    detach(&o->tree);
    if (o->chain) IDXGISwapChain1_Release(o->chain);
    if (o->hwnd) DestroyWindow(o->hwnd);
    if (o->device) blood_dxgi_release();
    memset(o, 0, sizeof(*o));
    InterlockedExchange(&slot->thread, 0);
}

static int index_of(const Screen *rows, int n, UINT id) {
    for (int i = 0; i < n; ++i)
        if (id ? rows[i].id == id : (rows[i].flags & 1) != 0) return i;
    return !id && n ? 0 : -1;
}

static BOOL interactive(void) {
    USEROBJECTFLAGS u;
    return GetUserObjectInformationW(GetProcessWindowStation(), UOI_FLAGS, &u, sizeof(u), NULL) &&
           (u.dwFlags & WSF_VISIBLE);
}

int32_t blood_dcomp_open(UINT target, UINT width, UINT height, UINT flags, UINT policy, uint64_t minimum,
                         uint64_t num, uint64_t den, const uint8_t *title, size_t len, uint64_t *key) {
    if (!key || !width || !height || width > 16384 || height > 16384 || policy > WHILE_CAPTURED ||
        flags & ~(FULLSCREEN | TOPMOST | HIDDEN) || len > 4096 || (len && !title)) return CONFIG;
    WCHAR name[4097] = L"Display";
    if (len) {
        int n = MultiByteToWideChar(CP_UTF8, MB_ERR_INVALID_CHARS, (const char *)title, (int)len, name, 4096);
        if (!n || memchr(title, 0, len)) return CONFIG;
        name[n] = 0;
    }
    if (!InitOnceExecuteOnce(&registered, register_class, NULL, NULL)) return DISABLED;
    UINT i;
    for (i = 0; i < ARRAYSIZE(slots); ++i) {
        if (InterlockedCompareExchange(&slots[i].thread, (LONG)GetCurrentThreadId(), 0)) continue;
        if (slots[i].generation < UINT32_MAX) break;
        InterlockedExchange(&slots[i].thread, 0);
    }
    if (i == ARRAYSIZE(slots)) return FULL;
    Slot *slot = &slots[i];
    Output *o = &slot->output;
    int rc = CONFIG;
    if (!set_rate(o, num, den)) goto fail;
    o->minimum = minimum;
    o->policy = policy;
    o->flags = flags;
    o->width = width;
    o->height = height;
    o->count = blood_dcomp_list_screens(o->screens, MAX_SCREENS);
    if (o->count < 0) { rc = o->count; goto fail; }
    int index = index_of(o->screens, o->count, target);
    if (index < 0 && (target || (flags & FULLSCREEN))) { rc = MISSING; goto fail; }
    Screen *s = index >= 0 ? &o->screens[index] : NULL;
    o->target = s ? s->id : 0;
    DWORD style = flags & FULLSCREEN ? WS_POPUP : WS_OVERLAPPEDWINDOW;
    DWORD ex = flags & TOPMOST ? WS_EX_TOPMOST : 0;
    RECT r = {0, 0, (LONG)width, (LONG)height};
    rc = DISABLED;
    DPI_AWARENESS_CONTEXT old = SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
    if (s && (flags & FULLSCREEN)) {
        r.right = s->width;
        r.bottom = s->height;
    } else {
        AdjustWindowRectExForDpi(&r, style, FALSE, ex, s ? (s->scale * 96 + 500) / 1000 : 96);
    }
    int w = r.right - r.left, h = r.bottom - r.top;
    int x = s ? s->x + ((int)s->width - w) / 2 : 0;
    int y = s ? s->y + ((int)s->height - h) / 2 : 0;
    HWND hwnd = CreateWindowExW(ex, class_name, name, style, x, y, w, h, NULL, NULL, GetModuleHandleW(NULL), o);
    if (old) SetThreadDpiAwarenessContext(old);
    if (!hwnd || !create_chain(o)) goto fail;
    o->resize = TRUE;
    if (!(flags & HIDDEN) && interactive()) ShowWindow(hwnd, SW_SHOWNOACTIVATE);
    visibility(o);
    rescale(o);
    o->key = ((uint64_t)++slot->generation << 32) | i;
    *key = o->key;
    return 0;
fail:
    destroy(slot);
    return rc;
}

// The swap chain owns a copy. Keep the logical front lease until replaced,
// cleared or closed; pending releases plus the front never exceed MAX_LEASES.
static void replace(Output *o, uint64_t token) {
    if (o->front) o->pending[o->pending_count++] = o->front;
    o->front = token;
}

static HRESULT submit(Output *o, ID3D11Texture2D *source, BOOL transparent) {
    ID3D11Texture2D *back = NULL;
    ID3D11RenderTargetView *view = NULL;
    rescale(o);
    HRESULT hr = IDXGISwapChain1_GetBuffer(o->chain, 0, &IID_ID3D11Texture2D, (void **)&back);
    if (FAILED(hr)) return hr;
    if (!source)
        hr = ID3D11Device_CreateRenderTargetView(o->device, (ID3D11Resource *)back, NULL, &view);
    if (SUCCEEDED(hr)) {
        blood_dxgi_lock_context();
        if (source) {
            ID3D11DeviceContext_CopyResource(o->context, (ID3D11Resource *)back, (ID3D11Resource *)source);
        } else {
            const FLOAT color[] = {0, 0, 0, transparent ? 0.0f : 1.0f};
            ID3D11DeviceContext_ClearRenderTargetView(o->context, view, color);
        }
        hr = IDXGISwapChain1_Present(o->chain, 0, o->present_flags);
        blood_dxgi_unlock_context();
        o->occluded = hr == DXGI_STATUS_OCCLUDED;
        visibility(o);
    }
    if (view) ID3D11RenderTargetView_Release(view);
    ID3D11Texture2D_Release(back);
    return hr;
}

static int clear_front(Output *o) {
    HRESULT hr = submit(o, NULL, o->mode == CLEAR);
    replace(o, 0);
    o->next = 0;
    if (FAILED(hr)) {
        ShowWindow(o->hwnd, SW_HIDE);
        finish(o);
        return DISABLED;
    }
    return 0;
}

int32_t blood_dcomp_present(uint64_t key, uint64_t token, uint64_t epoch, UINT discontinuity, UINT format) {
    Output *o = lookup(key);
    if (!o) return BAD_OUTPUT;
    if (o->closed || o->mode != LIVE || epoch < o->minimum || !token || token == o->front ||
        o->pending_count + !!o->front >= MAX_LEASES) return 0;
    for (UINT i = 0; i < o->pending_count; ++i) if (o->pending[i] == token) return 0;
    if (o->occluded) {
        blood_dxgi_lock_context();
        HRESULT hr = IDXGISwapChain1_Present(o->chain, 0, DXGI_PRESENT_TEST);
        blood_dxgi_unlock_context();
        if (FAILED(hr)) return DISABLED;
        o->occluded = hr == DXGI_STATUS_OCCLUDED;
    }
    visibility(o);
    if (o->hidden && o->policy != RUN && !(o->policy == WHILE_CAPTURED && o->captured)) return 0;
    LARGE_INTEGER now;
    QueryPerformanceCounter(&now);
    double q = (double)now.QuadPart;
    double next = discontinuity || epoch != o->epoch ? 0 : o->next;
    if (q < next) return 0;
    if (format != DXGI_FORMAT_B8G8R8A8_UNORM) return CONFIG;
    ID3D11Texture2D *texture = blood_dxgi_copy_texture(token);
    if (!texture) return CONFIG;
    D3D11_TEXTURE2D_DESC desc;
    ID3D11Texture2D_GetDesc(texture, &desc);
    if (desc.Width != o->width || desc.Height != o->height || desc.Format != (DXGI_FORMAT)format ||
        desc.SampleDesc.Count != 1 || desc.MipLevels != 1 || desc.ArraySize != 1) {
        ID3D11Texture2D_Release(texture);
        return CONFIG;
    }
    HRESULT hr = submit(o, texture, FALSE);
    ID3D11Texture2D_Release(texture);
    if (FAILED(hr)) return DISABLED;
    if (o->closed) return 0;
    replace(o, token);
    o->epoch = epoch;
    // Preserve phase for fractional rates. Never issue catch-up bursts.
    o->next = (next && q < next + o->period ? next : q) + o->period;
    return 1;
}

int32_t blood_dcomp_set_mode(uint64_t key, UINT mode) {
    Output *o = lookup(key);
    if (!o || o->closed) return BAD_OUTPUT;
    if (mode > FREEZE) return CONFIG;
    o->mode = mode;
    return mode == BLACKOUT || mode == CLEAR ? clear_front(o) : 0;
}

int32_t blood_dcomp_set_occlusion(uint64_t key, UINT policy) {
    Output *o = lookup(key);
    if (!o || o->closed) return BAD_OUTPUT;
    if (policy > WHILE_CAPTURED) return CONFIG;
    o->policy = policy;
    return 0;
}

int32_t blood_dcomp_set_captured(uint64_t key, UINT captured) {
    Output *o = lookup(key);
    if (!o || o->closed) return BAD_OUTPUT;
    // Never claim exclusion if the window station cannot enforce it.
    if (!SetWindowDisplayAffinity(o->hwnd, captured ? WDA_NONE : WDA_EXCLUDEFROMCAPTURE)) return DISABLED;
    if (o->captured != !!captured) {
        o->captured = !!captured;
        o->visibility_event = TRUE;
    }
    return 0;
}

int32_t blood_dcomp_set_max_rate(uint64_t key, uint64_t num, uint64_t den) {
    Output *o = lookup(key);
    if (!o || o->closed) return BAD_OUTPUT;
    return set_rate(o, num, den) ? 0 : CONFIG;
}

int32_t blood_dcomp_set_min_epoch(uint64_t key, uint64_t minimum) {
    Output *o = lookup(key);
    if (!o || o->closed) return BAD_OUTPUT;
    if (minimum <= o->minimum) return 0;
    o->minimum = minimum;
    return o->front && o->epoch < minimum ? clear_front(o) : 0;
}

// Diff the snapshot one event at a time. Leave dirty set until fully
// reconciled. Hot-plug churn can never displace a frame release.
static int screen_event(Output *o, Event *event) {
    Screen fresh[MAX_SCREENS];
    int n = blood_dcomp_list_screens(fresh, MAX_SCREENS);
    if (n < 0) return n;
    for (int i = 0; i < o->count; ++i) {
        Screen *s = &o->screens[i];
        int j = index_of(fresh, n, s->id);
        if (j < 0) {
            event->kind = REMOVED;
            event->screen = *s;
            if (s->id == o->target && (o->flags & FULLSCREEN)) ShowWindow(o->hwnd, SW_HIDE);
            *s = o->screens[--o->count];
            return 1;
        }
    }
    for (int i = 0; i < n; ++i) {
        Screen *s = &fresh[i];
        int j = index_of(o->screens, o->count, s->id);
        if (j >= 0 && !memcmp(s, &o->screens[j], sizeof(*s))) continue;
        event->kind = j < 0 ? ADDED : CHANGED;
        event->screen = *s;
        o->screens[j < 0 ? o->count++ : j] = *s;
        if (o->target == s->id && (o->flags & FULLSCREEN)) {
            SetWindowPos(o->hwnd, NULL, s->x, s->y, s->width, s->height, SWP_NOZORDER | SWP_NOACTIVATE);
            if (!(o->flags & HIDDEN) && interactive()) ShowWindow(o->hwnd, SW_SHOWNOACTIVATE);
        }
        return 1;
    }
    o->dirty = FALSE;
    return 0;
}

int32_t blood_dcomp_poll_event(uint64_t key, Event *event) {
    Output *o = lookup(key);
    if (!o || !event) return BAD_OUTPUT;
    *event = (Event){0};
    if (o->pending_count) {
        event->kind = RELEASED;
        event->token = o->pending[0];
        --o->pending_count;
        memmove(o->pending, o->pending + 1, o->pending_count * sizeof(uint64_t));
    } else if (o->close_event) {
        o->close_event = FALSE;
        event->kind = CLOSED;
    } else if (o->closed) return 0;
    else if (o->visibility_event) {
        o->visibility_event = FALSE;
        event->kind = OCCLUDED;
        event->flags = (UINT)o->hidden | ((UINT)o->captured << 1);
    } else if (o->dirty) return screen_event(o, event);
    else return 0;
    return 1;
}

void blood_dcomp_pump_events(void) {
    for (UINT i = 0; i < ARRAYSIZE(slots); ++i) {
        if (!mine(&slots[i])) continue;
        Output *o = &slots[i].output;
        MSG msg;
        for (UINT j = 0; j < 256 && o->hwnd && PeekMessageW(&msg, o->hwnd, 0, 0, PM_REMOVE); ++j) {
            if (msg.message == WM_QUIT) { PostQuitMessage((int)msg.wParam); return; }
            TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
        if (o->hwnd) { visibility(o); rescale(o); }
    }
}

int32_t blood_dcomp_close(uint64_t key, uint64_t *tokens, size_t capacity) {
    Output *o = lookup(key);
    if (!o) return BAD_OUTPUT;
    UINT n = o->pending_count + !!o->front;
    if (n > capacity || (n && !tokens)) return FULL;
    if (o->pending_count) memcpy(tokens, o->pending, o->pending_count * sizeof(uint64_t));
    if (o->front) tokens[o->pending_count] = o->front;
    destroy(&slots[(UINT)key]);
    return (int32_t)n;
}
