// Windows dxgi-nt shared-frame ring fetch, D3D11 adapter selection, and
// generational surface handle table. Supports both Kind 1 (DXGI SHARED_NTHANDLE
// keyed-mutex texture) and Kind 2 (read-only tightly-packed BGRA section),
// matching blood/apps/isocastd-win/native/ring.c and blood/ctl/native/win.c.
#include "projector_win.h"

#include <stdio.h>
#include <string.h>

#define DROP_COM(p) do { if (p) { IUnknown_Release((IUnknown *)(p)); (p) = NULL; } } while (0)

typedef struct {
    uint32_t count;
    uint32_t kind;
    uint64_t luid;
    uint64_t handles[ISOPROJ_MAX_SLOTS];
} WinRingReply;

_Static_assert(sizeof(WinRingReply) == 80, "Windows ring reply ABI");

typedef struct {
    uint32_t kind;
    uint32_t width;
    uint32_t height;
    bool is_bgra;
    ID3D11Texture2D *tex;
    IDXGIKeyedMutex *key;
    uint8_t *section;
    uint32_t gen;
} WinSurfaceSlot;

static struct {
    bool tried;
    ID3D11Device *dev;
    ID3D11Device1 *dev1;
    ID3D11DeviceContext *ctx;
    ID3D11DeviceContext1 *ctx1;
    IDXGIFactory2 *factory;
    uint64_t luid;
} g_d3d;

static WinSurfaceSlot g_slots[ISOPROJ_MAX_SURFACES];
static uint32_t g_live_count = 0;
static uint32_t g_next_scan = 0;

bool isoproj_win_d3d_is_lost(HRESULT hr) {
    if (hr == DXGI_ERROR_DEVICE_REMOVED ||
        hr == DXGI_ERROR_DEVICE_RESET ||
        hr == DXGI_ERROR_DEVICE_HUNG ||
        hr == DXGI_ERROR_DRIVER_INTERNAL_ERROR) {
        return true;
    }
    if (g_d3d.dev) {
        HRESULT reason = ID3D11Device_GetDeviceRemovedReason(g_d3d.dev);
        if (reason != S_OK) return true;
    }
    return false;
}

// Match frame.dxgi and surface_host_win.c adapter selection order: hardware
// non-Basic-Display-Adapter first, falling back to WARP software GPU.
bool isoproj_win_d3d_ensure(
    ID3D11Device **out_dev,
    ID3D11Device1 **out_dev1,
    ID3D11DeviceContext **out_ctx,
    ID3D11DeviceContext1 **out_ctx1,
    IDXGIFactory2 **out_factory,
    uint64_t *out_luid)
{
    if (!g_d3d.tried) {
        g_d3d.tried = true;
        const D3D_FEATURE_LEVEL level = D3D_FEATURE_LEVEL_11_0;
        IDXGIFactory1 *fac1 = NULL;
        if (SUCCEEDED(CreateDXGIFactory1(&IID_IDXGIFactory1, (void **)&fac1)) && fac1) {
            IDXGIAdapter1 *a = NULL;
            for (UINT i = 0; !g_d3d.dev && SUCCEEDED(IDXGIFactory1_EnumAdapters1(fac1, i, &a)); i++) {
                DXGI_ADAPTER_DESC1 d;
                if (SUCCEEDED(IDXGIAdapter1_GetDesc1(a, &d)) &&
                    (d.Flags & DXGI_ADAPTER_FLAG_SOFTWARE) == 0 &&
                    !(d.VendorId == 0x1414u && d.DeviceId == 0x008cu)) {
                    (void)D3D11CreateDevice(
                        (IDXGIAdapter *)a, D3D_DRIVER_TYPE_UNKNOWN, NULL,
                        D3D11_CREATE_DEVICE_BGRA_SUPPORT, &level, 1,
                        D3D11_SDK_VERSION, &g_d3d.dev, NULL, &g_d3d.ctx);
                }
                DROP_COM(a);
            }
            DROP_COM(fac1);
        }
        if (!g_d3d.dev) {
            (void)D3D11CreateDevice(
                NULL, D3D_DRIVER_TYPE_WARP, NULL,
                D3D11_CREATE_DEVICE_BGRA_SUPPORT, &level, 1,
                D3D11_SDK_VERSION, &g_d3d.dev, NULL, &g_d3d.ctx);
        }
        if (g_d3d.dev) {
            IDXGIDevice *dxdev = NULL;
            IDXGIAdapter *adapter = NULL;
            DXGI_ADAPTER_DESC adesc;
            bool ok =
                SUCCEEDED(ID3D11Device_QueryInterface(g_d3d.dev, &IID_ID3D11Device1, (void **)&g_d3d.dev1)) &&
                SUCCEEDED(ID3D11DeviceContext_QueryInterface(g_d3d.ctx, &IID_ID3D11DeviceContext1, (void **)&g_d3d.ctx1)) &&
                SUCCEEDED(ID3D11Device_QueryInterface(g_d3d.dev, &IID_IDXGIDevice, (void **)&dxdev)) &&
                SUCCEEDED(IDXGIDevice_GetAdapter(dxdev, &adapter)) &&
                SUCCEEDED(IDXGIAdapter_GetDesc(adapter, &adesc)) &&
                SUCCEEDED(IDXGIAdapter_GetParent(adapter, &IID_IDXGIFactory2, (void **)&g_d3d.factory));
            DROP_COM(adapter);
            DROP_COM(dxdev);
            if (ok) {
                g_d3d.luid = ((uint64_t)(uint32_t)adesc.AdapterLuid.HighPart << 32) |
                             (uint32_t)adesc.AdapterLuid.LowPart;
            } else {
                isoproj_win_d3d_shutdown();
                g_d3d.tried = true;
            }
        }
    }
    if (!g_d3d.dev || !g_d3d.dev1 || !g_d3d.ctx || !g_d3d.ctx1 || !g_d3d.factory) {
        return false;
    }
    if (out_dev) *out_dev = g_d3d.dev;
    if (out_dev1) *out_dev1 = g_d3d.dev1;
    if (out_ctx) *out_ctx = g_d3d.ctx;
    if (out_ctx1) *out_ctx1 = g_d3d.ctx1;
    if (out_factory) *out_factory = g_d3d.factory;
    if (out_luid) *out_luid = g_d3d.luid;
    return true;
}

void isoproj_win_d3d_shutdown(void) {
    isoproj_surface_shutdown();
    DROP_COM(g_d3d.factory);
    DROP_COM(g_d3d.ctx1);
    DROP_COM(g_d3d.ctx);
    DROP_COM(g_d3d.dev1);
    DROP_COM(g_d3d.dev);
    g_d3d.luid = 0;
    g_d3d.tried = false;
}

static void release_slot_resources(WinSurfaceSlot *s) {
    DROP_COM(s->key);
    DROP_COM(s->tex);
    if (s->section) {
        UnmapViewOfFile(s->section);
        s->section = NULL;
    }
    s->kind = 0;
    s->width = 0;
    s->height = 0;
}

static uint32_t alloc_handle(const WinSurfaceSlot *src) {
    for (uint32_t i = 0; i < ISOPROJ_MAX_SURFACES; i++) {
        uint32_t idx = (g_next_scan + i) % ISOPROJ_MAX_SURFACES;
        if (g_slots[idx].kind == 0) {
            uint32_t gen = (g_slots[idx].gen + 1u) & 0xFFFFu;
            if (gen == 0) gen = 1;
            g_slots[idx] = *src;
            g_slots[idx].gen = gen;
            g_live_count++;
            g_next_scan = (idx + 1u) % ISOPROJ_MAX_SURFACES;
            return (gen << 16) | (idx + 1u);
        }
    }
    return 0;
}

bool isoproj_surface_borrow(uint32_t handle, IsoProjWinSurface *out) {
    if (handle == 0 || !out) return false;
    uint32_t idx1 = handle & 0xFFFFu;
    uint32_t gen = handle >> 16;
    if (idx1 == 0 || idx1 > ISOPROJ_MAX_SURFACES) return false;
    const WinSurfaceSlot *s = &g_slots[idx1 - 1u];
    if (s->kind == 0 || s->gen != gen) return false;
    out->kind = s->kind;
    out->width = s->width;
    out->height = s->height;
    out->is_bgra = s->is_bgra;
    out->tex = s->tex;
    out->key = s->key;
    out->section = s->section;
    return true;
}

uint32_t isoproj_surface_in_use(uint32_t handle) {
    // host_win.c copies shared textures/sections into per-tile private D3D11
    // textures and releases IDXGIKeyedMutex synchronously inside isoproj_tx_commit.
    (void)handle;
    return 0u;
}

void isoproj_surface_release(uint32_t handle) {
    if (handle == 0) return;
    uint32_t idx1 = handle & 0xFFFFu;
    uint32_t gen = handle >> 16;
    if (idx1 == 0 || idx1 > ISOPROJ_MAX_SURFACES) return;
    WinSurfaceSlot *s = &g_slots[idx1 - 1u];
    if (s->kind != 0 && s->gen == gen) {
        release_slot_resources(s);
        g_live_count--;
    }
}

uint32_t isoproj_surface_live_count(void) {
    return g_live_count;
}

void isoproj_surface_invalidate_service(void) {
    // Named pipe broker is connected fresh per ring fetch.
}

void isoproj_surface_shutdown(void) {
    for (uint32_t i = 0; i < ISOPROJ_MAX_SURFACES; i++) {
        if (g_slots[i].kind != 0) {
            release_slot_resources(&g_slots[i]);
        }
    }
    g_live_count = 0;
}

static int32_t pipe_transfer_timed(HANDLE pipe, void *buf, DWORD len, uint32_t timeout_ms,
                                   bool is_write, DWORD *out_done) {
    if (out_done) *out_done = 0;
    HANDLE ev = CreateEventW(NULL, TRUE, FALSE, NULL);
    if (!ev) return ISOPROJ_FETCH_IO;
    uint8_t *p = (uint8_t *)buf;
    DWORD done = 0;
    ULONGLONG deadline = GetTickCount64() + (ULONGLONG)timeout_ms;
    int32_t rc = ISOPROJ_FETCH_OK;

    while (done < len) {
        ResetEvent(ev);
        OVERLAPPED ov;
        memset(&ov, 0, sizeof(ov));
        ov.hEvent = ev;
        DWORD moved = 0;
        BOOL ok = is_write
            ? WriteFile(pipe, p + done, len - done, &moved, &ov)
            : ReadFile(pipe, p + done, len - done, &moved, &ov);
        if (!ok) {
            DWORD err = GetLastError();
            if (err == ERROR_IO_PENDING) {
                ULONGLONG now = GetTickCount64();
                DWORD rem = (now < deadline) ? (DWORD)(deadline - now) : 0u;
                DWORD w = WaitForSingleObject(ev, rem);
                if (w != WAIT_OBJECT_0) {
                    CancelIoEx(pipe, &ov);
                    if (GetOverlappedResult(pipe, &ov, &moved, TRUE) && moved > 0) {
                        done += moved;
                    }
                    rc = ISOPROJ_FETCH_TIMEOUT;
                    break;
                }
                if (!GetOverlappedResult(pipe, &ov, &moved, FALSE)) {
                    rc = ISOPROJ_FETCH_IO;
                    break;
                }
            } else {
                rc = ISOPROJ_FETCH_IO;
                break;
            }
        }
        if (moved == 0) {
            rc = ISOPROJ_FETCH_IO;
            break;
        }
        done += moved;
    }
    CloseHandle(ev);
    if (out_done) *out_done = done;
    return rc;
}

int32_t isoproj_surface_fetch_ring(
    const uint8_t *service, size_t service_len,
    const uint8_t *token, size_t token_len,
    uint32_t expected_slots,
    uint32_t color_space,
    uint32_t timeout_ms,
    uint32_t *out_handles, size_t out_handles_len,
    uint32_t *out_meta, size_t out_meta_len)
{
    (void)color_space;
    if (!service || service_len == 0 || service_len > 96 || memchr(service, 0, service_len) != NULL) {
        return ISOPROJ_FETCH_IO;
    }
    if (!token || token_len != 16) return ISOPROJ_FETCH_IO;
    if (expected_slots == 0 || expected_slots > ISOPROJ_MAX_SLOTS) return ISOPROJ_FETCH_IO;
    if (!out_handles || out_handles_len < expected_slots) return ISOPROJ_FETCH_IO;
    if (!out_meta || out_meta_len < 3) return ISOPROJ_FETCH_IO;
    if (ISOPROJ_MAX_SURFACES - g_live_count < expected_slots) return ISOPROJ_FETCH_TABLE_FULL;
    if (timeout_ms == 0) timeout_ms = 1;

    uint32_t ring_w = out_meta[0];
    uint32_t ring_h = out_meta[1];
    if (ring_w == 0 || ring_h == 0 || ring_w > ISOPROJ_MAX_SIDE || ring_h > ISOPROJ_MAX_SIDE ||
        (uint64_t)ring_w * (uint64_t)ring_h * (uint64_t)expected_slots > 67108864uLL) {
        return ISOPROJ_FETCH_BAD_FORMAT;
    }
    bool is_bgra = (out_meta[2] != ISOPROJ_FMT_RGBA);
    DWORD want_pid = 0;
    if (out_meta_len >= 4 && out_meta[3] > 0 && out_meta[3] < 0x7FFFFFFFu) {
        want_pid = isoproj_ipc_server_pid((int32_t)out_meta[3]);
    }

    WCHAR path[128] = L"\\\\.\\pipe\\";
    int wlen = MultiByteToWideChar(CP_UTF8, MB_ERR_INVALID_CHARS, (const char *)service, (int)service_len,
                                   path + 9, 110);
    if (wlen <= 0) return ISOPROJ_FETCH_IO;
    path[9 + wlen] = 0;
    if (!isoproj_win_pipe_name_valid(path)) return ISOPROJ_FETCH_IO;

    if (!isoproj_win_d3d_ensure(NULL, NULL, NULL, NULL, NULL, NULL)) {
        return ISOPROJ_FETCH_OPEN_FAIL;
    }

    DWORD broker_pid = 0;
    HANDLE broker = isoproj_win_open_verified_pipe(path, want_pid, &broker_pid, true, timeout_ms);
    if (!broker) {
        DWORD err = GetLastError();
        if (err == ERROR_SEM_TIMEOUT) return ISOPROJ_FETCH_TIMEOUT;
        return ISOPROJ_FETCH_LOOKUP;
    }

    uint8_t req[24];
    memcpy(req, token, 16);
    uint64_t luid = g_d3d.luid;
    memcpy(req + 16, &luid, sizeof(luid));

    WinRingReply reply;
    memset(&reply, 0, sizeof(reply));
    DWORD got_bytes = 0;
    int32_t trc = pipe_transfer_timed(broker, req, (DWORD)sizeof(req), timeout_ms, true, NULL);
    if (trc == ISOPROJ_FETCH_OK) {
        trc = pipe_transfer_timed(broker, &reply, (DWORD)sizeof(reply), timeout_ms, false, &got_bytes);
    }
    CloseHandle(broker);
    if (trc != ISOPROJ_FETCH_OK) {
        // N5: Close any duplicated handles that landed just as timeout/cancel fired.
        size_t h_off = offsetof(WinRingReply, handles);
        if (got_bytes > h_off) {
            size_t n_full = (got_bytes - h_off) / sizeof(uint64_t);
            if (n_full > ISOPROJ_MAX_SLOTS) n_full = ISOPROJ_MAX_SLOTS;
            for (size_t i = 0; i < n_full; i++) {
                HANDLE h = (HANDLE)(uintptr_t)reply.handles[i];
                if (h && h != INVALID_HANDLE_VALUE) CloseHandle(h);
            }
        }
        return trc;
    }

    if (reply.count == 0) return ISOPROJ_FETCH_REFUSED;

    bool valid = (reply.count == expected_slots &&
                  (reply.kind == ISOPROJ_WIN_KIND_SECTION ||
                   (reply.kind == ISOPROJ_WIN_KIND_TEXTURE && reply.luid == g_d3d.luid)));

    WinSurfaceSlot imported[ISOPROJ_MAX_SLOTS];
    memset(imported, 0, sizeof(imported));
    int32_t rc = valid ? ISOPROJ_FETCH_OK : ISOPROJ_FETCH_BAD_REPLY;

    uint32_t hcount = (reply.count <= ISOPROJ_MAX_SLOTS) ? reply.count : ISOPROJ_MAX_SLOTS;
    for (uint32_t i = 0; i < hcount; i++) {
        HANDLE h = (HANDLE)(uintptr_t)reply.handles[i];
        if (rc == ISOPROJ_FETCH_OK) {
            if (!h || h == INVALID_HANDLE_VALUE) {
                rc = ISOPROJ_FETCH_OPEN_FAIL;
            } else if (reply.kind == ISOPROJ_WIN_KIND_SECTION) {
                size_t bytes = (size_t)ring_w * (size_t)ring_h * 4u;
                void *view = MapViewOfFile(h, FILE_MAP_READ, 0, 0, bytes);
                if (!view) {
                    rc = ISOPROJ_FETCH_OPEN_FAIL;
                } else {
                    imported[i].kind = ISOPROJ_WIN_KIND_SECTION;
                    imported[i].width = ring_w;
                    imported[i].height = ring_h;
                    imported[i].is_bgra = is_bgra;
                    imported[i].section = (uint8_t *)view;
                }
            } else {
                ID3D11Texture2D *tex = NULL;
                IDXGIKeyedMutex *key = NULL;
                if (FAILED(ID3D11Device1_OpenSharedResource1(
                        g_d3d.dev1, h, &IID_ID3D11Texture2D, (void **)&tex)) || !tex) {
                    rc = ISOPROJ_FETCH_OPEN_FAIL;
                } else {
                    D3D11_TEXTURE2D_DESC d;
                    ID3D11Texture2D_GetDesc(tex, &d);
                    bool fmt_ok = (d.Format == DXGI_FORMAT_B8G8R8A8_UNORM ||
                                   d.Format == DXGI_FORMAT_R8G8B8A8_UNORM);
                    if (d.Width != ring_w || d.Height != ring_h || !fmt_ok ||
                        d.ArraySize != 1 || d.MipLevels != 1 || d.SampleDesc.Count != 1 ||
                        FAILED(ID3D11Texture2D_QueryInterface(tex, &IID_IDXGIKeyedMutex, (void **)&key)) || !key) {
                        DROP_COM(key);
                        DROP_COM(tex);
                        rc = ISOPROJ_FETCH_BAD_FORMAT;
                    } else {
                        imported[i].kind = ISOPROJ_WIN_KIND_TEXTURE;
                        imported[i].width = ring_w;
                        imported[i].height = ring_h;
                        imported[i].is_bgra = (d.Format == DXGI_FORMAT_B8G8R8A8_UNORM);
                        imported[i].tex = tex;
                        imported[i].key = key;
                    }
                }
            }
        }
        if (h && h != INVALID_HANDLE_VALUE) CloseHandle(h);
    }

    if (rc != ISOPROJ_FETCH_OK) {
        for (uint32_t i = 0; i < hcount; i++) release_slot_resources(&imported[i]);
        return rc;
    }

    for (uint32_t i = 0; i < expected_slots; i++) {
        out_handles[i] = alloc_handle(&imported[i]);
    }
    out_meta[0] = ring_w;
    out_meta[1] = ring_h;
    out_meta[2] = imported[0].is_bgra ? ISOPROJ_FMT_BGRA : ISOPROJ_FMT_RGBA;
    return ISOPROJ_FETCH_OK;
}