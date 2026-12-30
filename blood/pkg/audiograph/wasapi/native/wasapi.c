#define WIN32_LEAN_AND_MEAN
#define COBJMACROS
#include <windows.h>
#include <mmdeviceapi.h>
#include <audioclient.h>
#include <audioclientactivationparams.h>
#include <initguid.h>
#include <functiondiscoverykeys_devpkey.h>
#include <stdatomic.h>
#include <stdbool.h>
#include <stdint.h>
#include <stdlib.h>
#include <string.h>

/* COM interfaces declared without C UUID definitions in the SDK. */
static const GUID float_format = {WAVE_FORMAT_IEEE_FLOAT,0,0x0010,{0x80,0,0,0xaa,0,0x38,0x9b,0x71}};
static const GUID enumerator_class = {0xbcde0395,0xe52f,0x467c,{0x8e,0x3d,0xc4,0x57,0x92,0x91,0x69,0x2e}};
static const GUID enumerator_iid = {0xa95664d2,0x9614,0x4f35,{0xa7,0x46,0xde,0x8d,0xb6,0x36,0x17,0xe6}};
static const GUID client_iid = {0x1cb9ad4c,0xdbfa,0x4c32,{0xb1,0x78,0xc2,0xf5,0x68,0xa7,0x03,0xb2}};
static const GUID client3_iid = {0x7ed4ee07,0x8e67,0x4cd4,{0x8c,0x1a,0x2b,0x7a,0x59,0x87,0xad,0x42}};
static const GUID capture_iid = {0xc8adbd64,0xe71e,0x48a0,{0xa4,0xde,0x18,0x5c,0x39,0x5c,0xd3,0x17}};
static const GUID render_iid = {0xf294acfc,0x3146,0x4483,{0xa7,0xbf,0xad,0xdc,0xa7,0xc2,0x60,0xe2}};
static const GUID clock_iid = {0xcd63314f,0x3fba,0x4a1b,{0x81,0x2c,0xef,0x96,0x35,0x87,0x28,0xe7}};
static const GUID completion_iid = {0x41d949ab,0x9862,0x444a,{0x80,0xf6,0xc2,0x61,0x33,0x4d,0xa5,0xeb}};

enum { Q = 128, CAP = 64, SLOTS = 32, TICKS = 141120000, HNS = 10000000 };
enum { STALE = -1, DEVICE = -2, UNSUPPORTED = -3, INVALID = -4, CAPACITY = -5 };
typedef struct {
    uint32_t channels, rate, input, preferred;
    uint8_t uid[512], name[1024];
} Row;

static HRESULT enumerator(IMMDeviceEnumerator **out) {
    return CoCreateInstance(&enumerator_class, NULL, CLSCTX_INPROC_SERVER, &enumerator_iid, (void **)out);
}

static bool unavailable(HRESULT hr) {
    return hr == AUDCLNT_E_SERVICE_NOT_RUNNING || hr == E_NOTFOUND ||
           hr == HRESULT_FROM_WIN32(RPC_S_SERVER_UNAVAILABLE) ||
           hr == HRESULT_FROM_WIN32(ERROR_SERVICE_DISABLED) ||
           hr == HRESULT_FROM_WIN32(ERROR_SERVICE_NOT_ACTIVE);
}

static bool utf8(LPCWSTR name, uint8_t *out, int size) {
    return name && WideCharToMultiByte(CP_UTF8, WC_ERR_INVALID_CHARS, name, -1, (LPSTR)out, size, NULL, NULL);
}

static bool describe(IMMDevice *device, LPCWSTR preferred, bool input, Row *r) {
    LPWSTR id = NULL;
    IAudioClient *client = NULL;
    WAVEFORMATEX *format = NULL;
    bool ok = false;
    if (FAILED(IMMDevice_GetId(device, &id)) || !utf8(id, r->uid, sizeof r->uid)) goto done;
    if (FAILED(IMMDevice_Activate(device, &client_iid, CLSCTX_ALL, NULL, (void **)&client)) ||
        FAILED(IAudioClient_GetMixFormat(client, &format))) goto done;
    r->preferred = preferred && !wcscmp(id, preferred);
    r->input = input;
    r->channels = format->nChannels;
    r->rate = format->nSamplesPerSec;
    IPropertyStore *props;
    if (SUCCEEDED(IMMDevice_OpenPropertyStore(device, STGM_READ, &props))) {
        PROPVARIANT v = {0};
        if (SUCCEEDED(IPropertyStore_GetValue(props, &PKEY_Device_FriendlyName, &v)) && v.vt == VT_LPWSTR)
            utf8(v.pwszVal, r->name, sizeof r->name);
        PropVariantClear(&v);
        IPropertyStore_Release(props);
    }
    if (!r->name[0]) memcpy(r->name, r->uid, sizeof r->uid);
    ok = r->rate && r->channels;
done:
    if (client) IAudioClient_Release(client);
    CoTaskMemFree(format);
    CoTaskMemFree(id);
    return ok;
}

int32_t blood_wasapi_list(Row *rows, size_t cap) {
    HRESULT co = CoInitializeEx(NULL, COINIT_MULTITHREADED);
    if (FAILED(co) && co != RPC_E_CHANGED_MODE) return DEVICE;
    IMMDeviceEnumerator *e = NULL;
    HRESULT hr = enumerator(&e);
    int32_t n = 0;
    for (int input = 0; SUCCEEDED(hr) && input <= 1; ++input) {
        EDataFlow flow = input ? eCapture : eRender;
        IMMDeviceCollection *devices = NULL;
        hr = IMMDeviceEnumerator_EnumAudioEndpoints(e, flow, DEVICE_STATE_ACTIVE, &devices);
        if (FAILED(hr)) break;
        IMMDevice *def = NULL;
        LPWSTR id = NULL;
        if (SUCCEEDED(IMMDeviceEnumerator_GetDefaultAudioEndpoint(e, flow, eConsole, &def))) {
            IMMDevice_GetId(def, &id);
            IMMDevice_Release(def);
        }
        UINT count = 0;
        hr = IMMDeviceCollection_GetCount(devices, &count);
        for (UINT j = 0; j < count && n < 65537; ++j) {
            IMMDevice *d = NULL;
            if (FAILED(IMMDeviceCollection_Item(devices, j, &d))) continue;
            Row r = {0};
            if (describe(d, id, input != 0, &r)) {
                if ((size_t)n < cap) rows[n] = r;
                ++n;
            }
            IMMDevice_Release(d);
        }
        CoTaskMemFree(id);
        IMMDeviceCollection_Release(devices);
    }
    if (e) IMMDeviceEnumerator_Release(e);
    if (SUCCEEDED(co)) CoUninitialize();
    return FAILED(hr) && !unavailable(hr) ? DEVICE : n;
}

typedef HANDLE (WINAPI *Boost)(LPCWSTR, LPDWORD);
typedef BOOL (WINAPI *Revert)(HANDLE);
static Boost boost;
static Revert revert;
static INIT_ONCE avrt_once = INIT_ONCE_STATIC_INIT;
static DWORD avrt_slot = FLS_OUT_OF_INDEXES;

static VOID CALLBACK leave(PVOID handle) {
    if (handle && revert) revert(handle);
}

static BOOL CALLBACK init_avrt(PINIT_ONCE once, PVOID param, PVOID *ctx) {
    (void)once; (void)param; (void)ctx;
    HMODULE lib = LoadLibraryExW(L"avrt.dll", NULL, LOAD_LIBRARY_SEARCH_SYSTEM32);
    if (lib) {
        boost = (Boost)GetProcAddress(lib, "AvSetMmThreadCharacteristicsW");
        revert = (Revert)GetProcAddress(lib, "AvRevertMmThreadCharacteristics");
        if (boost && revert) avrt_slot = FlsAlloc(leave);
    }
    return TRUE;
}

bool blood_wasapi_realtime(uint32_t period, uint32_t computation, uint32_t constraint) {
    if (!computation || computation > constraint || constraint > period) return false;
    InitOnceExecuteOnce(&avrt_once, init_avrt, NULL, NULL);
    if (avrt_slot == FLS_OUT_OF_INDEXES) return false;
    if (FlsGetValue(avrt_slot)) return true;
    DWORD index = 0;
    HANDLE h = boost(L"Pro Audio", &index);
    if (!h) return false;
    if (FlsSetValue(avrt_slot, h)) return true;
    leave(h);
    return false;
}

void blood_wasapi_revert(void) {
    InitOnceExecuteOnce(&avrt_once, init_avrt, NULL, NULL);
    if (avrt_slot == FLS_OUT_OF_INDEXES) return;
    HANDLE h = FlsGetValue(avrt_slot);
    if (h && FlsSetValue(avrt_slot, NULL)) leave(h);
}

static uint64_t ticks(uint64_t count, uint64_t hz) {
    return count / hz * TICKS + count % hz * TICKS / hz;
}

uint64_t blood_wasapi_now(void) {
    LARGE_INTEGER count, hz;
    if (!QueryPerformanceFrequency(&hz) || !QueryPerformanceCounter(&count)) return 0;
    return ticks((uint64_t)count.QuadPart, (uint64_t)hz.QuadPart);
}

bool blood_wasapi_wait(uint64_t deadline) {
    HANDLE timer = CreateWaitableTimerExW(NULL, NULL, CREATE_WAITABLE_TIMER_HIGH_RESOLUTION,
                                           TIMER_MODIFY_STATE | SYNCHRONIZE);
    if (!timer) timer = CreateWaitableTimerW(NULL, FALSE, NULL);
    if (!timer) return false;
    bool ok = true;
    for (;;) {
        uint64_t now = blood_wasapi_now();
        if (!now) { ok = false; break; }
        if (now >= deadline) break;
        uint64_t d = deadline - now;
        LARGE_INTEGER due;
        due.QuadPart = -(LONGLONG)(d / TICKS * HNS + (d % TICKS * HNS + TICKS - 1) / TICKS);
        if (!SetWaitableTimer(timer, &due, 0, NULL, NULL, FALSE) ||
            WaitForSingleObject(timer, INFINITE) != WAIT_OBJECT_0) { ok = false; break; }
    }
    CloseHandle(timer);
    return ok;
}

/* Heap-owned completion, including activation data. The call can time out
 * before the OS completes it. No callback references the opening stack. */
typedef struct {
    IActivateAudioInterfaceCompletionHandler handler;
    LONG refs;
    HANDLE done;
    HRESULT result;
    IAudioClient *client;
    AUDIOCLIENT_ACTIVATION_PARAMS params;
    PROPVARIANT prop;
} Activation;
typedef IActivateAudioInterfaceCompletionHandler Completion;

static ULONG STDMETHODCALLTYPE add_ref(Completion *cb) {
    return (ULONG)InterlockedIncrement(&((Activation *)cb)->refs);
}
static ULONG STDMETHODCALLTYPE drop_ref(Completion *cb) {
    Activation *a = (Activation *)cb;
    LONG refs = InterlockedDecrement(&a->refs);
    if (!refs) {
        if (a->client) IAudioClient_Release(a->client);
        if (a->done) CloseHandle(a->done);
        free(a);
    }
    return (ULONG)refs;
}
static HRESULT STDMETHODCALLTYPE query(Completion *cb, REFIID iid, void **out) {
    if (!out) return E_POINTER;
    *out = NULL;
    if (!IsEqualIID(iid, &IID_IUnknown) && !IsEqualIID(iid, &IID_IAgileObject) &&
        !IsEqualIID(iid, &completion_iid)) return E_NOINTERFACE;
    *out = cb;
    add_ref(cb);
    return S_OK;
}
static HRESULT STDMETHODCALLTYPE activated(Completion *cb, IActivateAudioInterfaceAsyncOperation *operation) {
    Activation *a = (Activation *)cb;
    IUnknown *obj = NULL;
    HRESULT result = E_FAIL;
    HRESULT hr = IActivateAudioInterfaceAsyncOperation_GetActivateResult(operation, &result, &obj);
    if (SUCCEEDED(hr)) hr = result;
    if (SUCCEEDED(hr)) hr = obj ? IUnknown_QueryInterface(obj, &client_iid, (void **)&a->client) : E_FAIL;
    if (obj) IUnknown_Release(obj);
    a->result = hr;
    SetEvent(a->done);
    return S_OK;
}
static IActivateAudioInterfaceCompletionHandlerVtbl completion_vtable = {query, add_ref, drop_ref, activated};

static HRESULT process_client(DWORD pid, bool exclude, IAudioClient **out) {
    HMODULE lib = LoadLibraryExW(L"mmdevapi.dll", NULL, LOAD_LIBRARY_SEARCH_SYSTEM32);
    if (!lib) return E_NOTIMPL;
    typedef HRESULT (WINAPI *Activate)(LPCWSTR, REFIID, PROPVARIANT *, Completion *,
                                       IActivateAudioInterfaceAsyncOperation **);
    Activate activate = (Activate)GetProcAddress(lib, "ActivateAudioInterfaceAsync");
    HRESULT hr = E_NOTIMPL;
    if (activate) {
        Activation *a = calloc(1, sizeof *a);
        if (!a) { FreeLibrary(lib); return E_OUTOFMEMORY; }
        a->handler.lpVtbl = &completion_vtable;
        a->refs = 1;
        a->done = CreateEventW(NULL, FALSE, FALSE, NULL);
        a->params.ActivationType = AUDIOCLIENT_ACTIVATION_TYPE_PROCESS_LOOPBACK;
        a->params.ProcessLoopbackParams.TargetProcessId = pid;
        a->params.ProcessLoopbackParams.ProcessLoopbackMode = exclude ?
            PROCESS_LOOPBACK_MODE_EXCLUDE_TARGET_PROCESS_TREE : PROCESS_LOOPBACK_MODE_INCLUDE_TARGET_PROCESS_TREE;
        a->prop.vt = VT_BLOB;
        a->prop.blob.cbSize = sizeof a->params;
        a->prop.blob.pBlobData = (BYTE *)&a->params;
        IActivateAudioInterfaceAsyncOperation *op = NULL;
        hr = a->done ? activate(VIRTUAL_AUDIO_DEVICE_PROCESS_LOOPBACK, &client_iid, &a->prop,
                                &a->handler, &op) : E_OUTOFMEMORY;
        if (SUCCEEDED(hr)) {
            hr = WaitForSingleObject(a->done, 5000) == WAIT_OBJECT_0 ? a->result : E_NOTIMPL;
            if (SUCCEEDED(hr)) { *out = a->client; a->client = NULL; }
        }
        if (op) IActivateAudioInterfaceAsyncOperation_Release(op);
        drop_ref(&a->handler);
    }
    FreeLibrary(lib);
    return hr;
}

typedef struct { float pcm[2 * Q]; int64_t pts; } Block;
typedef struct {
    _Alignas(64) _Atomic unsigned write;
    _Alignas(64) _Atomic unsigned read;
    Block slots[CAP];
} Ring;

static bool push(Ring *r, const Block *b) {
    unsigned w = atomic_load_explicit(&r->write, memory_order_relaxed);
    if (w - atomic_load_explicit(&r->read, memory_order_acquire) == CAP) return false;
    r->slots[w % CAP] = *b;
    atomic_store_explicit(&r->write, w + 1, memory_order_release);
    return true;
}

static bool pop(Ring *r, Block *b) {
    unsigned i = atomic_load_explicit(&r->read, memory_order_relaxed);
    if (i == atomic_load_explicit(&r->write, memory_order_acquire)) return false;
    *b = r->slots[i % CAP];
    atomic_store_explicit(&r->read, i + 1, memory_order_release);
    return true;
}

enum { MODE_OUTPUT, MODE_INPUT, MODE_LOOPBACK, MODE_INCLUDE_PID, MODE_EXCLUDE_PID };
typedef struct {
    Ring ring;
    Block partial;
    unsigned offset;
    _Atomic uint64_t xruns, frames;
    _Atomic int error;
    WCHAR uid[512];
    unsigned mode, first, channels, rate, size;
    bool stereo;
    DWORD pid;
    HANDLE thread, stop, ready, event;
    IAudioClient *client;
    IAudioCaptureClient *capture;
    IAudioRenderClient *render;
    IAudioClock *clock;
} Stream;

static float clamp(float x) {
    return x >= -1 && x <= 1 ? x : x > 1 ? 1 : x < -1 ? -1 : 0;
}

static void capture_pcm(Stream *s, const float *src, unsigned n, uint64_t pts) {
    for (unsigned i = 0; i < n; ++i) {
        unsigned j = s->offset;
        if (!j) s->partial.pts = (int64_t)(pts + ticks(i, s->rate));
        size_t k = (size_t)i * s->channels + s->first;
        float left = src ? clamp(src[k]) : 0;
        s->partial.pcm[j] = left;
        s->partial.pcm[Q + j] = s->stereo && src ? clamp(src[k + 1]) : left;
        if (++s->offset == Q) {
            if (!push(&s->ring, &s->partial)) atomic_fetch_add(&s->xruns, 1);
            s->offset = 0;
        }
    }
    atomic_fetch_add(&s->frames, n);
}

static void render_pcm(Stream *s, float *dst, unsigned n) {
    memset(dst, 0, (size_t)n * s->channels * sizeof(float));
    for (unsigned i = 0; i < n; ++i) {
        if (!s->offset && !pop(&s->ring, &s->partial)) {
            atomic_fetch_add(&s->xruns, 1);
            break;
        }
        size_t k = (size_t)i * s->channels + s->first;
        dst[k] = s->partial.pcm[s->offset];
        if (s->stereo) dst[k + 1] = s->partial.pcm[Q + s->offset];
        s->offset = (s->offset + 1) % Q;
    }
    atomic_fetch_add(&s->frames, n);
}

static HRESULT read_events(Stream *s) {
    for (;;) {
        UINT32 n;
        HRESULT hr = IAudioCaptureClient_GetNextPacketSize(s->capture, &n);
        if (FAILED(hr) || !n) return hr;
        BYTE *data = NULL;
        DWORD flags;
        UINT64 position, qpc = 0;
        hr = IAudioCaptureClient_GetBuffer(s->capture, &data, &n, &flags, &position, &qpc);
        if (FAILED(hr) || hr == AUDCLNT_S_BUFFER_EMPTY) return hr;
        if (flags & AUDCLNT_BUFFERFLAGS_DATA_DISCONTINUITY) {
            s->offset = 0;
            atomic_fetch_add(&s->xruns, 1);
        }
        uint64_t pts;
        if (qpc && !(flags & AUDCLNT_BUFFERFLAGS_TIMESTAMP_ERROR)) {
            pts = ticks(qpc, HNS);
        } else {
            /* Both clock APIs report QPC in 100 ns units. A virtual endpoint
             * may have no audio clock. Estimate the beginning of this packet. */
            UINT64 pos, when = 0;
            if (s->clock && FAILED(IAudioClock_GetPosition(s->clock, &pos, &when))) when = 0;
            uint64_t now = when ? ticks(when, HNS) : blood_wasapi_now();
            uint64_t span = ticks(n, s->rate);
            pts = now > span ? now - span : 0;
        }
        capture_pcm(s, (flags & AUDCLNT_BUFFERFLAGS_SILENT) ? NULL : (const float *)data, n, pts);
        hr = IAudioCaptureClient_ReleaseBuffer(s->capture, n);
        if (FAILED(hr) || WaitForSingleObject(s->stop, 0) == WAIT_OBJECT_0) return hr;
    }
}

static HRESULT write_event(Stream *s) {
    UINT32 padding;
    HRESULT hr = IAudioClient_GetCurrentPadding(s->client, &padding);
    if (FAILED(hr) || padding >= s->size) return hr;
    UINT32 n = s->size - padding;
    BYTE *data;
    hr = IAudioRenderClient_GetBuffer(s->render, n, &data);
    if (FAILED(hr)) return hr;
    render_pcm(s, (float *)data, n);
    return IAudioRenderClient_ReleaseBuffer(s->render, n, 0);
}

static HRESULT initialize(Stream *s, IMMDevice *device, WAVEFORMATEX *f, DWORD flags) {
    IAudioClient3 *low = NULL;
    if (device && SUCCEEDED(IAudioClient_QueryInterface(s->client, &client3_iid, (void **)&low))) {
        UINT32 normal, fundamental, minimum, maximum;
        HRESULT hr = IAudioClient3_GetSharedModeEnginePeriod(low, f, &normal, &fundamental, &minimum, &maximum);
        if (SUCCEEDED(hr) && minimum) {
            hr = IAudioClient3_InitializeSharedAudioStream(low, flags, minimum, f, NULL);
            IAudioClient3_Release(low);
            if (SUCCEEDED(hr)) return hr;
            /* A failed Initialize can leave the instance unusable. */
            IAudioClient_Release(s->client);
            s->client = NULL;
            hr = IMMDevice_Activate(device, &client_iid, CLSCTX_ALL, NULL, (void **)&s->client);
            if (FAILED(hr)) return hr;
        } else IAudioClient3_Release(low);
    }
    return IAudioClient_Initialize(s->client, AUDCLNT_SHAREMODE_SHARED, flags, 0, 0, f, NULL);
}

static int setup(Stream *s) {
    IMMDeviceEnumerator *e = NULL;
    IMMDevice *device = NULL;
    WAVEFORMATEX *mix = NULL;
    WAVEFORMATEXTENSIBLE converted = {0};
    WAVEFORMATEX *f = &converted.Format;
    DWORD flags = AUDCLNT_STREAMFLAGS_EVENTCALLBACK;
    if (s->mode >= MODE_LOOPBACK) flags |= AUDCLNT_STREAMFLAGS_LOOPBACK;
    int rc = DEVICE;
    if (s->mode >= MODE_INCLUDE_PID) {
        HRESULT hr = process_client(s->pid, s->mode == MODE_EXCLUDE_PID, &s->client);
        if (FAILED(hr)) return unavailable(hr) ? DEVICE : UNSUPPORTED;
        /* Process loopback has no physical device mix format. */
        *f = (WAVEFORMATEX){WAVE_FORMAT_IEEE_FLOAT, 2, 48000, 384000, 8, 32, 0};
        flags |= AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM;
    } else {
        if (FAILED(enumerator(&e))) goto done;
        EDataFlow direction = s->mode == MODE_INPUT ? eCapture : eRender;
        if (*s->uid) {
            if (FAILED(IMMDeviceEnumerator_GetDevice(e, s->uid, &device))) goto done;
            IMMEndpoint *ep;
            EDataFlow flow;
            static const GUID endpoint_iid = {0x1be09788,0x6894,0x4089,{0x85,0x86,0x9a,0x2a,0x6c,0x26,0x5a,0xc5}};
            if (FAILED(IMMDevice_QueryInterface(device, &endpoint_iid, (void **)&ep))) goto done;
            HRESULT hr = IMMEndpoint_GetDataFlow(ep, &flow);
            IMMEndpoint_Release(ep);
            if (FAILED(hr) || flow != direction) goto done;
        } else if (FAILED(IMMDeviceEnumerator_GetDefaultAudioEndpoint(e, direction, eConsole, &device))) goto done;
        if (FAILED(IMMDevice_Activate(device, &client_iid, CLSCTX_ALL, NULL, (void **)&s->client)) ||
            FAILED(IAudioClient_GetMixFormat(s->client, &mix))) goto done;
        if (!mix->nChannels || mix->nChannels > 64 || mix->nSamplesPerSec > 768000 || !mix->nSamplesPerSec) goto done;
        bool ext = mix->wFormatTag == WAVE_FORMAT_EXTENSIBLE && mix->cbSize >= 22;
        if (mix->wBitsPerSample == 32 && mix->nBlockAlign == 4 * mix->nChannels &&
            (mix->wFormatTag == WAVE_FORMAT_IEEE_FLOAT ||
             (ext && IsEqualGUID(&((WAVEFORMATEXTENSIBLE *)mix)->SubFormat, &float_format)))) {
            f = mix;
        } else {
            *f = (WAVEFORMATEX){WAVE_FORMAT_EXTENSIBLE, mix->nChannels, mix->nSamplesPerSec,
                4u * mix->nChannels * mix->nSamplesPerSec, (WORD)(4 * mix->nChannels), 32, 22};
            converted.Samples.wValidBitsPerSample = 32;
            converted.dwChannelMask = ext ? ((WAVEFORMATEXTENSIBLE *)mix)->dwChannelMask : 0;
            converted.SubFormat = float_format;
            flags |= AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM;
        }
    }
    s->channels = f->nChannels;
    s->rate = f->nSamplesPerSec;
    if (s->first >= s->channels || (s->stereo && s->first + 1 >= s->channels)) { rc = INVALID; goto done; }
    if (FAILED(initialize(s, device, f, flags))) {
        if (s->mode >= MODE_INCLUDE_PID) rc = UNSUPPORTED;
        goto done;
    }
    if (FAILED(IAudioClient_SetEventHandle(s->client, s->event))) goto done;
    if (s->mode == MODE_OUTPUT) {
        if (FAILED(IAudioClient_GetBufferSize(s->client, &s->size)) ||
            FAILED(IAudioClient_GetService(s->client, &render_iid, (void **)&s->render))) goto done;
        BYTE *data;
        if (FAILED(IAudioRenderClient_GetBuffer(s->render, s->size, &data)) ||
            FAILED(IAudioRenderClient_ReleaseBuffer(s->render, s->size, AUDCLNT_BUFFERFLAGS_SILENT))) goto done;
    } else if (FAILED(IAudioClient_GetService(s->client, &capture_iid, (void **)&s->capture))) goto done;
    IAudioClient_GetService(s->client, &clock_iid, (void **)&s->clock);
    rc = 0;
done:
    CoTaskMemFree(mix);
    if (device) IMMDevice_Release(device);
    if (e) IMMDeviceEnumerator_Release(e);
    return rc;
}

static DWORD WINAPI worker(void *arg) {
    Stream *s = arg;
    HRESULT co = CoInitializeEx(NULL, COINIT_MULTITHREADED);
    int rc = SUCCEEDED(co) ? setup(s) : DEVICE;
    if (!rc) {
        blood_wasapi_realtime(2666667, 1333333, 2666667);
        if (FAILED(IAudioClient_Start(s->client))) rc = DEVICE;
    }
    atomic_store(&s->error, rc);
    SetEvent(s->ready);
    if (!rc) {
        HANDLE waits[2] = {s->stop, s->event};
        for (;;) {
            DWORD which = WaitForMultipleObjects(2, waits, FALSE, s->mode >= MODE_INCLUDE_PID ? INFINITE : 1000);
            if (which == WAIT_OBJECT_0) break;
            HRESULT hr;
            if (which == WAIT_TIMEOUT) {
                /* An unplug can also stop event delivery. Check liveness
                 * without advancing a silent loopback endpoint. */
                UINT32 padding;
                hr = IAudioClient_GetCurrentPadding(s->client, &padding);
            } else hr = which == WAIT_OBJECT_0 + 1 ? (s->capture ? read_events(s) : write_event(s)) : E_FAIL;
            if (FAILED(hr)) {
                /* Invalidated endpoints must be reopened; never synthesize
                 * WouldBlock forever after hot-unplug or a service restart. */
                if (hr == AUDCLNT_E_DEVICE_INVALIDATED || hr == AUDCLNT_E_RESOURCES_INVALIDATED)
                    atomic_fetch_add(&s->xruns, 1);
                atomic_store(&s->error, DEVICE);
                break;
            }
        }
        IAudioClient_Stop(s->client);
    }
    blood_wasapi_revert();
    if (s->clock) IAudioClock_Release(s->clock);
    if (s->capture) IAudioCaptureClient_Release(s->capture);
    if (s->render) IAudioRenderClient_Release(s->render);
    if (s->client) IAudioClient_Release(s->client);
    if (SUCCEEDED(co)) CoUninitialize();
    return 0;
}

typedef struct { _Atomic uint64_t tag; Stream *stream; } Slot;
static Slot slots[SLOTS];
static _Atomic uint64_t serial;
#define BUSY_BIT (UINT64_C(1) << 63)

static Slot *claim(uint64_t h) {
    if (!h || (h & BUSY_BIT)) return NULL;
    Slot *slot = &slots[h % SLOTS];
    uint64_t expected = h;
    return atomic_compare_exchange_strong(&slot->tag, &expected, h | BUSY_BIT) ? slot : NULL;
}

static void destroy(Stream *s) {
    if (s->thread) {
        SetEvent(s->stop);
        WaitForSingleObject(s->thread, INFINITE);
        CloseHandle(s->thread);
    }
    if (s->event) CloseHandle(s->event);
    if (s->ready) CloseHandle(s->ready);
    if (s->stop) CloseHandle(s->stop);
    _aligned_free(s);
}

int32_t blood_wasapi_open(const uint8_t *uid, size_t len, uint32_t first, bool stereo,
                          uint32_t mode, uint32_t pid, uint64_t *handle) {
    *handle = 0;
    if (len >= 512 || mode > MODE_EXCLUDE_PID || (mode >= MODE_INCLUDE_PID && (!pid || len))) return INVALID;
    Stream *s = _aligned_malloc(sizeof *s, 64);
    if (!s) return CAPACITY;
    memset(s, 0, sizeof *s);
    if (len && (memchr(uid, 0, len) ||
        !MultiByteToWideChar(CP_UTF8, MB_ERR_INVALID_CHARS, (LPCCH)uid, (int)len, s->uid, 511))) {
        destroy(s);
        return INVALID;
    }
    s->first = first;
    s->stereo = stereo;
    s->mode = mode;
    s->pid = pid;
    s->stop = CreateEventW(NULL, TRUE, FALSE, NULL);
    s->event = CreateEventW(NULL, FALSE, FALSE, NULL);
    s->ready = CreateEventW(NULL, FALSE, FALSE, NULL);
    if (!s->stop || !s->event || !s->ready) { destroy(s); return CAPACITY; }
    for (unsigned i = 0; i < SLOTS; ++i) {
        Slot *slot = &slots[i];
        uint64_t expected = 0;
        if (!atomic_compare_exchange_strong(&slot->tag, &expected, BUSY_BIT)) continue;
        s->thread = CreateThread(NULL, 0, worker, s, 0, NULL);
        int rc = s->thread && WaitForSingleObject(s->ready, INFINITE) == WAIT_OBJECT_0 ?
                 atomic_load(&s->error) : DEVICE;
        if (rc) {
            destroy(s);
            atomic_store(&slot->tag, 0);
            return rc;
        }
        *handle = (atomic_fetch_add(&serial, 1) + 1) * SLOTS + i;
        slot->stream = s;
        atomic_store(&slot->tag, *handle);
        return 0;
    }
    destroy(s);
    return CAPACITY;
}

void blood_wasapi_close(uint64_t h) {
    if (!h || (h & BUSY_BIT)) return;
    Slot *slot = &slots[h % SLOTS];
    for (;;) {
        uint64_t expected = h;
        if (atomic_compare_exchange_strong(&slot->tag, &expected, BUSY_BIT)) break;
        if (expected != (h | BUSY_BIT)) return;
        SwitchToThread();
    }
    destroy(slot->stream);
    slot->stream = NULL;
    atomic_store(&slot->tag, 0);
}

int32_t blood_wasapi_read(uint64_t h, float *dst, size_t n, int64_t *pts) {
    if (n != 2 * Q) return INVALID;
    Slot *slot = claim(h);
    if (!slot) return STALE;
    Stream *s = slot->stream;
    int rc = s->mode == MODE_OUTPUT ? STALE : atomic_load(&s->error);
    Block b = {0};
    if (!rc) rc = pop(&s->ring, &b);
    memcpy(dst, b.pcm, sizeof b.pcm);
    *pts = b.pts;
    atomic_store(&slot->tag, h);
    return rc;
}

int32_t blood_wasapi_write(uint64_t h, const float *src, size_t n) {
    if (n != 2 * Q) return INVALID;
    Slot *slot = claim(h);
    if (!slot) return STALE;
    Stream *s = slot->stream;
    int rc = s->mode != MODE_OUTPUT ? STALE : atomic_load(&s->error);
    if (!rc) {
        Block b = {0};
        for (unsigned i = 0; i < 2 * Q; ++i) b.pcm[i] = clamp(src[i]);
        rc = push(&s->ring, &b);
    }
    atomic_store(&slot->tag, h);
    return rc;
}

int32_t blood_wasapi_stats(uint64_t h, uint64_t *xruns, uint64_t *frames, uint32_t *rate) {
    Slot *slot = claim(h);
    if (!slot) return STALE;
    Stream *s = slot->stream;
    *xruns = atomic_load(&s->xruns);
    *frames = atomic_load(&s->frames);
    *rate = s->rate;
    int rc = atomic_load(&s->error);
    atomic_store(&slot->tag, h);
    return rc;
}

static DWORD WINAPI producer(void *arg) {
    Stream *s = arg;
    float samples[Q * 2];
    for (unsigned i = 0; i < 10000; ++i) {
        float v = (float)(i + 1) / 10000;
        for (unsigned j = 0; j < Q; ++j) {
            samples[2 * j] = v;
            samples[2 * j + 1] = -v;
        }
        while (atomic_load(&s->ring.write) - atomic_load(&s->ring.read) == CAP) SwitchToThread();
        capture_pcm(s, i & 1 ? NULL : samples, 57, i + 1);
        capture_pcm(s, i & 1 ? NULL : samples + 114, Q - 57, i + 2);
    }
    return 0;
}

uint32_t blood_wasapi_ring_test(void) {
    Stream *s = _aligned_malloc(sizeof *s, 64);
    if (!s) return 0;
    memset(s, 0, sizeof *s);
    s->rate = 48000;
    s->channels = 2;
    s->stereo = true;
    Block b = {0};
    bool ok = !pop(&s->ring, &b);
    for (unsigned i = 0; i < CAP; ++i) ok &= push(&s->ring, &b);
    capture_pcm(s, NULL, Q, 1);
    ok &= atomic_load(&s->xruns) == 1;
    for (unsigned i = 0; i < CAP; ++i) ok &= pop(&s->ring, &b);
    float dst[2 * Q];
    for (unsigned i = 0; i < Q; ++i) b.pcm[i] = 0.5f;
    ok &= push(&s->ring, &b);
    render_pcm(s, dst, Q - 1);
    render_pcm(s, dst, 2);
    ok &= dst[0] == 0.5f && dst[1] == 0 && dst[2] == 0 && atomic_load(&s->xruns) == 2;
    HANDLE thread = CreateThread(NULL, 0, producer, s, 0, NULL);
    if (!thread) { _aligned_free(s); return 0; }
    for (unsigned i = 0; i < 10000; ++i) {
        while (!pop(&s->ring, &b)) SwitchToThread();
        float v = i & 1 ? 0 : (float)(i + 1) / 10000;
        ok &= b.pts == i + 1;
        for (unsigned j = 0; j < Q; ++j) ok &= b.pcm[j] == v && b.pcm[Q + j] == -v;
    }
    WaitForSingleObject(thread, INFINITE);
    CloseHandle(thread);
    _aligned_free(s);
    return ok ? 10000 : 0;
}

uint32_t blood_wasapi_pid(void) { return GetCurrentProcessId(); }
