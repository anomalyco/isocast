// Windows WebView2 composition hosting, WGC offscreen capture and STA pump.
#define WIN32_LEAN_AND_MEAN
#ifndef _ALLOW_COMPILER_AND_STL_VERSION_MISMATCH
#define _ALLOW_COMPILER_AND_STL_VERSION_MISMATCH
#endif
#include <windows.h>
#include <dwmapi.h>
#include <d3d11_4.h>
#include <dxgi1_2.h>
#include <roapi.h>
#include <DispatcherQueue.h>
#include <windows.foundation.h>
#include <windows.graphics.capture.h>
#include <windows.graphics.directx.direct3d11.interop.h>
#include <windows.ui.composition.h>
#include <windows.ui.composition.desktop.h>
#include <windows.ui.composition.interop.h>
#include <wrl/client.h>
#include <WebView2.h>
#include <stdbool.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

extern "C" {
bool br_nav_allows(uint32_t kind, const uint8_t *entry, size_t entry_len,
                   const uint8_t *uri, size_t uri_len);
bool br_out_closed(void);
}

// Tagged placement new avoids pulling MSVC <new> under Clang + newer MSVC STL.
struct BrPlace {};
inline void *operator new(size_t, BrPlace, void *p) noexcept { return p; }
inline void operator delete(void *, BrPlace, void *) noexcept {}

namespace {

using Microsoft::WRL::ComPtr;
namespace WGC = ABI::Windows::Graphics::Capture;
namespace WUC = ABI::Windows::UI::Composition;
namespace WUCD = ABI::Windows::UI::Composition::Desktop;
using ABI::Windows::Foundation::IClosable;
using ABI::Windows::Foundation::TimeSpan;
using ABI::Windows::Foundation::Numerics::Vector2;
using ABI::Windows::Graphics::SizeInt32;
using ABI::Windows::Graphics::DirectX::DirectXPixelFormat_B8G8R8A8UIntNormalized;
using ABI::Windows::Graphics::DirectX::Direct3D11::IDirect3DDevice;
using ABI::Windows::Graphics::DirectX::Direct3D11::IDirect3DSurface;
using Windows::Graphics::DirectX::Direct3D11::IDirect3DDxgiInterfaceAccess;
using FrameEvent = ABI::Windows::Foundation::ITypedEventHandler<WGC::Direct3D11CaptureFramePool *, IInspectable *>;
using ClosedEvent = ABI::Windows::Foundation::ITypedEventHandler<WGC::GraphicsCaptureItem *, IInspectable *>;

constexpr size_t kPageLimit = 2097152;
constexpr size_t kMaxEventBytes = 16u << 20;
constexpr size_t kMaxWebMessageEvents = 4096;
constexpr uint32_t kMaxPumpMessages = 256;
constexpr ULONGLONG kMaxPumpMs = 10;
constexpr uint64_t kMaxFrameAgeUs = 500000;
constexpr uint64_t kStartTimeoutMs = 60000;
constexpr uint64_t kStartWarnMs = 30000;

constexpr uint32_t kEvtNavStarting = 1;
constexpr uint32_t kEvtNavCompleted = 2;
constexpr uint32_t kEvtProcessFailed = 3;
constexpr uint32_t kEvtWebMessage = 4;

static const wchar_t kBrowserArguments[] =
    L"--autoplay-policy=no-user-gesture-required "
    L"--disable-features=CalculateNativeWinOcclusion "
    L"--disable-background-timer-throttling --disable-renderer-backgrounding "
    L"--disable-backgrounding-occluded-windows";

// Matches CORE_WEBVIEW_TARGET_PRODUCT_VERSION from Microsoft.Web.WebView2 1.0.3800.47.
static const wchar_t kTargetBrowserVersion[] = L"145.0.3800.47";

// Prevent window.print() from blocking script execution or opening a modal dialog.
static const wchar_t kSuppressPrintScript[] =
    L"try { Object.defineProperty(window, 'print', { value: function() {}, configurable: true, writable: true }); } catch (_) {}";

static const char kAudioScriptUtf8[] = {
#include "audio.inc"
    0
};

struct WinRtApi {
    HMODULE combase = nullptr;
    HMODULE d3d11 = nullptr;
    HMODULE coremsg = nullptr;
    decltype(&RoActivateInstance) activate = nullptr;
    decltype(&RoGetActivationFactory) get_factory = nullptr;
    decltype(&WindowsCreateStringReference) string_ref = nullptr;
    decltype(&CreateDirect3D11DeviceFromDXGIDevice) wrap_dxgi = nullptr;
    decltype(&CreateDispatcherQueueController) create_dq = nullptr;
    bool ready = false;
};

WinRtApi g_api;

BOOL CALLBACK load_winrt_api(PINIT_ONCE, PVOID, PVOID *) {
    g_api.combase = LoadLibraryExW(L"combase.dll", nullptr, LOAD_LIBRARY_SEARCH_SYSTEM32);
    g_api.d3d11 = LoadLibraryExW(L"d3d11.dll", nullptr, LOAD_LIBRARY_SEARCH_SYSTEM32);
    g_api.coremsg = LoadLibraryExW(L"CoreMessaging.dll", nullptr, LOAD_LIBRARY_SEARCH_SYSTEM32);
    if (g_api.combase && g_api.d3d11 && g_api.coremsg) {
#define LOAD_FN(field, mod, name) \
    g_api.field = reinterpret_cast<decltype(g_api.field)>(GetProcAddress(g_api.mod, #name))
        LOAD_FN(activate, combase, RoActivateInstance);
        LOAD_FN(get_factory, combase, RoGetActivationFactory);
        LOAD_FN(string_ref, combase, WindowsCreateStringReference);
        LOAD_FN(wrap_dxgi, d3d11, CreateDirect3D11DeviceFromDXGIDevice);
        LOAD_FN(create_dq, coremsg, CreateDispatcherQueueController);
#undef LOAD_FN
        if (g_api.activate && g_api.get_factory && g_api.string_ref &&
            g_api.wrap_dxgi && g_api.create_dq) {
            g_api.ready = true;
            return TRUE;
        }
    }
    return TRUE;
}

bool ensure_winrt_api() {
    static INIT_ONCE once = INIT_ONCE_STATIC_INIT;
    InitOnceExecuteOnce(&once, load_winrt_api, nullptr, nullptr);
    return g_api.ready;
}

template <class T, size_t N>
HRESULT get_factory(const wchar_t (&name)[N], T **out) {
    HSTRING_HEADER hdr;
    HSTRING hstr;
    HRESULT hr = g_api.string_ref(name, static_cast<UINT32>(N - 1), &hdr, &hstr);
    return FAILED(hr) ? hr : g_api.get_factory(hstr, __uuidof(T), reinterpret_cast<void **>(out));
}

template <class T, size_t N>
HRESULT activate_instance(const wchar_t (&name)[N], T **out) {
    HSTRING_HEADER hdr;
    HSTRING hstr;
    HRESULT hr = g_api.string_ref(name, static_cast<UINT32>(N - 1), &hdr, &hstr);
    if (FAILED(hr)) return hr;
    ComPtr<IInspectable> insp;
    hr = g_api.activate(hstr, insp.GetAddressOf());
    return FAILED(hr) ? hr : insp.CopyTo(out);
}

wchar_t *utf8_to_wide(const uint8_t *src, size_t len) {
    if (len == 0) {
        wchar_t *empty = static_cast<wchar_t *>(malloc(sizeof(wchar_t)));
        if (empty) empty[0] = 0;
        return empty;
    }
    if (len > 0x3fffffff) return nullptr;
    int need = MultiByteToWideChar(CP_UTF8, MB_ERR_INVALID_CHARS,
                                   reinterpret_cast<const char *>(src),
                                   static_cast<int>(len), nullptr, 0);
    if (need <= 0) return nullptr;
    wchar_t *out = static_cast<wchar_t *>(malloc(static_cast<size_t>(need + 1) * sizeof(wchar_t)));
    if (!out) return nullptr;
    int got = MultiByteToWideChar(CP_UTF8, MB_ERR_INVALID_CHARS,
                                  reinterpret_cast<const char *>(src),
                                  static_cast<int>(len), out, need);
    if (got != need) {
        free(out);
        return nullptr;
    }
    out[need] = 0;
    return out;
}

uint8_t *wide_to_utf8_alloc(const wchar_t *src, size_t *out_len) {
    if (!src) return nullptr;
    size_t wlen = wcslen(src);
    if (wlen == 0) {
        uint8_t *empty = static_cast<uint8_t *>(malloc(1));
        if (empty) empty[0] = 0;
        if (out_len) *out_len = 0;
        return empty;
    }
    if (wlen > 0x3fffffff) return nullptr;
    int need = WideCharToMultiByte(CP_UTF8, WC_ERR_INVALID_CHARS, src, static_cast<int>(wlen),
                                   nullptr, 0, nullptr, nullptr);
    if (need <= 0) return nullptr;
    uint8_t *out = static_cast<uint8_t *>(malloc(static_cast<size_t>(need) + 1));
    if (!out) return nullptr;
    int got = WideCharToMultiByte(CP_UTF8, WC_ERR_INVALID_CHARS, src, static_cast<int>(wlen),
                                  reinterpret_cast<char *>(out), need, nullptr, nullptr);
    if (got != need) {
        free(out);
        return nullptr;
    }
    out[need] = 0;
    if (out_len) *out_len = static_cast<size_t>(need);
    return out;
}

LPWSTR alloc_cotask_wstr(const wchar_t *s) {
    size_t bytes = (wcslen(s) + 1) * sizeof(wchar_t);
    LPWSTR p = static_cast<LPWSTR>(CoTaskMemAlloc(bytes));
    if (p) memcpy(p, s, bytes);
    return p;
}

bool qpc_100ns(int64_t *out) {
    LARGE_INTEGER ticks = {}, freq = {};
    if (!QueryPerformanceCounter(&ticks) || !QueryPerformanceFrequency(&freq) || freq.QuadPart <= 0) {
        return false;
    }
    int64_t q = ticks.QuadPart;
    int64_t d = freq.QuadPart;
    *out = (q / d) * 10000000LL + (q % d) * 10000000LL / d;
    return true;
}

void write_err(uint8_t *dst, size_t cap, uint64_t *out_len, const char *ctx, HRESULT hr) {
    if (!dst || cap == 0 || !out_len) return;
    int n = (hr != S_OK)
        ? snprintf(reinterpret_cast<char *>(dst), cap, "%s: HRESULT 0x%08lx",
                   ctx, static_cast<unsigned long>(hr))
        : snprintf(reinterpret_cast<char *>(dst), cap, "%s", ctx);
    if (n < 0) n = 0;
    if (static_cast<size_t>(n) >= cap) n = static_cast<int>(cap - 1);
    *out_len = static_cast<uint64_t>(n);
}

bool is_fatal_hr(HRESULT hr) {
    return hr == DXGI_ERROR_DEVICE_REMOVED ||
           hr == DXGI_ERROR_DEVICE_RESET ||
           hr == DXGI_ERROR_DEVICE_HUNG ||
           hr == RO_E_CLOSED;
}

struct EventNode {
    uint32_t kind;
    uint64_t arg;
    uint64_t aux;
    uint8_t *text;
    size_t text_len;
    EventNode *next;
};

struct WgcHandler final : FrameEvent, ClosedEvent {
    LONG refs = 1;
    volatile LONG active = 1;
    HANDLE ready_event = nullptr;
    volatile LONG *closed_flag = nullptr;

    ULONG STDMETHODCALLTYPE AddRef() override { return static_cast<ULONG>(InterlockedIncrement(&refs)); }
    ULONG STDMETHODCALLTYPE Release() override {
        ULONG n = static_cast<ULONG>(InterlockedDecrement(&refs));
        if (!n) {
            this->~WgcHandler();
            free(this);
        }
        return n;
    }
    HRESULT STDMETHODCALLTYPE QueryInterface(REFIID iid, void **out) override {
        if (!out) return E_POINTER;
        *out = nullptr;
        if (iid == __uuidof(IUnknown) || iid == __uuidof(IAgileObject) || iid == __uuidof(FrameEvent)) {
            *out = static_cast<FrameEvent *>(this);
        } else if (iid == __uuidof(ClosedEvent)) {
            *out = static_cast<ClosedEvent *>(this);
        } else {
            return E_NOINTERFACE;
        }
        AddRef();
        return S_OK;
    }
    HRESULT STDMETHODCALLTYPE Invoke(WGC::IDirect3D11CaptureFramePool *, IInspectable *) override {
        if (InterlockedCompareExchange(&active, 1, 1) && ready_event) {
            SetEvent(ready_event);
        }
        return S_OK;
    }
    HRESULT STDMETHODCALLTYPE Invoke(WGC::IGraphicsCaptureItem *, IInspectable *) override {
        if (InterlockedCompareExchange(&active, 1, 1) && closed_flag) {
            InterlockedExchange(closed_flag, 1);
        }
        return S_OK;
    }
};

struct BrowserHost {
    bool com_init = false;
    bool destroying = false;
    uint32_t width = 0;
    uint32_t height = 0;
    uint32_t nav_kind = 0;
    uint8_t *nav_entry = nullptr;
    size_t nav_entry_len = 0;
    bool want_audio = false;
    bool want_own = false;

    HWND hwnd = nullptr;
    HANDLE timer = nullptr;
    ComPtr<ABI::Windows::System::IDispatcherQueueController> dq;
    ComPtr<WUC::ICompositor> compositor;
    ComPtr<WUCD::IDesktopWindowTarget> desktop_target;
    ComPtr<WUC::IContainerVisual> root_container;
    ComPtr<WUC::IVisual> root_visual;

    ComPtr<ICoreWebView2Environment3> env3;
    ComPtr<ICoreWebView2CompositionController> comp_ctrl;
    ComPtr<ICoreWebView2Controller> ctrl;
    ComPtr<ICoreWebView2> webview;

    ComPtr<ID3D11Device> d3d_dev;
    ComPtr<ID3D11DeviceContext> d3d_ctx;
    ComPtr<ID3D11Texture2D> staging;
    ComPtr<IDirect3DDevice> winrt_dev;
    ComPtr<WGC::IGraphicsCaptureItem> cap_item;
    ComPtr<WGC::IDirect3D11CaptureFramePool> cap_pool;
    ComPtr<WGC::IGraphicsCaptureSession> cap_session;
    ComPtr<WGC::IDirect3D11CaptureFrame> pending_frame;
    WgcHandler *wgc_handler = nullptr;
    HANDLE cap_ready = nullptr;
    EventRegistrationToken arrived_tok{};
    EventRegistrationToken closed_tok{};
    bool arrived_added = false;
    bool closed_added = false;
    volatile LONG item_closed = 0;

    EventNode *ev_head = nullptr;
    EventNode *ev_tail = nullptr;
    EventNode *ev_cur = nullptr;
    size_t ev_bytes = 0;
    size_t ev_web_count = 0;
};

BrowserHost g;

void free_event(EventNode *n) {
    if (!n) return;
    free(n->text);
    free(n);
}

void push_event(uint32_t kind, uint64_t arg, uint64_t aux, uint8_t *owned_text, size_t text_len) {
    if (g.destroying) {
        free(owned_text);
        return;
    }
    if (kind == kEvtWebMessage) {
        while ((g.ev_web_count >= kMaxWebMessageEvents || g.ev_bytes + text_len > kMaxEventBytes) && g.ev_head) {
            EventNode *prev = nullptr;
            EventNode *cur = g.ev_head;
            while (cur && cur->kind != kEvtWebMessage) {
                prev = cur;
                cur = cur->next;
            }
            if (!cur) break;
            if (prev) prev->next = cur->next;
            else g.ev_head = cur->next;
            if (g.ev_tail == cur) g.ev_tail = prev;
            if (cur->text && g.ev_bytes >= cur->text_len) g.ev_bytes -= cur->text_len;
            if (g.ev_web_count > 0) g.ev_web_count--;
            free_event(cur);
        }
        if (g.ev_web_count >= kMaxWebMessageEvents || g.ev_bytes + text_len > kMaxEventBytes) {
            free(owned_text);
            return;
        }
    }
    EventNode *n = static_cast<EventNode *>(malloc(sizeof(EventNode)));
    if (!n) {
        free(owned_text);
        return;
    }
    n->kind = kind;
    n->arg = arg;
    n->aux = aux;
    n->text = owned_text;
    n->text_len = owned_text ? text_len : 0;
    n->next = nullptr;
    if (g.ev_tail) g.ev_tail->next = n;
    else g.ev_head = n;
    g.ev_tail = n;
    if (owned_text) g.ev_bytes += n->text_len;
    if (kind == kEvtWebMessage) g.ev_web_count++;
}

void push_event_cstr(uint32_t kind, uint64_t arg, const char *s) {
    size_t len = s ? strlen(s) : 0;
    uint8_t *copy = nullptr;
    if (len > 0) {
        copy = static_cast<uint8_t *>(malloc(len));
        if (!copy) return;
        memcpy(copy, s, len);
    }
    push_event(kind, arg, len, copy, len);
}

void close_frame(ComPtr<WGC::IDirect3D11CaptureFrame> &frame) {
    if (!frame) return;
    ComPtr<IClosable> closable;
    if (SUCCEEDED(frame.As(&closable)) && closable) {
        closable->Close();
    }
    frame.Reset();
}

void capture_clear_internal() {
    close_frame(g.pending_frame);
    if (g.cap_pool) {
        for (;;) {
            ComPtr<WGC::IDirect3D11CaptureFrame> f;
            HRESULT hr = g.cap_pool->TryGetNextFrame(f.GetAddressOf());
            if (FAILED(hr) || !f) break;
            close_frame(f);
        }
    }
}

HRESULT capture_drain_internal() {
    if (!g.cap_pool) return E_FAIL;
    for (;;) {
        ComPtr<WGC::IDirect3D11CaptureFrame> f;
        HRESULT hr = g.cap_pool->TryGetNextFrame(f.GetAddressOf());
        if (FAILED(hr)) return hr;
        if (!f) return S_OK;
        close_frame(g.pending_frame);
        g.pending_frame = f;
    }
}

// Hand-written COM ICoreWebView2EnvironmentOptions (zero ATL/WRL RuntimeClass).
struct EnvOptions final : ICoreWebView2EnvironmentOptions {
    LONG refs = 1;
    ULONG STDMETHODCALLTYPE AddRef() override { return static_cast<ULONG>(InterlockedIncrement(&refs)); }
    ULONG STDMETHODCALLTYPE Release() override {
        ULONG n = static_cast<ULONG>(InterlockedDecrement(&refs));
        if (!n) free(this);
        return n;
    }
    HRESULT STDMETHODCALLTYPE QueryInterface(REFIID iid, void **out) override {
        if (!out) return E_POINTER;
        *out = nullptr;
        if (iid == __uuidof(IUnknown) || iid == __uuidof(ICoreWebView2EnvironmentOptions)) {
            *out = static_cast<ICoreWebView2EnvironmentOptions *>(this);
            AddRef();
            return S_OK;
        }
        return E_NOINTERFACE;
    }
    HRESULT STDMETHODCALLTYPE get_AdditionalBrowserArguments(LPWSTR *value) override {
        if (!value) return E_POINTER;
        *value = alloc_cotask_wstr(kBrowserArguments);
        return *value ? S_OK : E_OUTOFMEMORY;
    }
    HRESULT STDMETHODCALLTYPE put_AdditionalBrowserArguments(LPCWSTR) override { return S_OK; }
    HRESULT STDMETHODCALLTYPE get_Language(LPWSTR *value) override {
        if (!value) return E_POINTER;
        *value = nullptr;
        return S_OK;
    }
    HRESULT STDMETHODCALLTYPE put_Language(LPCWSTR) override { return S_OK; }
    HRESULT STDMETHODCALLTYPE get_TargetCompatibleBrowserVersion(LPWSTR *value) override {
        if (!value) return E_POINTER;
        *value = alloc_cotask_wstr(kTargetBrowserVersion);
        return *value ? S_OK : E_OUTOFMEMORY;
    }
    HRESULT STDMETHODCALLTYPE put_TargetCompatibleBrowserVersion(LPCWSTR) override { return S_OK; }
    HRESULT STDMETHODCALLTYPE get_AllowSingleSignOnUsingOSPrimaryAccount(BOOL *allow) override {
        if (!allow) return E_POINTER;
        *allow = FALSE;
        return S_OK;
    }
    HRESULT STDMETHODCALLTYPE put_AllowSingleSignOnUsingOSPrimaryAccount(BOOL) override { return S_OK; }
};

template <class Iface, class Arg1, class Arg2, HRESULT (*Fn)(void *, Arg1, Arg2)>
struct ComHandler final : Iface {
    LONG refs = 1;
    void *ctx = nullptr;
    ULONG STDMETHODCALLTYPE AddRef() override { return static_cast<ULONG>(InterlockedIncrement(&refs)); }
    ULONG STDMETHODCALLTYPE Release() override {
        ULONG n = static_cast<ULONG>(InterlockedDecrement(&refs));
        if (!n) free(this);
        return n;
    }
    HRESULT STDMETHODCALLTYPE QueryInterface(REFIID iid, void **out) override {
        if (!out) return E_POINTER;
        *out = nullptr;
        if (iid == __uuidof(IUnknown) || iid == __uuidof(Iface)) {
            *out = static_cast<Iface *>(this);
            AddRef();
            return S_OK;
        }
        return E_NOINTERFACE;
    }
    HRESULT STDMETHODCALLTYPE Invoke(Arg1 a, Arg2 b) override { return Fn(ctx, a, b); }
};

template <class Iface, class Arg1, class Arg2, HRESULT (*Fn)(void *, Arg1, Arg2)>
ComPtr<Iface> make_handler(void *ctx) {
    void *mem = malloc(sizeof(ComHandler<Iface, Arg1, Arg2, Fn>));
    if (!mem) return nullptr;
    auto *h = new (BrPlace{}, mem) ComHandler<Iface, Arg1, Arg2, Fn>();
    h->ctx = ctx;
    ComPtr<Iface> ptr;
    ptr.Attach(h);
    return ptr;
}

template <class T>
struct WaitRef {
    LONG refs = 1;
    bool done = false;
    HRESULT hr = E_FAIL;
    ComPtr<T> value;
    void add_ref() { InterlockedIncrement(&refs); }
    void release() {
        if (InterlockedDecrement(&refs) == 0) {
            this->~WaitRef();
            free(this);
        }
    }
};

template <class T>
WaitRef<T> *alloc_wait_ref() {
    void *mem = malloc(sizeof(WaitRef<T>));
    return mem ? new (BrPlace{}, mem) WaitRef<T>() : nullptr;
}

template <class Iface, class Arg1, class Arg2, class W, HRESULT (*Fn)(W *, Arg1, Arg2)>
struct OwnedComHandler final : Iface {
    LONG refs = 1;
    W *wait = nullptr;
    ULONG STDMETHODCALLTYPE AddRef() override { return static_cast<ULONG>(InterlockedIncrement(&refs)); }
    ULONG STDMETHODCALLTYPE Release() override {
        ULONG n = static_cast<ULONG>(InterlockedDecrement(&refs));
        if (!n) {
            if (wait) wait->release();
            free(this);
        }
        return n;
    }
    HRESULT STDMETHODCALLTYPE QueryInterface(REFIID iid, void **out) override {
        if (!out) return E_POINTER;
        *out = nullptr;
        if (iid == __uuidof(IUnknown) || iid == __uuidof(Iface)) {
            *out = static_cast<Iface *>(this);
            AddRef();
            return S_OK;
        }
        return E_NOINTERFACE;
    }
    HRESULT STDMETHODCALLTYPE Invoke(Arg1 a, Arg2 b) override { return Fn(wait, a, b); }
};

template <class Iface, class Arg1, class Arg2, class W, HRESULT (*Fn)(W *, Arg1, Arg2)>
ComPtr<Iface> make_owned_handler(W *w) {
    void *mem = malloc(sizeof(OwnedComHandler<Iface, Arg1, Arg2, W, Fn>));
    if (!mem) return nullptr;
    auto *h = new (BrPlace{}, mem) OwnedComHandler<Iface, Arg1, Arg2, W, Fn>();
    w->add_ref();
    h->wait = w;
    ComPtr<Iface> ptr;
    ptr.Attach(h);
    return ptr;
}

using EnvWait = WaitRef<ICoreWebView2Environment>;
using CompWait = WaitRef<ICoreWebView2CompositionController>;
using ScriptWait = WaitRef<IUnknown>;

HRESULT on_env_created(EnvWait *w, HRESULT result, ICoreWebView2Environment *env) {
    w->hr = result;
    if (SUCCEEDED(result) && env) w->value = env;
    else if (SUCCEEDED(result)) w->hr = E_POINTER;
    w->done = true;
    return S_OK;
}

HRESULT on_comp_created(CompWait *w, HRESULT result, ICoreWebView2CompositionController *ctrl) {
    w->hr = result;
    if (SUCCEEDED(result) && ctrl) w->value = ctrl;
    else if (SUCCEEDED(result)) w->hr = E_POINTER;
    w->done = true;
    return S_OK;
}

HRESULT on_script_added(ScriptWait *w, HRESULT result, LPCWSTR) {
    w->hr = result;
    w->done = true;
    return S_OK;
}

bool wait_sta_flag(const bool *done, uint64_t timeout_ms) {
    ULONGLONG deadline = GetTickCount64() + timeout_ms;
    while (!*done) {
        MSG msg;
        while (PeekMessageW(&msg, nullptr, 0, 0, PM_REMOVE)) {
            TranslateMessage(&msg);
            DispatchMessageW(&msg);
            if (*done) return true;
        }
        if (br_out_closed()) return false;
        ULONGLONG now = GetTickCount64();
        if (now >= deadline) return false;
        DWORD slice = (deadline - now > 20) ? 20u : static_cast<DWORD>(deadline - now);
        MsgWaitForMultipleObjectsEx(0, nullptr, slice, QS_ALLINPUT, MWMO_INPUTAVAILABLE);
    }
    return true;
}

HRESULT on_new_window(void *, ICoreWebView2 *, ICoreWebView2NewWindowRequestedEventArgs *args) {
    if (args) args->put_Handled(TRUE);
    return S_OK;
}

HRESULT on_script_dialog(void *, ICoreWebView2 *, ICoreWebView2ScriptDialogOpeningEventArgs *) {
    return S_OK;
}

HRESULT on_permission(void *, ICoreWebView2 *, ICoreWebView2PermissionRequestedEventArgs *args) {
    if (args) {
        COREWEBVIEW2_PERMISSION_KIND kind = COREWEBVIEW2_PERMISSION_KIND_UNKNOWN_PERMISSION;
        args->get_PermissionKind(&kind);
        COREWEBVIEW2_PERMISSION_STATE state = (kind == COREWEBVIEW2_PERMISSION_KIND_AUTOPLAY)
            ? COREWEBVIEW2_PERMISSION_STATE_ALLOW
            : COREWEBVIEW2_PERMISSION_STATE_DENY;
        args->put_State(state);
    }
    return S_OK;
}

HRESULT on_download(void *, ICoreWebView2 *, ICoreWebView2DownloadStartingEventArgs *args) {
    if (args) {
        args->put_Cancel(TRUE);
        args->put_Handled(TRUE);
    }
    return S_OK;
}

HRESULT on_client_cert(void *, ICoreWebView2 *, ICoreWebView2ClientCertificateRequestedEventArgs *args) {
    if (args) {
        // Answer without selecting a certificate so sites that optionally
        // request one still load, while suppressing any system picker UI.
        args->put_Cancel(FALSE);
        args->put_Handled(TRUE);
    }
    return S_OK;
}

HRESULT on_basic_auth(void *, ICoreWebView2 *, ICoreWebView2BasicAuthenticationRequestedEventArgs *args) {
    if (args) args->put_Cancel(TRUE);
    return S_OK;
}

HRESULT on_external_uri(void *, ICoreWebView2 *, ICoreWebView2LaunchingExternalUriSchemeEventArgs *args) {
    if (args) args->put_Cancel(TRUE);
    return S_OK;
}

bool check_nav_args(ICoreWebView2NavigationStartingEventArgs *args) {
    if (!args || g.destroying) return false;
    LPWSTR wuri = nullptr;
    if (FAILED(args->get_Uri(&wuri)) || !wuri) return false;
    if (wcslen(wuri) > kPageLimit) {
        CoTaskMemFree(wuri);
        return false;
    }
    size_t ulen = 0;
    uint8_t *utf8 = wide_to_utf8_alloc(wuri, &ulen);
    CoTaskMemFree(wuri);
    if (!utf8 || ulen > kPageLimit) {
        free(utf8);
        return false;
    }
    bool allowed = br_nav_allows(g.nav_kind, g.nav_entry, g.nav_entry_len, utf8, ulen);
    free(utf8);
    return allowed;
}

HRESULT on_nav_starting(void *, ICoreWebView2 *, ICoreWebView2NavigationStartingEventArgs *args) {
    if (!args) return S_OK;
    if (!check_nav_args(args)) {
        args->put_Cancel(TRUE);
        return S_OK;
    }
    UINT64 nav_id = 0;
    bool has_id = SUCCEEDED(args->get_NavigationId(&nav_id));
    capture_clear_internal();
    push_event(kEvtNavStarting, nav_id, has_id ? 1u : 0u, nullptr, 0);
    return S_OK;
}

HRESULT on_frame_nav_starting(void *, ICoreWebView2 *, ICoreWebView2NavigationStartingEventArgs *args) {
    if (args && !check_nav_args(args)) {
        args->put_Cancel(TRUE);
    }
    return S_OK;
}

HRESULT on_nav_completed(void *, ICoreWebView2 *, ICoreWebView2NavigationCompletedEventArgs *args) {
    UINT64 nav_id = 0;
    bool has_id = args && SUCCEEDED(args->get_NavigationId(&nav_id));
    push_event(kEvtNavCompleted, nav_id, has_id ? 1u : 0u, nullptr, 0);
    return S_OK;
}

HRESULT on_process_failed(void *, ICoreWebView2 *, ICoreWebView2ProcessFailedEventArgs *args) {
    COREWEBVIEW2_PROCESS_FAILED_KIND kind = COREWEBVIEW2_PROCESS_FAILED_KIND_UNKNOWN_PROCESS_EXITED;
    if (args) args->get_ProcessFailedKind(&kind);
    const char *why = nullptr;
    switch (kind) {
        case COREWEBVIEW2_PROCESS_FAILED_KIND_BROWSER_PROCESS_EXITED:
            why = "the page's browser process exited";
            break;
        case COREWEBVIEW2_PROCESS_FAILED_KIND_RENDER_PROCESS_EXITED:
            why = "the page's renderer exited";
            break;
        case COREWEBVIEW2_PROCESS_FAILED_KIND_RENDER_PROCESS_UNRESPONSIVE:
            why = "the page stopped responding";
            break;
        case COREWEBVIEW2_PROCESS_FAILED_KIND_FRAME_RENDER_PROCESS_EXITED:
            why = "a frame renderer in the page exited";
            break;
        default:
            break;
    }
    if (why) push_event_cstr(kEvtProcessFailed, 0, why);
    return S_OK;
}

HRESULT on_web_message(void *, ICoreWebView2 *, ICoreWebView2WebMessageReceivedEventArgs *args) {
    if (!args || g.destroying) return S_OK;
    LPWSTR wtext = nullptr;
    if (FAILED(args->TryGetWebMessageAsString(&wtext)) || !wtext) return S_OK;
    size_t limit = g.want_audio ? kPageLimit : 4096u;
    if (wcslen(wtext) > limit) {
        CoTaskMemFree(wtext);
        return S_OK;
    }
    size_t len = 0;
    uint8_t *utf8 = wide_to_utf8_alloc(wtext, &len);
    CoTaskMemFree(wtext);
    if (!utf8 || len > limit) {
        free(utf8);
        return S_OK;
    }
    push_event(kEvtWebMessage, 0, len, utf8, len);
    return S_OK;
}

LRESULT CALLBACK host_wnd_proc(HWND hwnd, UINT msg, WPARAM wp, LPARAM lp) {
    return DefWindowProcW(hwnd, msg, wp, lp);
}

HWND create_host_window(uint32_t w, uint32_t h, uint8_t *err_dst, size_t err_cap, uint64_t *err_len) {
    HINSTANCE inst = GetModuleHandleW(nullptr);
    WNDCLASSW wc = {};
    wc.lpfnWndProc = host_wnd_proc;
    wc.hInstance = inst;
    wc.lpszClassName = L"IsocastBrowserPage";
    RegisterClassW(&wc);

    wchar_t mode[32] = {};
    GetEnvironmentVariableW(L"ISOCAST_BROWSER_WINDOW", mode, 32);
    int x = 0, y = 0;
    if (_wcsicmp(mode, L"screen") != 0 && _wcsicmp(mode, L"cloaked") != 0) {
        x = GetSystemMetrics(SM_XVIRTUALSCREEN) - static_cast<int>(w) - 1000;
        y = GetSystemMetrics(SM_YVIRTUALSCREEN);
    }
    HWND hwnd = CreateWindowExW(
        WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE | WS_EX_NOREDIRECTIONBITMAP,
        L"IsocastBrowserPage", L"Isocast browser source", WS_POPUP,
        x, y, static_cast<int>(w), static_cast<int>(h),
        nullptr, nullptr, inst, nullptr);
    if (!hwnd) {
        write_err(err_dst, err_cap, err_len, "creating the page's window", HRESULT_FROM_WIN32(GetLastError()));
        return nullptr;
    }
    if (_wcsicmp(mode, L"cloaked") == 0) {
        int cloak = 1;
        DwmSetWindowAttribute(hwnd, DWMWA_CLOAK, &cloak, sizeof(cloak));
    }
    ShowWindow(hwnd, SW_SHOWNOACTIVATE);
    return hwnd;
}

bool create_d3d_device(uint8_t *err_dst, size_t err_cap, uint64_t *err_len) {
    D3D_DRIVER_TYPE drivers[2] = {D3D_DRIVER_TYPE_HARDWARE, D3D_DRIVER_TYPE_WARP};
    HRESULT last = E_FAIL;
    for (int i = 0; i < 2; ++i) {
        ComPtr<ID3D11Device> dev;
        ComPtr<ID3D11DeviceContext> ctx;
        HRESULT hr = D3D11CreateDevice(
            nullptr, drivers[i], nullptr, D3D11_CREATE_DEVICE_BGRA_SUPPORT,
            nullptr, 0, D3D11_SDK_VERSION, dev.GetAddressOf(), nullptr, ctx.GetAddressOf());
        if (SUCCEEDED(hr) && dev && ctx) {
            ComPtr<ID3D11Multithread> mt;
            if (SUCCEEDED(ctx.As(&mt)) && mt) mt->SetMultithreadProtected(TRUE);
            g.d3d_dev = dev;
            g.d3d_ctx = ctx;
            return true;
        }
        last = hr;
    }
    write_err(err_dst, err_cap, err_len, "no Direct3D 11 device for the page's pictures", last);
    return false;
}

bool start_wgc(uint32_t w, uint32_t h, uint8_t *err_dst, size_t err_cap, uint64_t *err_len) {
    ComPtr<WGC::IGraphicsCaptureSessionStatics> statics;
    boolean supported = FALSE;
    HRESULT hr = get_factory(L"Windows.Graphics.Capture.GraphicsCaptureSession", statics.GetAddressOf());
    if (FAILED(hr) || FAILED(statics->IsSupported(&supported)) || !supported) {
        write_err(err_dst, err_cap, err_len,
                  "Windows.Graphics.Capture is unavailable on this desktop "
                  "(browser sources need Windows 10 version 1903 or newer and a signed-in desktop)",
                  S_OK);
        return false;
    }
    if (!create_d3d_device(err_dst, err_cap, err_len)) return false;

    ComPtr<IDXGIDevice> dxgi;
    hr = g.d3d_dev.As(&dxgi);
    if (FAILED(hr)) { write_err(err_dst, err_cap, err_len, "IDXGIDevice", hr); return false; }

    ComPtr<IInspectable> insp;
    hr = g_api.wrap_dxgi(dxgi.Get(), insp.GetAddressOf());
    if (SUCCEEDED(hr)) hr = insp.As(&g.winrt_dev);
    if (FAILED(hr) || !g.winrt_dev) {
        write_err(err_dst, err_cap, err_len, "CreateDirect3D11DeviceFromDXGIDevice", hr);
        return false;
    }

    ComPtr<WGC::IGraphicsCaptureItemStatics> item_statics;
    hr = get_factory(L"Windows.Graphics.Capture.GraphicsCaptureItem", item_statics.GetAddressOf());
    if (SUCCEEDED(hr)) hr = item_statics->CreateFromVisual(g.root_visual.Get(), g.cap_item.GetAddressOf());
    if (FAILED(hr) || !g.cap_item) {
        write_err(err_dst, err_cap, err_len, "capturing the page's visual", hr);
        return false;
    }

    ComPtr<WGC::IDirect3D11CaptureFramePoolStatics2> pool_statics;
    hr = get_factory(L"Windows.Graphics.Capture.Direct3D11CaptureFramePool", pool_statics.GetAddressOf());
    SizeInt32 sz = {static_cast<INT32>(w), static_cast<INT32>(h)};
    if (SUCCEEDED(hr)) {
        hr = pool_statics->CreateFreeThreaded(
            g.winrt_dev.Get(), DirectXPixelFormat_B8G8R8A8UIntNormalized, 3, sz, g.cap_pool.GetAddressOf());
    }
    if (FAILED(hr) || !g.cap_pool) {
        write_err(err_dst, err_cap, err_len, "Direct3D11CaptureFramePool", hr);
        return false;
    }

    hr = g.cap_pool->CreateCaptureSession(g.cap_item.Get(), g.cap_session.GetAddressOf());
    if (FAILED(hr) || !g.cap_session) {
        write_err(err_dst, err_cap, err_len, "CreateCaptureSession", hr);
        return false;
    }
    ComPtr<WGC::IGraphicsCaptureSession2> s2;
    if (SUCCEEDED(g.cap_session.As(&s2)) && s2) s2->put_IsCursorCaptureEnabled(FALSE);
    ComPtr<WGC::IGraphicsCaptureSession3> s3;
    if (SUCCEEDED(g.cap_session.As(&s3)) && s3) s3->put_IsBorderRequired(FALSE);

    D3D11_TEXTURE2D_DESC desc = {};
    desc.Width = w;
    desc.Height = h;
    desc.MipLevels = 1;
    desc.ArraySize = 1;
    desc.Format = DXGI_FORMAT_B8G8R8A8_UNORM;
    desc.SampleDesc.Count = 1;
    desc.Usage = D3D11_USAGE_STAGING;
    desc.CPUAccessFlags = D3D11_CPU_ACCESS_READ;
    hr = g.d3d_dev->CreateTexture2D(&desc, nullptr, g.staging.GetAddressOf());
    if (FAILED(hr) || !g.staging) {
        write_err(err_dst, err_cap, err_len, "the readback texture", hr);
        return false;
    }

    g.cap_ready = CreateEventW(nullptr, FALSE, FALSE, nullptr);
    if (!g.cap_ready) {
        write_err(err_dst, err_cap, err_len, "CreateEventW", HRESULT_FROM_WIN32(GetLastError()));
        return false;
    }
    void *hmem = malloc(sizeof(WgcHandler));
    if (!hmem) {
        write_err(err_dst, err_cap, err_len, "WGC handler allocation", E_OUTOFMEMORY);
        return false;
    }
    g.wgc_handler = new (BrPlace{}, hmem) WgcHandler();
    g.wgc_handler->ready_event = g.cap_ready;
    g.wgc_handler->closed_flag = &g.item_closed;
    InterlockedExchange(&g.item_closed, 0);

    hr = g.cap_pool->add_FrameArrived(static_cast<FrameEvent *>(g.wgc_handler), &g.arrived_tok);
    if (FAILED(hr)) { write_err(err_dst, err_cap, err_len, "FrameArrived", hr); return false; }
    g.arrived_added = true;

    hr = g.cap_item->add_Closed(static_cast<ClosedEvent *>(g.wgc_handler), &g.closed_tok);
    if (FAILED(hr)) { write_err(err_dst, err_cap, err_len, "GraphicsCaptureItem::Closed", hr); return false; }
    g.closed_added = true;

    hr = g.cap_session->StartCapture();
    if (FAILED(hr)) { write_err(err_dst, err_cap, err_len, "StartCapture", hr); return false; }
    return true;
}

bool add_doc_script(const wchar_t *wscript, uint8_t *err_dst, size_t err_cap, uint64_t *err_len) {
    ScriptWait *sw = alloc_wait_ref<IUnknown>();
    if (!sw) {
        write_err(err_dst, err_cap, err_len, "adding the page's scripts", E_OUTOFMEMORY);
        return false;
    }
    auto handler = make_owned_handler<
        ICoreWebView2AddScriptToExecuteOnDocumentCreatedCompletedHandler,
        HRESULT, LPCWSTR, ScriptWait, on_script_added>(sw);
    if (!handler) {
        sw->release();
        write_err(err_dst, err_cap, err_len, "adding the page's scripts", E_OUTOFMEMORY);
        return false;
    }
    HRESULT hr = g.webview->AddScriptToExecuteOnDocumentCreated(wscript, handler.Get());
    if (FAILED(hr)) {
        sw->release();
        write_err(err_dst, err_cap, err_len, "adding the page's scripts", hr);
        return false;
    }
    bool done = wait_sta_flag(&sw->done, kStartTimeoutMs);
    HRESULT res = sw->hr;
    sw->release();
    if (!done) {
        write_err(err_dst, err_cap, err_len, "adding the page's scripts timed out", S_OK);
        return false;
    }
    if (FAILED(res)) {
        write_err(err_dst, err_cap, err_len, "adding the page's scripts", res);
        return false;
    }
    return true;
}

void unpremultiply_bgra(uint8_t *pixels, size_t n) {
    for (size_t i = 0; i + 4 <= n; i += 4) {
        unsigned a = pixels[i + 3];
        if (!a || a == 255u) continue;
        for (size_t k = 0; k < 3; ++k) {
            unsigned c = pixels[i + k];
            pixels[i + k] = static_cast<uint8_t>(c >= a ? 255u : (c * 255u + a / 2u) / a);
        }
    }
}

} // namespace

extern "C" {

int32_t br_runtime_version(uint8_t *dst, size_t cap) {
    LPWSTR ver = nullptr;
    HRESULT hr = GetAvailableCoreWebView2BrowserVersionString(nullptr, &ver);
    if (FAILED(hr) || !ver || !ver[0]) {
        if (ver) CoTaskMemFree(ver);
        return 0;
    }
    size_t len = 0;
    uint8_t *utf8 = wide_to_utf8_alloc(ver, &len);
    CoTaskMemFree(ver);
    if (!utf8 || len == 0 || len > cap) {
        free(utf8);
        return 0;
    }
    memcpy(dst, utf8, len);
    free(utf8);
    return static_cast<int32_t>(len);
}

int32_t br_init(
    uint32_t w, uint32_t h,
    const uint8_t *webview_data, size_t webview_data_len,
    const uint8_t *mapped_folder, size_t mapped_folder_len,
    uint32_t nav_kind, const uint8_t *nav_entry, size_t nav_entry_len,
    bool audio, bool own,
    const uint8_t *css_script, size_t css_script_len,
    uint8_t *err_dst, size_t err_cap, uint64_t *err_len) {
    if (err_len) *err_len = 0;
    g.destroying = false;
    g.width = w;
    g.height = h;
    g.nav_kind = nav_kind;
    g.want_audio = audio;
    g.want_own = own;
    free(g.nav_entry);
    g.nav_entry = nullptr;
    g.nav_entry_len = 0;
    if (nav_entry_len > 0) {
        g.nav_entry = static_cast<uint8_t *>(malloc(nav_entry_len));
        if (!g.nav_entry) {
            write_err(err_dst, err_cap, err_len, "out of memory", E_OUTOFMEMORY);
            return 3;
        }
        memcpy(g.nav_entry, nav_entry, nav_entry_len);
        g.nav_entry_len = nav_entry_len;
    }

    SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
    HRESULT hr = CoInitializeEx(nullptr, COINIT_APARTMENTTHREADED);
    if (FAILED(hr) && hr != RPC_E_CHANGED_MODE) {
        write_err(err_dst, err_cap, err_len, "CoInitializeEx", hr);
        return 3;
    }
    if (SUCCEEDED(hr)) g.com_init = true;

    if (!ensure_winrt_api()) {
        write_err(err_dst, err_cap, err_len, "WinRT system libraries are unavailable", S_OK);
        return 3;
    }

    DispatcherQueueOptions dq_opts = {};
    dq_opts.dwSize = sizeof(dq_opts);
    dq_opts.threadType = DQTYPE_THREAD_CURRENT;
    dq_opts.apartmentType = DQTAT_COM_STA;
    hr = g_api.create_dq(dq_opts, reinterpret_cast<PDISPATCHERQUEUECONTROLLER *>(g.dq.GetAddressOf()));
    if (FAILED(hr)) {
        write_err(err_dst, err_cap, err_len, "CreateDispatcherQueueController", hr);
        return 3;
    }

    g.hwnd = create_host_window(w, h, err_dst, err_cap, err_len);
    if (!g.hwnd) return 3;

    hr = activate_instance(L"Windows.UI.Composition.Compositor", g.compositor.GetAddressOf());
    if (FAILED(hr) || !g.compositor) {
        write_err(err_dst, err_cap, err_len, "Compositor", hr);
        return 3;
    }
    ComPtr<WUCD::ICompositorDesktopInterop> desktop_interop;
    hr = g.compositor.As(&desktop_interop);
    if (FAILED(hr) || !desktop_interop) {
        write_err(err_dst, err_cap, err_len, "ICompositorDesktopInterop", hr);
        return 3;
    }
    hr = desktop_interop->CreateDesktopWindowTarget(g.hwnd, FALSE, g.desktop_target.GetAddressOf());
    if (FAILED(hr) || !g.desktop_target) {
        write_err(err_dst, err_cap, err_len, "CreateDesktopWindowTarget", hr);
        return 3;
    }
    hr = g.compositor->CreateContainerVisual(g.root_container.GetAddressOf());
    if (SUCCEEDED(hr) && g.root_container) hr = g.root_container.As(&g.root_visual);
    if (FAILED(hr) || !g.root_visual) {
        write_err(err_dst, err_cap, err_len, "CreateContainerVisual", hr);
        return 3;
    }
    Vector2 size_vec = {static_cast<float>(w), static_cast<float>(h)};
    hr = g.root_visual->put_Size(size_vec);
    if (FAILED(hr)) {
        write_err(err_dst, err_cap, err_len, "sizing the page's visual", hr);
        return 3;
    }
    ComPtr<WUC::ICompositionTarget> comp_target;
    hr = g.desktop_target.As(&comp_target);
    if (SUCCEEDED(hr) && comp_target) hr = comp_target->put_Root(g.root_visual.Get());
    if (FAILED(hr)) {
        write_err(err_dst, err_cap, err_len, "SetRoot", hr);
        return 3;
    }

    wchar_t *wdata = utf8_to_wide(webview_data, webview_data_len);
    if (!wdata) {
        write_err(err_dst, err_cap, err_len, "invalid WebView2 data path", S_OK);
        return 3;
    }
    void *omem = malloc(sizeof(EnvOptions));
    if (!omem) {
        free(wdata);
        write_err(err_dst, err_cap, err_len, "WebView2 options allocation", E_OUTOFMEMORY);
        return 3;
    }
    ComPtr<ICoreWebView2EnvironmentOptions> opts;
    opts.Attach(new (BrPlace{}, omem) EnvOptions());

    ULONGLONG start_ms = GetTickCount64();
    EnvWait *ew = alloc_wait_ref<ICoreWebView2Environment>();
    auto env_handler = ew ? make_owned_handler<
        ICoreWebView2CreateCoreWebView2EnvironmentCompletedHandler,
        HRESULT, ICoreWebView2Environment *, EnvWait, on_env_created>(ew) : nullptr;
    if (!ew || !env_handler) {
        if (ew) ew->release();
        free(wdata);
        write_err(err_dst, err_cap, err_len, "starting WebView2", E_OUTOFMEMORY);
        return 3;
    }
    hr = CreateCoreWebView2EnvironmentWithOptions(nullptr, wdata, opts.Get(), env_handler.Get());
    free(wdata);
    if (FAILED(hr)) {
        ew->release();
        write_err(err_dst, err_cap, err_len, "starting WebView2", hr);
        return 3;
    }
    bool env_done = wait_sta_flag(&ew->done, kStartTimeoutMs);
    HRESULT env_hr = ew->hr;
    ComPtr<ICoreWebView2Environment> env_obj = ew->value;
    ew->release();
    if (!env_done) {
        write_err(err_dst, err_cap, err_len, "WebView2 didn't start", S_OK);
        return 3;
    }
    if (FAILED(env_hr) || !env_obj) {
        write_err(err_dst, err_cap, err_len, "starting WebView2", env_hr);
        return 3;
    }
    hr = env_obj.As(&g.env3);
    if (FAILED(hr) || !g.env3) {
        write_err(err_dst, err_cap, err_len,
                  "this WebView2 Runtime is too old for browser sources (no composition hosting)", hr);
        return 3;
    }

    CompWait *cw = alloc_wait_ref<ICoreWebView2CompositionController>();
    auto comp_handler = cw ? make_owned_handler<
        ICoreWebView2CreateCoreWebView2CompositionControllerCompletedHandler,
        HRESULT, ICoreWebView2CompositionController *, CompWait, on_comp_created>(cw) : nullptr;
    if (!cw || !comp_handler) {
        if (cw) cw->release();
        write_err(err_dst, err_cap, err_len, "creating the page's view", E_OUTOFMEMORY);
        return 3;
    }
    hr = g.env3->CreateCoreWebView2CompositionController(g.hwnd, comp_handler.Get());
    if (FAILED(hr)) {
        cw->release();
        write_err(err_dst, err_cap, err_len, "creating the page's view", hr);
        return 3;
    }
    bool comp_done = wait_sta_flag(&cw->done, kStartTimeoutMs);
    HRESULT comp_hr = cw->hr;
    ComPtr<ICoreWebView2CompositionController> comp_obj = cw->value;
    cw->release();
    if (!comp_done) {
        write_err(err_dst, err_cap, err_len, "WebView2 didn't create the page's view", S_OK);
        return 3;
    }
    if (FAILED(comp_hr) || !comp_obj) {
        write_err(err_dst, err_cap, err_len, "creating the page's view", comp_hr);
        return 3;
    }
    g.comp_ctrl = comp_obj;

    ULONGLONG elapsed_ms = GetTickCount64() - start_ms;
    if (elapsed_ms > kStartWarnMs) {
        fprintf(stderr, "WebView2 took %.1f s to start\n", static_cast<double>(elapsed_ms) / 1000.0);
    }

    hr = g.comp_ctrl.As(&g.ctrl);
    if (FAILED(hr) || !g.ctrl) {
        write_err(err_dst, err_cap, err_len, "ICoreWebView2Controller", hr);
        return 3;
    }
    ComPtr<IUnknown> visual_unk;
    hr = g.root_visual.As(&visual_unk);
    if (SUCCEEDED(hr)) hr = g.comp_ctrl->put_RootVisualTarget(visual_unk.Get());
    if (FAILED(hr)) {
        write_err(err_dst, err_cap, err_len, "SetRootVisualTarget", hr);
        return 3;
    }
    ComPtr<ICoreWebView2Controller3> ctrl3;
    if (SUCCEEDED(g.ctrl.As(&ctrl3)) && ctrl3) {
        ctrl3->put_BoundsMode(COREWEBVIEW2_BOUNDS_MODE_USE_RAW_PIXELS);
        ctrl3->put_ShouldDetectMonitorScaleChanges(FALSE);
        ctrl3->put_RasterizationScale(1.0);
    }
    RECT bounds = {0, 0, static_cast<LONG>(w), static_cast<LONG>(h)};
    hr = g.ctrl->put_Bounds(bounds);
    if (FAILED(hr)) {
        write_err(err_dst, err_cap, err_len, "SetBounds", hr);
        return 3;
    }
    ComPtr<ICoreWebView2Controller2> ctrl2;
    if (SUCCEEDED(g.ctrl.As(&ctrl2)) && ctrl2) {
        COREWEBVIEW2_COLOR clear = {0, 0, 0, 0};
        hr = ctrl2->put_DefaultBackgroundColor(clear);
        if (FAILED(hr)) {
            write_err(err_dst, err_cap, err_len, "a transparent background", hr);
            return 3;
        }
    }
    hr = g.ctrl->put_IsVisible(TRUE);
    if (FAILED(hr)) {
        write_err(err_dst, err_cap, err_len, "SetIsVisible", hr);
        return 3;
    }
    hr = g.ctrl->get_CoreWebView2(g.webview.GetAddressOf());
    if (FAILED(hr) || !g.webview) {
        write_err(err_dst, err_cap, err_len, "CoreWebView2", hr);
        return 3;
    }

    ComPtr<ICoreWebView2Settings> settings;
    if (SUCCEEDED(g.webview->get_Settings(settings.GetAddressOf())) && settings) {
        settings->put_AreDefaultContextMenusEnabled(FALSE);
        settings->put_AreDefaultScriptDialogsEnabled(FALSE);
        settings->put_AreHostObjectsAllowed(FALSE);
        settings->put_IsWebMessageEnabled((audio || own) ? TRUE : FALSE);
        settings->put_IsStatusBarEnabled(FALSE);
        settings->put_IsZoomControlEnabled(FALSE);
        settings->put_AreDevToolsEnabled(FALSE);
    }

    if (mapped_folder_len > 0) {
        ComPtr<ICoreWebView2_3> wv3;
        hr = g.webview.As(&wv3);
        if (FAILED(hr) || !wv3) {
            write_err(err_dst, err_cap, err_len,
                      "this WebView2 Runtime is too old for local browser sources (no virtual host mapping)", hr);
            return 3;
        }
        wchar_t *wfolder = utf8_to_wide(mapped_folder, mapped_folder_len);
        if (!wfolder) {
            write_err(err_dst, err_cap, err_len, "mapping the page's folder", E_INVALIDARG);
            return 3;
        }
        // DENY blocks all cross-origin access while permitting same-origin loads.
        hr = wv3->SetVirtualHostNameToFolderMapping(
            L"isocast-file.localhost", wfolder, COREWEBVIEW2_HOST_RESOURCE_ACCESS_KIND_DENY);
        free(wfolder);
        if (FAILED(hr)) {
            write_err(err_dst, err_cap, err_len, "mapping the page's folder", hr);
            return 3;
        }
    }

    if (!start_wgc(w, h, err_dst, err_cap, err_len)) return 3;

    if (!add_doc_script(kSuppressPrintScript, err_dst, err_cap, err_len)) return 3;

    if (css_script_len > 0) {
        wchar_t *wcss = utf8_to_wide(css_script, css_script_len);
        if (!wcss) {
            write_err(err_dst, err_cap, err_len, "invalid CSS script", S_OK);
            return 3;
        }
        bool ok = add_doc_script(wcss, err_dst, err_cap, err_len);
        free(wcss);
        if (!ok) return 3;
    }
    if (audio) {
        wchar_t *waudio = utf8_to_wide(reinterpret_cast<const uint8_t *>(kAudioScriptUtf8),
                                       strlen(kAudioScriptUtf8));
        if (!waudio) {
            write_err(err_dst, err_cap, err_len, "invalid audio script", S_OK);
            return 3;
        }
        bool ok = add_doc_script(waudio, err_dst, err_cap, err_len);
        free(waudio);
        if (!ok) return 3;
    }

    EventRegistrationToken tok{};
    auto nw_h = make_handler<ICoreWebView2NewWindowRequestedEventHandler,
                             ICoreWebView2 *, ICoreWebView2NewWindowRequestedEventArgs *, on_new_window>(nullptr);
    if (nw_h) g.webview->add_NewWindowRequested(nw_h.Get(), &tok);

    auto sd_h = make_handler<ICoreWebView2ScriptDialogOpeningEventHandler,
                             ICoreWebView2 *, ICoreWebView2ScriptDialogOpeningEventArgs *, on_script_dialog>(nullptr);
    if (sd_h) g.webview->add_ScriptDialogOpening(sd_h.Get(), &tok);

    auto perm_h = make_handler<ICoreWebView2PermissionRequestedEventHandler,
                               ICoreWebView2 *, ICoreWebView2PermissionRequestedEventArgs *, on_permission>(nullptr);
    if (perm_h) g.webview->add_PermissionRequested(perm_h.Get(), &tok);

    ComPtr<ICoreWebView2_4> wv4;
    if (SUCCEEDED(g.webview.As(&wv4)) && wv4) {
        auto dl_h = make_handler<ICoreWebView2DownloadStartingEventHandler,
                                 ICoreWebView2 *, ICoreWebView2DownloadStartingEventArgs *, on_download>(nullptr);
        if (dl_h) wv4->add_DownloadStarting(dl_h.Get(), &tok);
    }
    ComPtr<ICoreWebView2_5> wv5;
    if (SUCCEEDED(g.webview.As(&wv5)) && wv5) {
        auto cc_h = make_handler<ICoreWebView2ClientCertificateRequestedEventHandler,
                                 ICoreWebView2 *, ICoreWebView2ClientCertificateRequestedEventArgs *, on_client_cert>(nullptr);
        if (cc_h) wv5->add_ClientCertificateRequested(cc_h.Get(), &tok);
    }
    ComPtr<ICoreWebView2_10> wv10;
    if (SUCCEEDED(g.webview.As(&wv10)) && wv10) {
        auto ba_h = make_handler<ICoreWebView2BasicAuthenticationRequestedEventHandler,
                                 ICoreWebView2 *, ICoreWebView2BasicAuthenticationRequestedEventArgs *, on_basic_auth>(nullptr);
        if (ba_h) wv10->add_BasicAuthenticationRequested(ba_h.Get(), &tok);
    }
    ComPtr<ICoreWebView2_18> wv18;
    if (SUCCEEDED(g.webview.As(&wv18)) && wv18) {
        auto eu_h = make_handler<ICoreWebView2LaunchingExternalUriSchemeEventHandler,
                                 ICoreWebView2 *, ICoreWebView2LaunchingExternalUriSchemeEventArgs *, on_external_uri>(nullptr);
        if (eu_h) wv18->add_LaunchingExternalUriScheme(eu_h.Get(), &tok);
    }

    if (audio || own) {
        auto wm_h = make_handler<ICoreWebView2WebMessageReceivedEventHandler,
                                 ICoreWebView2 *, ICoreWebView2WebMessageReceivedEventArgs *, on_web_message>(nullptr);
        hr = wm_h ? g.webview->add_WebMessageReceived(wm_h.Get(), &tok) : E_OUTOFMEMORY;
        if (FAILED(hr)) {
            write_err(err_dst, err_cap, err_len, "listening to the page", hr);
            return 3;
        }
    }

    auto ns_h = make_handler<ICoreWebView2NavigationStartingEventHandler,
                             ICoreWebView2 *, ICoreWebView2NavigationStartingEventArgs *, on_nav_starting>(nullptr);
    hr = ns_h ? g.webview->add_NavigationStarting(ns_h.Get(), &tok) : E_OUTOFMEMORY;
    if (FAILED(hr)) { write_err(err_dst, err_cap, err_len, "NavigationStarting", hr); return 3; }

    auto fns_h = make_handler<ICoreWebView2NavigationStartingEventHandler,
                              ICoreWebView2 *, ICoreWebView2NavigationStartingEventArgs *, on_frame_nav_starting>(nullptr);
    hr = fns_h ? g.webview->add_FrameNavigationStarting(fns_h.Get(), &tok) : E_OUTOFMEMORY;
    if (FAILED(hr)) { write_err(err_dst, err_cap, err_len, "FrameNavigationStarting", hr); return 3; }

    auto nc_h = make_handler<ICoreWebView2NavigationCompletedEventHandler,
                             ICoreWebView2 *, ICoreWebView2NavigationCompletedEventArgs *, on_nav_completed>(nullptr);
    hr = nc_h ? g.webview->add_NavigationCompleted(nc_h.Get(), &tok) : E_OUTOFMEMORY;
    if (FAILED(hr)) { write_err(err_dst, err_cap, err_len, "NavigationCompleted", hr); return 3; }

    auto pf_h = make_handler<ICoreWebView2ProcessFailedEventHandler,
                             ICoreWebView2 *, ICoreWebView2ProcessFailedEventArgs *, on_process_failed>(nullptr);
    hr = pf_h ? g.webview->add_ProcessFailed(pf_h.Get(), &tok) : E_OUTOFMEMORY;
    if (FAILED(hr)) { write_err(err_dst, err_cap, err_len, "ProcessFailed", hr); return 3; }

    g.timer = CreateWaitableTimerExW(nullptr, nullptr, CREATE_WAITABLE_TIMER_HIGH_RESOLUTION, TIMER_ALL_ACCESS);
    return 0;
}

int32_t br_navigate(const uint8_t *uri, size_t len) {
    if (!g.webview) return static_cast<int32_t>(E_FAIL);
    wchar_t *wuri = utf8_to_wide(uri, len);
    if (!wuri) return static_cast<int32_t>(E_INVALIDARG);
    HRESULT hr = g.webview->Navigate(wuri);
    free(wuri);
    return SUCCEEDED(hr) ? 0 : static_cast<int32_t>(hr);
}

void br_reload(void) {
    if (g.webview) g.webview->Reload();
}

void br_set_visible(bool visible) {
    if (g.ctrl) g.ctrl->put_IsVisible(visible ? TRUE : FALSE);
}

void br_pump(void) {
    MSG msg;
    ULONGLONG start = GetTickCount64();
    for (uint32_t count = 0; count < kMaxPumpMessages; ++count) {
        if (!PeekMessageW(&msg, nullptr, 0, 0, PM_REMOVE)) break;
        TranslateMessage(&msg);
        DispatchMessageW(&msg);
        if (GetTickCount64() - start >= kMaxPumpMs) break;
    }
}

uint32_t br_wait(uint64_t wait_us, bool watch_frame, bool infinite) {
    if (infinite) {
        MsgWaitForMultipleObjectsEx(0, nullptr, INFINITE, QS_ALLINPUT, MWMO_INPUTAVAILABLE);
        return 0;
    }
    HANDLE handles[2];
    DWORD count = 0;
    if (watch_frame && g.cap_ready) {
        handles[count++] = g.cap_ready;
    }
    if (g.timer) {
        LARGE_INTEGER rel;
        int64_t hns = static_cast<int64_t>(wait_us * 10ULL);
        if (hns < 1) hns = 1;
        rel.QuadPart = -hns;
        SetWaitableTimer(g.timer, &rel, 0, nullptr, nullptr, FALSE);
        handles[count++] = g.timer;
    }
    uint64_t ms64 = wait_us / 1000ULL + 1ULL;
    DWORD millis = ms64 > 0x7fffffffULL ? 0x7fffffffU : static_cast<DWORD>(ms64);
    DWORD woke = MsgWaitForMultipleObjectsEx(
        count, count > 0 ? handles : nullptr, millis, QS_ALLINPUT, MWMO_INPUTAVAILABLE);
    return (watch_frame && g.cap_ready && woke == WAIT_OBJECT_0) ? 1u : 0u;
}

uint32_t br_event(uint64_t *arg, uint64_t *text_len) {
    if (!g.ev_head) {
        if (arg) *arg = 0;
        if (text_len) *text_len = 0;
        return 0;
    }
    EventNode *n = g.ev_head;
    g.ev_head = n->next;
    if (!g.ev_head) g.ev_tail = nullptr;
    if (n->text && g.ev_bytes >= n->text_len) g.ev_bytes -= n->text_len;
    if (n->kind == kEvtWebMessage && g.ev_web_count > 0) g.ev_web_count--;
    g.ev_cur = n;
    if (arg) *arg = n->arg;
    if (text_len) *text_len = n->aux;
    return n->kind;
}

void br_event_text(uint8_t *dst, size_t n) {
    if (g.ev_cur && g.ev_cur->text && n == g.ev_cur->text_len && n > 0) {
        memcpy(dst, g.ev_cur->text, n);
    }
}

void br_event_release(void) {
    free_event(g.ev_cur);
    g.ev_cur = nullptr;
}

void br_capture_clear(void) {
    capture_clear_internal();
}

int32_t br_capture_drain(uint8_t *err_dst, size_t err_cap, uint64_t *err_len) {
    if (err_len) *err_len = 0;
    HRESULT hr = capture_drain_internal();
    if (SUCCEEDED(hr)) return 0;
    write_err(err_dst, err_cap, err_len, "reading the page's picture", hr);
    return is_fatal_hr(hr) ? 2 : 1;
}

int32_t br_capture_read(uint8_t *pixels, size_t n, uint64_t *base_age_us,
                        uint8_t *err_dst, size_t err_cap, uint64_t *err_len) {
    if (err_len) *err_len = 0;
    if (base_age_us) *base_age_us = 0;
    HRESULT hr = capture_drain_internal();
    if (FAILED(hr)) {
        write_err(err_dst, err_cap, err_len, "reading the page's picture", hr);
        return is_fatal_hr(hr) ? 3 : 2;
    }
    if (!g.pending_frame) return 0;
    if (n != static_cast<size_t>(g.width) * g.height * 4) {
        close_frame(g.pending_frame);
        write_err(err_dst, err_cap, err_len, "picture buffer size mismatch", S_OK);
        return 3;
    }

    ComPtr<WGC::IDirect3D11CaptureFrame> frame = g.pending_frame;
    g.pending_frame.Reset();

    TimeSpan ts = {};
    bool has_ts = SUCCEEDED(frame->get_SystemRelativeTime(&ts));
    SizeInt32 content = {};
    hr = frame->get_ContentSize(&content);
    uint32_t cw = 0, ch = 0;
    if (SUCCEEDED(hr)) {
        cw = content.Width > 0 ? static_cast<uint32_t>(content.Width) : 0u;
        ch = content.Height > 0 ? static_cast<uint32_t>(content.Height) : 0u;
        if (cw > g.width) cw = g.width;
        if (ch > g.height) ch = g.height;
        if (cw > 0 && ch > 0) {
            ComPtr<IDirect3DSurface> surf;
            ComPtr<IDirect3DDxgiInterfaceAccess> access;
            ComPtr<ID3D11Texture2D> src_tex;
            hr = frame->get_Surface(surf.GetAddressOf());
            if (SUCCEEDED(hr) && surf) hr = surf.As(&access);
            if (SUCCEEDED(hr) && access) {
                hr = access->GetInterface(__uuidof(ID3D11Texture2D),
                                          reinterpret_cast<void **>(src_tex.GetAddressOf()));
            }
            if (SUCCEEDED(hr) && src_tex) {
                D3D11_BOX box = {0, 0, 0, cw, ch, 1};
                g.d3d_ctx->CopySubresourceRegion(g.staging.Get(), 0, 0, 0, 0, src_tex.Get(), 0, &box);
            }
        }
    }
    close_frame(frame);
    if (FAILED(hr)) {
        write_err(err_dst, err_cap, err_len, "copying the page's picture", hr);
        return is_fatal_hr(hr) ? 3 : 2;
    }

    if (cw == 0 || ch == 0) {
        memset(pixels, 0, n);
    } else {
        D3D11_MAPPED_SUBRESOURCE mapped = {};
        hr = g.d3d_ctx->Map(g.staging.Get(), 0, D3D11_MAP_READ, 0, &mapped);
        if (FAILED(hr)) {
            write_err(err_dst, err_cap, err_len, "reading the page's picture back", hr);
            return is_fatal_hr(hr) ? 3 : 2;
        }
        size_t row = static_cast<size_t>(g.width) * 4;
        size_t copy = static_cast<size_t>(cw) * 4;
        size_t pitch = static_cast<size_t>(mapped.RowPitch);
        const uint8_t *src = static_cast<const uint8_t *>(mapped.pData);
        if (cw == g.width && pitch == row) {
            memcpy(pixels, src, static_cast<size_t>(ch) * row);
        } else {
            for (uint32_t y = 0; y < ch; ++y) {
                uint8_t *dst_row = pixels + static_cast<size_t>(y) * row;
                memcpy(dst_row, src + static_cast<size_t>(y) * pitch, copy);
                if (copy < row) memset(dst_row + copy, 0, row - copy);
            }
        }
        if (ch < g.height) {
            memset(pixels + static_cast<size_t>(ch) * row, 0, static_cast<size_t>(g.height - ch) * row);
        }
        g.d3d_ctx->Unmap(g.staging.Get(), 0);
        unpremultiply_bgra(pixels, n);
    }

    int64_t now_100ns = 0;
    if (has_ts && base_age_us && qpc_100ns(&now_100ns)) {
        int64_t diff = now_100ns - ts.Duration;
        if (diff > 0) {
            uint64_t us = static_cast<uint64_t>(diff / 10);
            *base_age_us = us > kMaxFrameAgeUs ? kMaxFrameAgeUs : us;
        }
    }
    return 1;
}

bool br_capture_health(uint8_t *err_dst, size_t err_cap, uint64_t *err_len) {
    if (err_len) *err_len = 0;
    if (InterlockedCompareExchange(&g.item_closed, 0, 0) != 0) {
        write_err(err_dst, err_cap, err_len, "the page's capture item closed", S_OK);
        return false;
    }
    if (g.d3d_dev) {
        HRESULT hr = g.d3d_dev->GetDeviceRemovedReason();
        if (FAILED(hr)) {
            write_err(err_dst, err_cap, err_len, "the page's Direct3D 11 device was lost", hr);
            return false;
        }
    }
    return true;
}

void br_destroy(void) {
    g.destroying = true;
    if (g.wgc_handler) {
        InterlockedExchange(&g.wgc_handler->active, 0);
    }
    if (g.arrived_added && g.cap_pool) {
        g.cap_pool->remove_FrameArrived(g.arrived_tok);
        g.arrived_added = false;
    }
    if (g.closed_added && g.cap_item) {
        g.cap_item->remove_Closed(g.closed_tok);
        g.closed_added = false;
    }
    if (g.cap_session) {
        ComPtr<IClosable> c;
        if (SUCCEEDED(g.cap_session.As(&c)) && c) c->Close();
        g.cap_session.Reset();
    }
    close_frame(g.pending_frame);
    if (g.cap_pool) {
        ComPtr<IClosable> c;
        if (SUCCEEDED(g.cap_pool.As(&c)) && c) c->Close();
        g.cap_pool.Reset();
    }
    g.cap_item.Reset();
    if (g.wgc_handler) {
        g.wgc_handler->ready_event = nullptr;
        g.wgc_handler->closed_flag = nullptr;
        g.wgc_handler->Release();
        g.wgc_handler = nullptr;
    }
    if (g.cap_ready) {
        CloseHandle(g.cap_ready);
        g.cap_ready = nullptr;
    }
    g.staging.Reset();
    g.winrt_dev.Reset();
    g.d3d_ctx.Reset();
    g.d3d_dev.Reset();

    if (g.ctrl) {
        g.ctrl->Close();
    }
    g.webview.Reset();
    g.ctrl.Reset();
    g.comp_ctrl.Reset();
    g.env3.Reset();

    g.root_visual.Reset();
    g.root_container.Reset();
    g.desktop_target.Reset();
    g.compositor.Reset();
    g.dq.Reset();

    if (g.timer) {
        CloseHandle(g.timer);
        g.timer = nullptr;
    }
    if (g.hwnd) {
        DestroyWindow(g.hwnd);
        g.hwnd = nullptr;
    }

    br_event_release();
    while (g.ev_head) {
        EventNode *n = g.ev_head;
        g.ev_head = n->next;
        free_event(n);
    }
    g.ev_tail = nullptr;
    g.ev_bytes = 0;
    g.ev_web_count = 0;

    free(g.nav_entry);
    g.nav_entry = nullptr;
    g.nav_entry_len = 0;

    if (g.com_init) {
        CoUninitialize();
        g.com_init = false;
    }
}

} // extern "C"
