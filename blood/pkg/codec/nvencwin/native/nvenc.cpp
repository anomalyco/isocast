// Bounded Windows D3D11/NVENC ABI boundary, adapted from
// crates/isocast-platform-windows/native/nvenc.cpp for Blood's frame.dxgi
// registry and generation-checked packet pool. No pixels cross this boundary.
// Uses no C++ STL/runtime symbols (no MSVCP140.dll, no exceptions, no RTTI).
#define WIN32_LEAN_AND_MEAN
#define NOMINMAX
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <windows.h>
#include <d3d11_4.h>
#include "../../../frame/dxgi/include/blood_dxgi.h"
#include "../../nvenc/include/nvEncodeAPI.h"

namespace {

// Asynchronous CPU bitstream output needs at least 4 + B-frame count slots.
// This encoder disables B-frames and lookahead; keep the matching Blood bound.
constexpr unsigned SLOTS_COUNT = 4;
constexpr unsigned MAX_SESSIONS = 32;
constexpr unsigned DEPTH = 128;
constexpr unsigned PACKETS = 2048;
constexpr uint16_t NV_BANK = 0x4e56;
constexpr size_t MAX_BYTES = 67108864;
constexpr uint32_t STALL_WAIT_MS = 1000;
constexpr uint32_t FINISH_WAIT_MS = 5000;
constexpr uint32_t ABORT_WAIT_MS = 250;
constexpr uint32_t BUSY_RETRY_MS = 2;
constexpr uint32_t NVIDIA_VENDOR_ID = 0x10de;

constexpr int AGAIN = -1;
constexpr int INTERNAL_ERROR = -2;

enum Rc : int32_t {
    RC_OK = 0,
    RC_BAD = -1,
    RC_STALE = -2,
    RC_BUSY = -3,
    RC_FAULT = -4,
    RC_DISABLED = -5,
    RC_EPOCH = -6,
    RC_OVERFLOW = -7,
};

enum InputFormat : uint32_t {
    FMT_BGRA8 = 0,
    FMT_RGBA10 = 1,
    FMT_NV12 = 2,
    FMT_P010 = 3,
};

struct Settings {
    uint32_t width, height, num, den;
    uint32_t bitrate, max_bitrate, constant_bitrate, keyframe_interval;
    uint32_t codec, input_depth, output_depth;
    uint32_t qp_i, qp_p, qp_b;
    uint32_t input_format, preset;
    uint32_t profile; // 0 = H.264 High (or HEVC Main/Main10), 1 = H.264 Constrained Baseline
};
static_assert(sizeof(Settings) == 68, "Settings ABI");

struct Output {
    uint64_t token, length;
    int64_t pts, dts, duration;
    uint64_t epoch;
    uint32_t kind, track, codec, bit_depth;
};
static_assert(sizeof(Output) == 64, "Output ABI");

struct AdapterInfo {
    uint64_t luid;
    uint64_t driver;
    uint32_t vendor;
    uint32_t device;
    uint32_t subsys;
    uint32_t revision;
    uint32_t has_dll;
    uint32_t flags; // bit 0 = device removed, bit 1 = driver version valid
};
static_assert(sizeof(AdapterInfo) == 40, "AdapterInfo ABI");

struct RawPacket {
    const uint8_t *data;
    uint64_t pts;
    uint32_t size, keyframe;
};

struct Resource {
    ID3D11Texture2D *texture;
    NV_ENC_REGISTERED_PTR registered;
    NV_ENC_INPUT_PTR mapped;
};

struct Slot {
    NV_ENC_OUTPUT_PTR buffer;
    HANDLE event;
    ID3D11Query *copy;
    bool copying;
    bool registered, completed, locked;
    Resource input;
};

volatile LONG g_sessions = 0;

bool has_nvenc_dll() {
    wchar_t path[MAX_PATH + 32];
    UINT n = GetSystemDirectoryW(path, MAX_PATH);
    if (n == 0 || n >= MAX_PATH) return false;
    if (path[n - 1] != L'\\') path[n++] = L'\\';
    static const wchar_t suffix[] = L"nvEncodeAPI64.dll";
    memcpy(path + n, suffix, sizeof(suffix));
    DWORD attrs = GetFileAttributesW(path);
    return attrs != INVALID_FILE_ATTRIBUTES && (attrs & FILE_ATTRIBUTE_DIRECTORY) == 0;
}

bool is_transient_nvenc(int status) {
    return status == NV_ENC_ERR_DEVICE_NOT_EXIST ||
           status == NV_ENC_ERR_OUT_OF_MEMORY ||
           status == NV_ENC_ERR_LOCK_BUSY ||
           status == NV_ENC_ERR_ENCODER_BUSY ||
           status == NV_ENC_ERR_INCOMPATIBLE_CLIENT_KEY;
}

bool is_transient_hr(HRESULT hr) {
    return hr == E_OUTOFMEMORY ||
           hr == DXGI_ERROR_DEVICE_REMOVED ||
           hr == DXGI_ERROR_DEVICE_HUNG ||
           hr == DXGI_ERROR_DEVICE_RESET;
}

bool guid_eq(const GUID &a, const GUID &b) {
    return memcmp(&a, &b, sizeof(GUID)) == 0;
}

void enable_multithread(ID3D11DeviceContext *ctx) {
    static const GUID multithread_iid = {
        0x9b7e4e00, 0x342c, 0x4106, {0xa1, 0x9f, 0x4f, 0x27, 0x04, 0xf6, 0x89, 0xf0}
    };
    ID3D11Multithread *mt = nullptr;
    if (SUCCEEDED(ctx->QueryInterface(multithread_iid, reinterpret_cast<void **>(&mt)))) {
        blood_dxgi_lock_context();
        mt->SetMultithreadProtected(TRUE);
        blood_dxgi_unlock_context();
        mt->Release();
    }
}

bool query_adapter(ID3D11Device *dev, AdapterInfo *out, uint8_t *name, size_t cap, uint32_t *name_len) {
    static const GUID dxgi_device_iid = {
        0x54ec77fa, 0x1377, 0x44e6, {0x8c, 0x32, 0x88, 0xfd, 0x5f, 0x44, 0xc8, 0x4c}
    };
    IDXGIDevice *dx = nullptr;
    if (FAILED(dev->QueryInterface(dxgi_device_iid, reinterpret_cast<void **>(&dx)))) return false;
    IDXGIAdapter *adapter = nullptr;
    HRESULT hr = dx->GetAdapter(&adapter);
    dx->Release();
    if (FAILED(hr) || !adapter) return false;
    DXGI_ADAPTER_DESC desc = {};
    hr = adapter->GetDesc(&desc);
    if (SUCCEEDED(hr)) {
        out->luid = (static_cast<uint64_t>(static_cast<uint32_t>(desc.AdapterLuid.HighPart)) << 32) |
                    static_cast<uint32_t>(desc.AdapterLuid.LowPart);
        out->vendor = desc.VendorId;
        out->device = desc.DeviceId;
        out->subsys = desc.SubSysId;
        out->revision = desc.Revision;
        // IDXGIDevice queries the UMD package version; ID3D11 IIDs are unsupported.
        LARGE_INTEGER umd = {};
        if (SUCCEEDED(adapter->CheckInterfaceSupport(dxgi_device_iid, &umd))) {
            out->driver = static_cast<uint64_t>(umd.QuadPart);
            out->flags |= 2u;
        }
        if (FAILED(dev->GetDeviceRemovedReason())) out->flags |= 1u;
        if (name && cap > 0 && name_len) {
            int wrote = WideCharToMultiByte(CP_UTF8, 0, desc.Description, -1,
                                            reinterpret_cast<char *>(name),
                                            static_cast<int>(cap > 1024 ? 1024 : cap),
                                            nullptr, nullptr);
            if (wrote > 1) *name_len = static_cast<uint32_t>(wrote - 1);
            else *name_len = 0;
        }
    }
    adapter->Release();
    return SUCCEEDED(hr);
}

int load_api(HMODULE *out_lib, NV_ENCODE_API_FUNCTION_LIST *api, char *err, size_t err_cap) {
    HMODULE lib = LoadLibraryExW(L"nvEncodeAPI64.dll", nullptr, LOAD_LIBRARY_SEARCH_SYSTEM32);
    if (!lib) {
        snprintf(err, err_cap, "load the system NVIDIA encoder driver: Windows error %lu", GetLastError());
        return INTERNAL_ERROR;
    }
    using VersionFn = NVENCSTATUS (NVENCAPI *)(uint32_t *);
    using CreateFn = NVENCSTATUS (NVENCAPI *)(NV_ENCODE_API_FUNCTION_LIST *);
    auto version = reinterpret_cast<VersionFn>(
        reinterpret_cast<void *>(GetProcAddress(lib, "NvEncodeAPIGetMaxSupportedVersion")));
    auto create = reinterpret_cast<CreateFn>(
        reinterpret_cast<void *>(GetProcAddress(lib, "NvEncodeAPICreateInstance")));
    if (!version || !create) {
        snprintf(err, err_cap, "find NVIDIA encoder entry points: Windows error %lu", GetLastError());
        FreeLibrary(lib);
        return INTERNAL_ERROR;
    }
    uint32_t supported = 0;
    NVENCSTATUS status = version(&supported);
    if (status != NV_ENC_SUCCESS) {
        snprintf(err, err_cap, "query NVIDIA encoder API: NVENC error %d", static_cast<int>(status));
        FreeLibrary(lib);
        return static_cast<int>(status);
    }
    if (supported < (NVENCAPI_MAJOR_VERSION << 4)) {
        snprintf(err, err_cap, "NVIDIA driver API %u.%u is older than required 13.0",
                 supported >> 4, supported & 15);
        FreeLibrary(lib);
        return INTERNAL_ERROR;
    }
    memset(api, 0, sizeof(*api));
    api->version = NV_ENCODE_API_FUNCTION_LIST_VER;
    status = create(api);
    if (status != NV_ENC_SUCCESS) {
        snprintf(err, err_cap, "load NVIDIA encoder API: NVENC error %d", static_cast<int>(status));
        FreeLibrary(lib);
        return static_cast<int>(status);
    }
    *out_lib = lib;
    return 0;
}

// Allocated with calloc() so every field starts zeroed without C++ runtime.
struct Encoder {
    HMODULE library;
    void *session;
    NV_ENCODE_API_FUNCTION_LIST api;
    NV_ENC_INITIALIZE_PARAMS init;
    NV_ENC_CONFIG config;
    NV_ENC_BUFFER_FORMAT input_format;
    DXGI_FORMAT texture_format;
    ID3D11Device *device;
    ID3D11DeviceContext *context;
    Slot slots[SLOTS_COUNT];
    HANDLE eos;
    bool eos_registered, submitted, flushing, flushed;
    bool counted, recording, rejected, transient, need_more;
    int last_status;
    unsigned head, count;
    char error[512];
    uint8_t headers[4096];
    uint32_t headers_size;

    int fail(const char *operation, NVENCSTATUS status) {
        const char *detail = session && api.nvEncGetLastErrorString
            ? api.nvEncGetLastErrorString(session) : "";
        snprintf(error, sizeof(error), "%s: NVENC error %d%s%s", operation,
                 static_cast<int>(status), detail && *detail ? ": " : "",
                 detail ? detail : "");
        last_status = static_cast<int>(status);
        if (is_transient_nvenc(last_status)) transient = true;
        return last_status;
    }

    int win_error(const char *operation) {
        snprintf(error, sizeof(error), "%s: Windows error %lu", operation, GetLastError());
        last_status = INTERNAL_ERROR;
        return INTERNAL_ERROR;
    }

    int unregister(Resource &res) {
        if (res.mapped) {
            NVENCSTATUS status = api.nvEncUnmapInputResource(session, res.mapped);
            if (status != NV_ENC_SUCCESS) return fail("unmap input texture", status);
            res.mapped = nullptr;
        }
        if (res.registered) {
            NVENCSTATUS status = api.nvEncUnregisterResource(session, res.registered);
            if (status != NV_ENC_SUCCESS) return fail("unregister input texture", status);
            res.registered = nullptr;
        }
        if (res.texture) res.texture->Release();
        memset(&res, 0, sizeof(res));
        return 0;
    }

    int resource(ID3D11Device *dev, Resource &input) {
        D3D11_TEXTURE2D_DESC desc = {};
        desc.Width = init.encodeWidth;
        desc.Height = init.encodeHeight;
        desc.MipLevels = desc.ArraySize = desc.SampleDesc.Count = 1;
        desc.Format = texture_format;
        desc.Usage = D3D11_USAGE_DEFAULT;
        const bool planar = texture_format == DXGI_FORMAT_NV12 || texture_format == DXGI_FORMAT_P010;
        desc.BindFlags = planar ? D3D11_BIND_SHADER_RESOURCE : D3D11_BIND_RENDER_TARGET;
        HRESULT result = dev->CreateTexture2D(&desc, nullptr, &input.texture);
        if (FAILED(result)) {
            if (is_transient_hr(result)) transient = true;
            snprintf(error, sizeof(error), "allocate NVENC GPU input: HRESULT 0x%08lx",
                     static_cast<unsigned long>(result));
            last_status = INTERNAL_ERROR;
            return INTERNAL_ERROR;
        }
        NV_ENC_REGISTER_RESOURCE reg = {};
        reg.version = NV_ENC_REGISTER_RESOURCE_VER;
        reg.resourceType = NV_ENC_INPUT_RESOURCE_TYPE_DIRECTX;
        reg.resourceToRegister = input.texture;
        reg.width = init.encodeWidth;
        reg.height = init.encodeHeight;
        reg.bufferFormat = input_format;
        reg.bufferUsage = NV_ENC_INPUT_IMAGE;
        NVENCSTATUS native = api.nvEncRegisterResource(session, &reg);
        if (native != NV_ENC_SUCCESS) return fail("register D3D11 input texture", native);
        input.registered = reg.registeredResource;
        return 0;
    }

    int copy_ready(Slot &slot) {
        if (!slot.copying) return 0;
        BOOL complete = FALSE;
        blood_dxgi_lock_context();
        HRESULT result = context->GetData(slot.copy, &complete, sizeof(complete),
                                          D3D11_ASYNC_GETDATA_DONOTFLUSH);
        blood_dxgi_unlock_context();
        if (result == S_OK && complete) {
            slot.copying = false;
            return 0;
        }
        if (FAILED(result)) {
            if (is_transient_hr(result)) transient = true;
            snprintf(error, sizeof(error), "complete NVENC GPU input copy: HRESULT 0x%08lx",
                     static_cast<unsigned long>(result));
            last_status = INTERNAL_ERROR;
            return INTERNAL_ERROR;
        }
        return AGAIN;
    }

    int wait_copy(uint32_t timeout_ms) {
        const ULONGLONG deadline = GetTickCount64() + timeout_ms;
        for (unsigned i = 0; i < SLOTS_COUNT; ++i) {
            while (slots[i].copying) {
                if (device && FAILED(device->GetDeviceRemovedReason())) {
                    (void)blood_dxgi_device_removed(device);
                    snprintf(error, sizeof(error), "D3D11 device removed during NVENC GPU input copy");
                    last_status = INTERNAL_ERROR;
                    return INTERNAL_ERROR;
                }
                int result = copy_ready(slots[i]);
                if (result != AGAIN) {
                    if (result) return result;
                    break;
                }
                if (GetTickCount64() >= deadline) {
                    snprintf(error, sizeof(error),
                             "NVENC GPU input copy did not finish within %u ms", timeout_ms);
                    last_status = INTERNAL_ERROR;
                    return INTERNAL_ERROR;
                }
                Sleep(1);
            }
        }
        return 0;
    }

    // Only called with no GPU input outstanding (or before any submission).
    // A caller with a stalled GPU must retain this object, not free its inputs.
    int release() {
        int copied = wait_copy(0);
        if (copied) return copied;
        if (session) {
            for (unsigned i = 0; i < SLOTS_COUNT; ++i) {
                int status = unregister(slots[i].input);
                if (status) return status;
            }
            for (unsigned i = 0; i < SLOTS_COUNT; ++i) {
                Slot &slot = slots[i];
                if (slot.locked) {
                    NVENCSTATUS status = api.nvEncUnlockBitstream(session, slot.buffer);
                    if (status != NV_ENC_SUCCESS) return fail("unlock output during teardown", status);
                    slot.locked = false;
                }
                if (slot.registered) {
                    NV_ENC_EVENT_PARAMS ev = {};
                    ev.version = NV_ENC_EVENT_PARAMS_VER;
                    ev.completionEvent = slot.event;
                    NVENCSTATUS status = api.nvEncUnregisterAsyncEvent(session, &ev);
                    if (status != NV_ENC_SUCCESS) return fail("unregister completion event", status);
                    slot.registered = false;
                }
                if (slot.buffer) {
                    NVENCSTATUS status = api.nvEncDestroyBitstreamBuffer(session, slot.buffer);
                    if (status != NV_ENC_SUCCESS) return fail("destroy encoded output buffer", status);
                    slot.buffer = nullptr;
                }
            }
            if (eos_registered) {
                NV_ENC_EVENT_PARAMS ev = {};
                ev.version = NV_ENC_EVENT_PARAMS_VER;
                ev.completionEvent = eos;
                NVENCSTATUS status = api.nvEncUnregisterAsyncEvent(session, &ev);
                if (status != NV_ENC_SUCCESS) return fail("unregister flush event", status);
                eos_registered = false;
            }
            NVENCSTATUS status = api.nvEncDestroyEncoder(session);
            if (status != NV_ENC_SUCCESS) return fail("destroy encoder", status);
            session = nullptr;
            if (counted) {
                InterlockedDecrement(&g_sessions);
                counted = false;
            }
        }
        for (unsigned i = 0; i < SLOTS_COUNT; ++i) {
            if (slots[i].copy) { slots[i].copy->Release(); slots[i].copy = nullptr; }
            if (slots[i].event) { CloseHandle(slots[i].event); slots[i].event = nullptr; }
        }
        if (eos) { CloseHandle(eos); eos = nullptr; }
        if (context) { context->Release(); context = nullptr; }
        if (library) { FreeLibrary(library); library = nullptr; }
        return 0;
    }

    int make_event(HANDLE *handle) {
        *handle = CreateEventW(nullptr, FALSE, FALSE, nullptr);
        if (!*handle) return win_error("create NVENC completion event");
        NV_ENC_EVENT_PARAMS params = {};
        params.version = NV_ENC_EVENT_PARAMS_VER;
        params.completionEvent = *handle;
        NVENCSTATUS status = api.nvEncRegisterAsyncEvent(session, &params);
        return status == NV_ENC_SUCCESS ? 0 : fail("register NVENC completion event", status);
    }

    int open(ID3D11Device *dev, const Settings &spec, bool *disabled_out) {
        *disabled_out = false;
        device = dev;
        input_format = NV_ENC_BUFFER_FORMAT_ARGB;
        texture_format = DXGI_FORMAT_B8G8R8A8_UNORM;
        recording = spec.qp_i != UINT32_MAX;
        if (recording && (spec.qp_i > 51 || spec.qp_p > 51 || spec.qp_b > 51)) {
            snprintf(error, sizeof(error), "video.quantizer: NVENC valid range is 0..=51");
            return INTERNAL_ERROR;
        }
        if (!recording && (spec.bitrate == 0 || (spec.max_bitrate && spec.max_bitrate < spec.bitrate))) {
            snprintf(error, sizeof(error), "video.bitrate_kbps: must be positive with max >= target");
            return INTERNAL_ERROR;
        }
        const uint32_t expected_in_depth =
            (spec.input_format == FMT_RGBA10 || spec.input_format == FMT_P010) ? 10u : 8u;
        if (spec.width == 0 || spec.height == 0 || ((spec.width | spec.height) & 1u) != 0 ||
            spec.num == 0 || spec.den == 0 || spec.keyframe_interval == 0 ||
            spec.codec > 1 || (spec.output_depth != 8 && spec.output_depth != 10) ||
            (spec.input_depth != 8 && spec.input_depth != 10) ||
            spec.input_format > FMT_P010 ||
            spec.input_depth != expected_in_depth ||
            spec.input_depth > spec.output_depth ||
            (spec.codec == 0 && spec.output_depth != 8) ||
            spec.profile > 1 || (spec.profile != 0 && spec.codec != 0) ||
            spec.preset < 1 || spec.preset > 7) {
            snprintf(error, sizeof(error), "unsupported codec/input format/bit-depth/preset combination");
            return INTERNAL_ERROR;
        }
        const GUID codec = spec.codec == 0 ? NV_ENC_CODEC_H264_GUID : NV_ENC_CODEC_HEVC_GUID;
        if (spec.input_format == FMT_RGBA10) {
            input_format = NV_ENC_BUFFER_FORMAT_ABGR10;
            texture_format = DXGI_FORMAT_R10G10B10A2_UNORM;
        } else if (spec.input_format == FMT_NV12) {
            input_format = NV_ENC_BUFFER_FORMAT_NV12;
            texture_format = DXGI_FORMAT_NV12;
        } else if (spec.input_format == FMT_P010) {
            input_format = NV_ENC_BUFFER_FORMAT_YUV420_10BIT;
            texture_format = DXGI_FORMAT_P010;
        }
        if ((texture_format == DXGI_FORMAT_NV12 || texture_format == DXGI_FORMAT_P010) &&
            !blood_dxgi_native_format(static_cast<uint32_t>(texture_format))) {
            snprintf(error, sizeof(error), "D3D11 adapter does not expose native planar %s textures",
                     texture_format == DXGI_FORMAT_P010 ? "P010" : "NV12");
            *disabled_out = true;
            return INTERNAL_ERROR;
        }
        int load_rc = load_api(&library, &api, error, sizeof(error));
        if (load_rc != 0) {
            last_status = load_rc;
            *disabled_out = true;
            return load_rc;
        }
        dev->GetImmediateContext(&context);
        enable_multithread(context);
        NV_ENC_OPEN_ENCODE_SESSION_EX_PARAMS open_params = {};
        open_params.version = NV_ENC_OPEN_ENCODE_SESSION_EX_PARAMS_VER;
        open_params.deviceType = NV_ENC_DEVICE_TYPE_DIRECTX;
        open_params.device = dev;
        open_params.apiVersion = NVENCAPI_VERSION;
        NVENCSTATUS status = api.nvEncOpenEncodeSessionEx(&open_params, &session);
        if (status != NV_ENC_SUCCESS) {
            if (status == NV_ENC_ERR_NO_ENCODE_DEVICE || status == NV_ENC_ERR_UNSUPPORTED_DEVICE)
                *disabled_out = true;
            return fail("open NVIDIA encoder session (check driver session capacity and GPU memory)", status);
        }
        InterlockedIncrement(&g_sessions);
        counted = true;
        NV_ENC_CAPS_PARAM cap = {};
        cap.version = NV_ENC_CAPS_PARAM_VER;
        cap.capsToQuery = NV_ENC_CAPS_ASYNC_ENCODE_SUPPORT;
        int asynchronous = 0;
        status = api.nvEncGetEncodeCaps(session, codec, &cap, &asynchronous);
        if (status != NV_ENC_SUCCESS) return fail("query codec asynchronous support", status);
        if (!asynchronous) {
            snprintf(error, sizeof(error),
                     "NVIDIA asynchronous encoding is unavailable (requires a WDDM driver)");
            *disabled_out = true;
            return INTERNAL_ERROR;
        }
        if (spec.output_depth == 10) {
            cap.capsToQuery = NV_ENC_CAPS_SUPPORT_10BIT_ENCODE;
            int ten_bit = 0;
            status = api.nvEncGetEncodeCaps(session, codec, &cap, &ten_bit);
            if (status != NV_ENC_SUCCESS) return fail("query ten-bit encode support", status);
            if (!ten_bit) {
                snprintf(error, sizeof(error), "HEVC Main10 is not supported by this GPU");
                *disabled_out = true;
                return INTERNAL_ERROR;
            }
        }
        NV_ENC_BUFFER_FORMAT formats[64] = {};
        uint32_t format_count = 0;
        status = api.nvEncGetInputFormatCount(session, codec, &format_count);
        if (status != NV_ENC_SUCCESS) return fail("query codec input format count", status);
        if (format_count > 64) {
            snprintf(error, sizeof(error), "NVENC returned too many input formats");
            return INTERNAL_ERROR;
        }
        status = api.nvEncGetInputFormats(session, codec, formats, 64, &format_count);
        if (status != NV_ENC_SUCCESS) return fail("query codec input formats", status);
        bool found = false;
        for (uint32_t i = 0; i < format_count; ++i) {
            if (formats[i] == input_format) { found = true; break; }
        }
        if (!found) {
            snprintf(error, sizeof(error), "requested input format is not supported for this codec");
            *disabled_out = true;
            return INTERNAL_ERROR;
        }
        const GUID presets[7] = {
            NV_ENC_PRESET_P1_GUID, NV_ENC_PRESET_P2_GUID, NV_ENC_PRESET_P3_GUID,
            NV_ENC_PRESET_P4_GUID, NV_ENC_PRESET_P5_GUID, NV_ENC_PRESET_P6_GUID,
            NV_ENC_PRESET_P7_GUID
        };
        const GUID &preset_guid = presets[spec.preset - 1];
        NV_ENC_PRESET_CONFIG preset = {};
        preset.version = NV_ENC_PRESET_CONFIG_VER;
        preset.presetCfg.version = NV_ENC_CONFIG_VER;
        status = api.nvEncGetEncodePresetConfigEx(session, codec, preset_guid,
                                                  NV_ENC_TUNING_INFO_LOW_LATENCY, &preset);
        if (status != NV_ENC_SUCCESS) return fail("query low-latency preset", status);
        config = preset.presetCfg;
        const bool baseline = spec.profile == 1;
        config.profileGUID = spec.codec == 0
            ? (baseline ? NV_ENC_H264_PROFILE_BASELINE_GUID : NV_ENC_H264_PROFILE_HIGH_GUID)
            : (spec.output_depth == 10 ? NV_ENC_HEVC_PROFILE_MAIN10_GUID : NV_ENC_HEVC_PROFILE_MAIN_GUID);
        config.gopLength = spec.keyframe_interval;
        config.frameIntervalP = 1;
        config.frameFieldMode = NV_ENC_PARAMS_FRAME_FIELD_MODE_FRAME;
        NV_ENC_RC_PARAMS &rc = config.rcParams;
        if (recording) {
            // CONSTQP is zero, not a testable bit in SUPPORTED_RATECONTROL_MODES.
            // InitializeEncoder validates this mode together with spatial AQ8;
            // never silently disable AQ or fall back to bitrate control.
            rc.rateControlMode = NV_ENC_PARAMS_RC_CONSTQP;
            rc.constQP.qpIntra = spec.qp_i;
            rc.constQP.qpInterP = spec.qp_p;
            rc.constQP.qpInterB = spec.qp_b;
            rc.averageBitRate = rc.maxBitRate = rc.vbvBufferSize = rc.vbvInitialDelay = 0;
            rc.targetQuality = rc.targetQualityLSB = 0;
            rc.enableMinQP = rc.enableMaxQP = rc.enableInitialRCQP = 0;
        } else {
            const uint32_t peak = spec.max_bitrate ? spec.max_bitrate : spec.bitrate;
            rc.rateControlMode = spec.constant_bitrate ? NV_ENC_PARAMS_RC_CBR : NV_ENC_PARAMS_RC_VBR;
            rc.averageBitRate = spec.bitrate;
            rc.maxBitRate = peak;
            rc.vbvBufferSize = peak;
        }
        rc.enableLookahead = 0;
        rc.lookaheadDepth = 0;
        rc.enableAQ = 1;
        rc.aqStrength = 8;
        rc.enableTemporalAQ = 0;
        rc.zeroReorderDelay = 1;
        rc.multiPass = NV_ENC_MULTI_PASS_DISABLED;
        NV_ENC_CONFIG_H264_VUI_PARAMETERS *colour = nullptr;
        if (spec.codec == 0) {
            NV_ENC_CONFIG_H264 &h264 = config.encodeCodecConfig.h264Config;
            h264.idrPeriod = spec.keyframe_interval;
            h264.repeatSPSPPS = 1;
            h264.outputAUD = 1;
            h264.enableFillerDataInsertion = !recording && spec.constant_bitrate != 0;
            h264.chromaFormatIDC = 1;
            h264.inputBitDepth = h264.outputBitDepth = NV_ENC_BIT_DEPTH_8;
            if (baseline) {
                // Constrained Baseline: CAVLC, 4x4 transform only, no slice groups.
                // Blood verifies the emitted SPS (66 + constraint_set1) and PPS (CAVLC).
                h264.entropyCodingMode = NV_ENC_H264_ENTROPY_CODING_MODE_CAVLC;
                h264.adaptiveTransformMode = NV_ENC_H264_ADAPTIVE_TRANSFORM_DISABLE;
                h264.fmoMode = NV_ENC_H264_FMO_DISABLE;
            }
            colour = &h264.h264VUIParameters;
        } else {
            NV_ENC_CONFIG_HEVC &hevc = config.encodeCodecConfig.hevcConfig;
            hevc.idrPeriod = spec.keyframe_interval;
            hevc.repeatSPSPPS = 1;
            hevc.outputAUD = 1;
            hevc.enableFillerDataInsertion = !recording && spec.constant_bitrate != 0;
            hevc.chromaFormatIDC = 1;
            hevc.inputBitDepth = spec.input_depth == 10 ? NV_ENC_BIT_DEPTH_10 : NV_ENC_BIT_DEPTH_8;
            hevc.outputBitDepth = spec.output_depth == 10 ? NV_ENC_BIT_DEPTH_10 : NV_ENC_BIT_DEPTH_8;
            colour = &hevc.hevcVUIParameters;
        }
        colour->videoSignalTypePresentFlag = colour->colourDescriptionPresentFlag = 1;
        colour->videoFormat = NV_ENC_VUI_VIDEO_FORMAT_UNSPECIFIED;
        colour->videoFullRangeFlag = 0;
        colour->colourPrimaries = NV_ENC_VUI_COLOR_PRIMARIES_BT709;
        colour->transferCharacteristics = NV_ENC_VUI_TRANSFER_CHARACTERISTIC_BT709;
        colour->colourMatrix = NV_ENC_VUI_MATRIX_COEFFS_BT709;
        init.version = NV_ENC_INITIALIZE_PARAMS_VER;
        init.encodeGUID = codec;
        init.presetGUID = preset_guid;
        init.tuningInfo = NV_ENC_TUNING_INFO_LOW_LATENCY;
        init.encodeWidth = init.darWidth = spec.width;
        init.encodeHeight = init.darHeight = spec.height;
        init.frameRateNum = spec.num;
        init.frameRateDen = spec.den;
        init.enableEncodeAsync = init.enablePTD = 1;
        init.encodeConfig = &config;
        status = api.nvEncInitializeEncoder(session, &init);
        if (status != NV_ENC_SUCCESS) {
            return fail(recording ? "initialize constant-QP video encoder with spatial AQ8"
                                  : "initialize video encoder", status);
        }
        int result = make_event(&eos);
        if (result) return result;
        eos_registered = true;
        for (unsigned i = 0; i < SLOTS_COUNT; ++i) {
            Slot &slot = slots[i];
            result = resource(dev, slot.input);
            if (result) return result;
            D3D11_QUERY_DESC query = { D3D11_QUERY_EVENT, 0 };
            HRESULT created = dev->CreateQuery(&query, &slot.copy);
            if (FAILED(created)) {
                if (is_transient_hr(created)) transient = true;
                snprintf(error, sizeof(error), "create NVENC GPU copy query: HRESULT 0x%08lx",
                         static_cast<unsigned long>(created));
                last_status = INTERNAL_ERROR;
                return INTERNAL_ERROR;
            }
            NV_ENC_CREATE_BITSTREAM_BUFFER output = {};
            output.version = NV_ENC_CREATE_BITSTREAM_BUFFER_VER;
            status = api.nvEncCreateBitstreamBuffer(session, &output);
            if (status != NV_ENC_SUCCESS) return fail("allocate encoded output", status);
            slot.buffer = output.bitstreamBuffer;
            result = make_event(&slot.event);
            if (result) return result;
            slot.registered = true;
        }
        NV_ENC_SEQUENCE_PARAM_PAYLOAD sequence = {};
        sequence.version = NV_ENC_SEQUENCE_PARAM_PAYLOAD_VER;
        sequence.spsppsBuffer = headers;
        sequence.inBufferSize = sizeof(headers);
        sequence.outSPSPPSPayloadSize = &headers_size;
        status = api.nvEncGetSequenceParams(session, &sequence);
        if (status != NV_ENC_SUCCESS) return fail("read decoder configuration", status);
        if (headers_size == 0 || headers_size > sizeof(headers)) {
            snprintf(error, sizeof(error), "NVENC returned invalid decoder configuration size %u",
                     headers_size);
            last_status = INTERNAL_ERROR;
            return INTERNAL_ERROR;
        }
        return 0;
    }

    int submit(ID3D11Texture2D *texture, uint64_t stamp, bool keyframe) {
        rejected = false;
        if (count == SLOTS_COUNT) {
            rejected = true;
            return AGAIN;
        }
        Slot &slot = slots[(head + count) % SLOTS_COUNT];
        Resource &input = slot.input;
        if (input.mapped || slot.copying) {
            snprintf(error, sizeof(error), "NVENC input slot is still mapped or copying");
            last_status = INTERNAL_ERROR;
            return INTERNAL_ERROR;
        }
        rejected = true;
        D3D11_TEXTURE2D_DESC desc = {};
        texture->GetDesc(&desc);
        if (desc.Width != init.encodeWidth || desc.Height != init.encodeHeight ||
            desc.Format != texture_format || desc.ArraySize != 1 ||
            desc.MipLevels != 1 || desc.SampleDesc.Count != 1) {
            snprintf(error, sizeof(error), "input texture shape/format changed");
            last_status = INTERNAL_ERROR;
            return INTERNAL_ERROR;
        }
        // Copy on GPU into this encoder's private slot; never map a shared
        // source frame in place. Serialize immediate-context access.
        blood_dxgi_lock_context();
        context->CopyResource(input.texture, texture);
        context->End(slot.copy);
        slot.copying = true;
        context->Flush();
        blood_dxgi_unlock_context();

        NV_ENC_MAP_INPUT_RESOURCE map = {};
        map.version = NV_ENC_MAP_INPUT_RESOURCE_VER;
        map.registeredResource = input.registered;
        NVENCSTATUS status = api.nvEncMapInputResource(session, &map);
        if (status != NV_ENC_SUCCESS) return fail("map D3D11 input texture", status);
        input.mapped = map.mappedResource;

        NV_ENC_PIC_PARAMS picture = {};
        picture.version = NV_ENC_PIC_PARAMS_VER;
        picture.inputWidth = init.encodeWidth;
        picture.inputHeight = init.encodeHeight;
        picture.inputTimeStamp = stamp;
        picture.inputDuration = (1000000000ULL * static_cast<uint64_t>(init.frameRateDen)) /
                                static_cast<uint64_t>(init.frameRateNum);
        picture.inputBuffer = input.mapped;
        picture.bufferFmt = input_format;
        picture.pictureStruct = NV_ENC_PIC_STRUCT_FRAME;
        picture.outputBitstream = slot.buffer;
        picture.completionEvent = slot.event;
        if (keyframe || !submitted)
            picture.encodePicFlags = NV_ENC_PIC_FLAG_FORCEIDR | NV_ENC_PIC_FLAG_OUTPUT_SPSPPS;
        rejected = false;
        status = api.nvEncEncodePicture(session, &picture);
        if (status != NV_ENC_SUCCESS && status != NV_ENC_ERR_NEED_MORE_INPUT) {
            NVENCSTATUS unmapped = api.nvEncUnmapInputResource(session, input.mapped);
            if (unmapped != NV_ENC_SUCCESS) return fail("unmap refused input", unmapped);
            input.mapped = nullptr;
            rejected = status == NV_ENC_ERR_ENCODER_BUSY;
            return status == NV_ENC_ERR_ENCODER_BUSY ? AGAIN : fail("submit video frame", status);
        }
        if (status == NV_ENC_ERR_NEED_MORE_INPUT) need_more = true;
        slot.completed = false;
        ++count;
        submitted = true;
        return 0;
    }

    HANDLE wait_event(uint32_t *kind) {
        *kind = 0;
        if (count) {
            Slot &slot = slots[head];
            if (slot.completed) return nullptr;
            *kind = 1;
            return slot.event;
        }
        if (flushing && !flushed) {
            *kind = 2;
            return eos;
        }
        return nullptr;
    }

    int event_ready(uint32_t kind) {
        if (kind == 1 && count) {
            slots[head].completed = true;
            return 0;
        }
        if (kind == 2 && !count && flushing) {
            flushed = true;
            return 0;
        }
        snprintf(error, sizeof(error), "unexpected NVENC completion event");
        last_status = INTERNAL_ERROR;
        return INTERNAL_ERROR;
    }

    int lock_head(RawPacket *packet) {
        if (!count) return AGAIN;
        Slot &slot = slots[head];
        if (!slot.completed) return AGAIN;
        int copied = copy_ready(slot);
        if (copied) return copied;
        NV_ENC_LOCK_BITSTREAM output = {};
        output.version = NV_ENC_LOCK_BITSTREAM_VER;
        output.outputBitstream = slot.buffer;
        output.doNotWait = 1;
        NVENCSTATUS status = api.nvEncLockBitstream(session, &output);
        if (status == NV_ENC_ERR_LOCK_BUSY) return AGAIN;
        if (status != NV_ENC_SUCCESS) return fail("lock encoded output", status);
        slot.locked = true;
        packet->data = static_cast<const uint8_t *>(output.bitstreamBufferPtr);
        packet->size = output.bitstreamSizeInBytes;
        packet->pts = output.outputTimeStamp;
        packet->keyframe = output.pictureType == NV_ENC_PIC_TYPE_IDR ? 1u : 0u;
        return 0;
    }

    // Unlock without advancing when the host packet pool failed to allocate.
    int unlock_only() {
        Slot &slot = slots[head];
        if (!slot.locked) return 0;
        NVENCSTATUS status = api.nvEncUnlockBitstream(session, slot.buffer);
        if (status != NV_ENC_SUCCESS) return fail("unlock encoded output", status);
        slot.locked = false;
        return 0;
    }

    int unlock_head() {
        Slot &slot = slots[head];
        NVENCSTATUS status = api.nvEncUnlockBitstream(session, slot.buffer);
        if (status != NV_ENC_SUCCESS) return fail("unlock encoded output", status);
        slot.locked = false;
        Resource &input = slot.input;
        status = api.nvEncUnmapInputResource(session, input.mapped);
        if (status != NV_ENC_SUCCESS) return fail("unmap completed input", status);
        input.mapped = nullptr;
        head = (head + 1) % SLOTS_COUNT;
        --count;
        return 0;
    }

    int send_eos() {
        if (flushing) return 0;
        NV_ENC_PIC_PARAMS picture = {};
        picture.version = NV_ENC_PIC_PARAMS_VER;
        picture.encodePicFlags = NV_ENC_PIC_FLAG_EOS;
        picture.completionEvent = eos;
        NVENCSTATUS status = api.nvEncEncodePicture(session, &picture);
        if (status == NV_ENC_ERR_ENCODER_BUSY) return AGAIN;
        if (status != NV_ENC_SUCCESS) return fail("flush video encoder", status);
        flushing = true;
        return 0;
    }

    int set_bitrate(uint32_t bitrate) {
        if (recording) {
            snprintf(error, sizeof(error), "recording settings cannot change; open a new encoder");
            return INTERNAL_ERROR;
        }
        NV_ENC_CONFIG next = config;
        next.rcParams.averageBitRate = bitrate;
        next.rcParams.maxBitRate = bitrate;
        next.rcParams.vbvBufferSize = bitrate;
        NV_ENC_RECONFIGURE_PARAMS change = {};
        change.version = NV_ENC_RECONFIGURE_PARAMS_VER;
        change.reInitEncodeParams = init;
        change.reInitEncodeParams.encodeConfig = &next;
        NVENCSTATUS status = api.nvEncReconfigureEncoder(session, &change);
        if (status != NV_ENC_SUCCESS) return fail("change encoder rate", status);
        config = next;
        return 0;
    }

    bool has_outstanding_work() const {
        if (count || need_more || flushing) return true;
        for (unsigned i = 0; i < SLOTS_COUNT; ++i) {
            if (slots[i].copying || slots[i].input.mapped || slots[i].locked) return true;
        }
        return false;
    }

    int close(bool device_removed = false) {
        // On a natively removed D3D11 device, EOS can never complete. With no
        // B-frames, no lookahead and zeroReorderDelay=1, a session with zero
        // outstanding work has already completed, unlocked and unmapped every
        // frame; attempt release() and still quarantine if any NVENC call fails.
        if (count || (submitted && !flushed && !(device_removed && !has_outstanding_work()))) {
            snprintf(error, sizeof(error),
                     "encoder still owns GPU inputs or has not completed its flush");
            return INTERNAL_ERROR;
        }
        return release();
    }
};

struct Stamp {
    int64_t pts, duration;
    uint64_t epoch;
    uint64_t surface;
    uint64_t seq;
    uint32_t track;
};

struct Packet {
    uint32_t gen;
    uint8_t *data;
    Output out;
    bool leased;
};

struct Session {
    Settings cfg;
    Encoder *enc;
    bool pinned, started, header_sent, force, fault, eos_sent, aborted;
    int32_t status;
    uint64_t epoch, serial;
    Stamp inflight[SLOTS_COUNT];
    unsigned in_head, in_count;
    Packet *queue[DEPTH];
    unsigned q_head, q_count;
    uint64_t done[DEPTH];
    unsigned d_head, d_count;
};

SRWLOCK g_guard = SRWLOCK_INIT;
SRWLOCK g_pkt_guard = SRWLOCK_INIT;
Session *g_table[MAX_SESSIONS];
uint32_t g_gens[MAX_SESSIONS];
Packet g_packets[PACKETS];
unsigned g_pkt_used = 0;

uint64_t make_token(uint16_t bank, unsigned slot, uint32_t gen) {
    return (static_cast<uint64_t>(bank) << 48) |
           (static_cast<uint64_t>(slot & 0xffffu) << 32) |
           static_cast<uint64_t>(gen);
}

Session *lookup(uint64_t id) {
    unsigned i = static_cast<unsigned>(id & 0xffffffffu);
    uint32_t gen = static_cast<uint32_t>(id >> 32);
    if (i >= MAX_SESSIONS || !gen || g_gens[i] != gen) return nullptr;
    return g_table[i];
}

Packet *lease_locked(uint64_t bits) {
    unsigned i = static_cast<unsigned>((bits >> 32) & 0xffffu);
    if (i >= PACKETS || !g_packets[i].leased || bits != g_packets[i].out.token) return nullptr;
    return &g_packets[i];
}

void discard_packet(Packet *p) {
    AcquireSRWLockExclusive(&g_pkt_guard);
    if (p->data) {
        free(p->data);
        p->data = nullptr;
        --g_pkt_used;
    }
    p->leased = false;
    ReleaseSRWLockExclusive(&g_pkt_guard);
}

bool has_free_packets(unsigned needed) {
    AcquireSRWLockShared(&g_pkt_guard);
    bool ok = g_pkt_used + needed <= PACKETS;
    ReleaseSRWLockShared(&g_pkt_guard);
    return ok;
}

Packet *alloc_packet(const uint8_t *ptr, size_t n, const Stamp &m, uint32_t kind,
                     uint32_t codec_id, uint32_t bit_depth) {
    if (!ptr || !n || n > MAX_BYTES) return nullptr;
    uint8_t *copy = static_cast<uint8_t *>(malloc(n));
    if (!copy) return nullptr;
    memcpy(copy, ptr, n);
    AcquireSRWLockExclusive(&g_pkt_guard);
    Packet *chosen = nullptr;
    for (unsigned i = 0; i < PACKETS; ++i) {
        Packet *p = &g_packets[i];
        if (p->data || p->gen == UINT32_MAX) continue;
        p->data = copy;
        p->leased = false;
        p->out.token = make_token(NV_BANK, i, ++p->gen);
        p->out.length = n;
        p->out.pts = m.pts;
        p->out.dts = m.pts;
        p->out.duration = kind == 3 ? 0 : m.duration;
        p->out.epoch = m.epoch;
        p->out.kind = kind;
        p->out.track = m.track;
        p->out.codec = codec_id;
        p->out.bit_depth = bit_depth;
        ++g_pkt_used;
        chosen = p;
        break;
    }
    ReleaseSRWLockExclusive(&g_pkt_guard);
    if (!chosen) free(copy);
    return chosen;
}

void clear_queue(Session *s) {
    while (s->q_count) {
        Packet *p = s->queue[s->q_head];
        s->q_head = (s->q_head + 1) % DEPTH;
        --s->q_count;
        discard_packet(p);
    }
}

void push_done(Session *s, uint64_t surface) {
    if (s->d_count < DEPTH) {
        s->done[(s->d_head + s->d_count) % DEPTH] = surface;
        ++s->d_count;
    }
}

void mark_fault(Session *s, int code) {
    s->fault = true;
    if (code != 0) s->status = code;
    else if (s->enc && s->enc->last_status != 0) s->status = s->enc->last_status;
    else s->status = INTERNAL_ERROR;
}

// Harvest completed async NVENC pictures in submission order.
// When `discard` is true (privacy cut or teardown), encoded bytes are dropped
// while completed source surface tokens are still returned.
int pump(Session *s, uint32_t wait_ms, bool discard) {
    if (s->fault) return RC_FAULT;
    if (!s->enc) return RC_OK;
    const ULONGLONG deadline = GetTickCount64() + wait_ms;
    bool first = true;
    while (s->enc->count > 0) {
        if (!discard) {
            const unsigned need = s->header_sent ? 1u : 2u;
            if (s->q_count + need > DEPTH || s->d_count >= DEPTH || !has_free_packets(need)) {
                return RC_BUSY;
            }
        }
        uint32_t kind = 0;
        HANDLE ev = s->enc->wait_event(&kind);
        if (ev) {
            if (s->enc->device && FAILED(s->enc->device->GetDeviceRemovedReason())) {
                (void)blood_dxgi_device_removed(s->enc->device);
                mark_fault(s, INTERNAL_ERROR);
                return RC_FAULT;
            }
            DWORD timeout = 0;
            if (first && wait_ms > 0) {
                ULONGLONG now = GetTickCount64();
                timeout = now < deadline ? static_cast<DWORD>(deadline - now) : 0;
                if (timeout > 20) timeout = 20;
            }
            DWORD wr = WaitForSingleObject(ev, timeout);
            if (wr == WAIT_TIMEOUT) {
                if (s->enc->device && FAILED(s->enc->device->GetDeviceRemovedReason())) {
                    (void)blood_dxgi_device_removed(s->enc->device);
                    mark_fault(s, INTERNAL_ERROR);
                    return RC_FAULT;
                }
                if (first && wait_ms > 0 && GetTickCount64() < deadline) continue;
                return RC_OK;
            }
            if (wr != WAIT_OBJECT_0) {
                mark_fault(s, INTERNAL_ERROR);
                return RC_FAULT;
            }
            int er = s->enc->event_ready(kind);
            if (er != 0) { mark_fault(s, er); return RC_FAULT; }
        }
        RawPacket raw = {};
        int lr = s->enc->lock_head(&raw);
        if (lr == AGAIN) {
            if (first && wait_ms > 0 && GetTickCount64() < deadline) {
                Sleep(1);
                continue;
            }
            return RC_OK;
        }
        if (lr != 0) { mark_fault(s, lr); return RC_FAULT; }
        if (s->in_count == 0) {
            s->enc->unlock_only();
            mark_fault(s, INTERNAL_ERROR);
            return RC_FAULT;
        }
        Stamp m = s->inflight[s->in_head];
        if (!discard) {
            if (!raw.data || raw.size == 0 || raw.size > MAX_BYTES ||
                raw.pts != m.seq || (!s->header_sent && !raw.keyframe) ||
                (!s->header_sent && (s->enc->headers_size == 0 ||
                                     s->enc->headers_size > sizeof(s->enc->headers)))) {
                s->enc->unlock_only();
                mark_fault(s, INTERNAL_ERROR);
                return RC_FAULT;
            }
            const uint32_t codec_id = s->cfg.codec == 0 ? 1u : 2u;
            Packet *cfg_pkt = nullptr;
            if (!s->header_sent) {
                cfg_pkt = alloc_packet(s->enc->headers, s->enc->headers_size, m, 3u,
                                       codec_id, s->cfg.output_depth);
                if (!cfg_pkt) {
                    int ur = s->enc->unlock_only();
                    if (ur != 0) { mark_fault(s, ur); return RC_FAULT; }
                    return RC_BUSY;
                }
            }
            Packet *pic_pkt = alloc_packet(raw.data, raw.size, m, raw.keyframe ? 0u : 1u,
                                           codec_id, s->cfg.output_depth);
            if (!pic_pkt) {
                if (cfg_pkt) discard_packet(cfg_pkt);
                int ur = s->enc->unlock_only();
                if (ur != 0) { mark_fault(s, ur); return RC_FAULT; }
                return RC_BUSY;
            }
            if (cfg_pkt) {
                s->queue[(s->q_head + s->q_count++) % DEPTH] = cfg_pkt;
                s->header_sent = true;
            }
            s->queue[(s->q_head + s->q_count++) % DEPTH] = pic_pkt;
        }
        int ur = s->enc->unlock_head();
        if (ur != 0) { mark_fault(s, ur); return RC_FAULT; }
        s->in_head = (s->in_head + 1) % SLOTS_COUNT;
        --s->in_count;
        push_done(s, m.surface);
        first = false;
    }
    return RC_OK;
}

int drain_inflight(Session *s, uint32_t timeout_ms, bool discard) {
    const ULONGLONG deadline = GetTickCount64() + timeout_ms;
    while (s->enc && s->enc->count > 0) {
        ULONGLONG now = GetTickCount64();
        if (now >= deadline) { mark_fault(s, INTERNAL_ERROR); return RC_FAULT; }
        uint32_t rem = static_cast<uint32_t>(deadline - now);
        int rc = pump(s, rem, discard);
        if (rc != RC_OK) return rc;
    }
    if (s->enc) {
        ULONGLONG now = GetTickCount64();
        uint32_t rem = now < deadline ? static_cast<uint32_t>(deadline - now) : 0;
        int cr = s->enc->wait_copy(rem);
        if (cr != 0) { mark_fault(s, cr); return RC_FAULT; }
    }
    return RC_OK;
}

bool finish_eos(Encoder *enc, uint32_t timeout_ms) {
    if (!enc->submitted || enc->flushed) return true;
    const ULONGLONG deadline = GetTickCount64() + timeout_ms;
    while (!enc->flushing) {
        if (enc->device && FAILED(enc->device->GetDeviceRemovedReason())) {
            (void)blood_dxgi_device_removed(enc->device);
            return false;
        }
        int rc = enc->send_eos();
        if (rc == 0) break;
        if (rc != AGAIN || GetTickCount64() >= deadline) return false;
        Sleep(BUSY_RETRY_MS);
    }
    while (!enc->flushed) {
        if (enc->device && FAILED(enc->device->GetDeviceRemovedReason())) {
            (void)blood_dxgi_device_removed(enc->device);
            return false;
        }
        uint32_t kind = 0;
        HANDLE ev = enc->wait_event(&kind);
        if (!ev || kind != 2) return false;
        ULONGLONG now = GetTickCount64();
        DWORD rem = now < deadline ? static_cast<DWORD>(deadline - now) : 0;
        DWORD slice = rem > 20 ? 20 : rem;
        DWORD wr = WaitForSingleObject(ev, slice);
        if (wr == WAIT_TIMEOUT && GetTickCount64() < deadline) continue;
        if (wr != WAIT_OBJECT_0) return false;
        if (enc->event_ready(2) != 0) return false;
    }
    return true;
}

uint32_t remaining_ms(ULONGLONG deadline) {
    ULONGLONG now = GetTickCount64();
    return now < deadline ? static_cast<uint32_t>(deadline - now) : 0u;
}

// Closes or quarantines `s->enc` under one shared FINISH_WAIT_MS deadline.
// Returns true when cleanly destroyed.
bool teardown_encoder(Session *s) {
    if (!s->enc) return true;
    Encoder *enc = s->enc;
    const bool native_removed = enc->device && FAILED(enc->device->GetDeviceRemovedReason());
    if (native_removed) (void)blood_dxgi_device_removed(enc->device);
    const bool dxgi_removed = native_removed || blood_dxgi_removed_reason() != 0;
    if (!native_removed && !s->fault) {
        // Aborted or logically removed sessions get a short bounded drain so
        // responsive sessions release their NVENC slot instead of quarantining.
        // A natively removed D3D11 device is never waited on.
        const uint32_t budget = (s->aborted || dxgi_removed) ? ABORT_WAIT_MS : FINISH_WAIT_MS;
        const ULONGLONG deadline = GetTickCount64() + budget;
        if (enc->need_more && enc->count > 0) {
            // Send EOS first if the driver ever requested more input.
            while (!enc->flushing && GetTickCount64() < deadline) {
                int rc = enc->send_eos();
                if (rc == 0 || rc != AGAIN) break;
                Sleep(BUSY_RETRY_MS);
            }
        }
        drain_inflight(s, remaining_ms(deadline), true);
        if (!s->fault && enc->count == 0) finish_eos(enc, remaining_ms(deadline));
    } else if (!native_removed && s->aborted && enc->count == 0 && enc->device) {
        const ULONGLONG deadline = GetTickCount64() + ABORT_WAIT_MS;
        if (enc->wait_copy(remaining_ms(deadline)) == 0) {
            finish_eos(enc, remaining_ms(deadline));
        }
    }
    if (enc->close(native_removed) == 0) {
        free(enc);
        s->enc = nullptr;
        return true;
    }
    // Quarantine: keep `enc`, its `g_sessions` count, and the caller's DXGI
    // device pin alive so the GPU never reads freed resources.
    s->enc = nullptr;
    return false;
}

void write_err(uint8_t *dst, size_t cap, const char *msg) {
    if (!dst || cap == 0) return;
    size_t n = msg ? strlen(msg) : 0;
    if (n >= cap) n = cap - 1;
    if (n > 0) memcpy(dst, msg, n);
    dst[n] = 0;
}

bool set_rate_is_fatal(int status, bool device_removed) {
    return device_removed ||
           (status != NV_ENC_ERR_INVALID_PARAM &&
            status != NV_ENC_ERR_UNSUPPORTED_PARAM &&
            status != NV_ENC_ERR_ENCODER_BUSY);
}

bool codec_has_format(const NV_ENCODE_API_FUNCTION_LIST &api, void *session,
                      const GUID &codec, NV_ENC_BUFFER_FORMAT want) {
    uint32_t count = 0;
    if (api.nvEncGetInputFormatCount(session, codec, &count) != NV_ENC_SUCCESS || count > 64)
        return false;
    NV_ENC_BUFFER_FORMAT fmts[64] = {};
    if (api.nvEncGetInputFormats(session, codec, fmts, 64, &count) != NV_ENC_SUCCESS)
        return false;
    for (uint32_t i = 0; i < count; ++i) {
        if (fmts[i] == want) return true;
    }
    return false;
}

} // namespace

extern "C" {

bool blood_nvencwin_has_driver(void) {
    return has_nvenc_dll();
}

uint32_t blood_nvencwin_sessions(void) {
    LONG v = InterlockedCompareExchange(&g_sessions, 0, 0);
    return v > 0 ? static_cast<uint32_t>(v) : 0u;
}

int32_t blood_nvencwin_adapter(AdapterInfo *out, uint8_t *name, size_t name_cap, uint32_t *name_len) {
    if (!out) return RC_BAD;
    memset(out, 0, sizeof(*out));
    if (name_len) *name_len = 0;
    if (!has_nvenc_dll()) return RC_DISABLED;
    out->has_dll = 1;
    ID3D11Device *dev = nullptr;
    ID3D11DeviceContext *ctx = nullptr;
    if (blood_dxgi_acquire(0, &dev, &ctx) != 0) return RC_DISABLED;
    bool ok = query_adapter(dev, out, name, name_cap, name_len);
    blood_dxgi_release();
    return ok ? RC_OK : RC_FAULT;
}

// Bitmask: 1=H.264(NV12), 2=HEVC(NV12), 4=HEVC Main10(P010), 8=dyn bitrate, 16=BGRA8.
// Also fills optional adapter identity/name inside the same D3D11 pin so callers
// create at most one device on the initial idle probe.
uint32_t blood_nvencwin_probe(AdapterInfo *out_info, uint8_t *name, size_t name_cap,
                              uint32_t *name_len, uint32_t *max_w, uint32_t *max_h,
                              uint32_t *transient) {
    if (out_info) memset(out_info, 0, sizeof(*out_info));
    if (name_len) *name_len = 0;
    if (max_w) *max_w = 0;
    if (max_h) *max_h = 0;
    if (transient) *transient = 0;
    if (!has_nvenc_dll()) return 0;
    if (out_info) out_info->has_dll = 1;

    ID3D11Device *dev = nullptr;
    ID3D11DeviceContext *ctx = nullptr;
    if (blood_dxgi_acquire(0, &dev, &ctx) != 0) {
        if (transient) *transient = 1;
        return 0;
    }
    AdapterInfo info = {};
    info.has_dll = 1;
    bool got_info = query_adapter(dev, &info, name, name_cap, name_len);
    if (out_info && got_info) *out_info = info;
    if (!got_info || info.vendor != NVIDIA_VENDOR_ID) {
        if ((!got_info || (info.flags & 1u)) && transient) *transient = 1;
        blood_dxgi_release();
        return 0;
    }
    if (info.flags & 1u) {
        if (transient) *transient = 1;
        blood_dxgi_release();
        return 0;
    }

    HMODULE lib = nullptr;
    NV_ENCODE_API_FUNCTION_LIST api = {};
    char err[256] = {};
    int lrc = load_api(&lib, &api, err, sizeof(err));
    if (lrc != 0) {
        if (is_transient_nvenc(lrc) && transient) *transient = 1;
        blood_dxgi_release();
        return 0;
    }

    // Protect the shared immediate context before handing the device to NVENC
    // (a SNAP_ONLY compositor worker may be rendering concurrently).
    enable_multithread(ctx);
    NV_ENC_OPEN_ENCODE_SESSION_EX_PARAMS open_params = {};
    open_params.version = NV_ENC_OPEN_ENCODE_SESSION_EX_PARAMS_VER;
    open_params.deviceType = NV_ENC_DEVICE_TYPE_DIRECTX;
    open_params.device = dev;
    open_params.apiVersion = NVENCAPI_VERSION;
    void *session = nullptr;
    NVENCSTATUS st = api.nvEncOpenEncodeSessionEx(&open_params, &session);
    if (st != NV_ENC_SUCCESS) {
        if ((is_transient_nvenc(static_cast<int>(st)) || FAILED(dev->GetDeviceRemovedReason())) && transient)
            *transient = 1;
        // NVENC API requires calling nvEncDestroyEncoder when a failed open
        // still returned a non-null session handle.
        bool destroyed = session == nullptr || api.nvEncDestroyEncoder(session) == NV_ENC_SUCCESS;
        if (destroyed) {
            FreeLibrary(lib);
            blood_dxgi_release();
        } else {
            blood_dxgi_quarantine_pin();
            if (transient) *transient = 1;
        }
        return 0;
    }
    InterlockedIncrement(&g_sessions);

    uint32_t mask = 0, wmax = 0, hmax = 0;
    const bool native_nv12 = blood_dxgi_native_format(DXGI_FORMAT_NV12) != 0;
    const bool native_p010 = blood_dxgi_native_format(DXGI_FORMAT_P010) != 0;

    GUID guids[16] = {};
    uint32_t guid_count = 0;
    bool have_h264 = false, have_hevc = false;
    if (api.nvEncGetEncodeGUIDCount(session, &guid_count) == NV_ENC_SUCCESS && guid_count <= 16 &&
        api.nvEncGetEncodeGUIDs(session, guids, 16, &guid_count) == NV_ENC_SUCCESS) {
        for (uint32_t i = 0; i < guid_count; ++i) {
            if (guid_eq(guids[i], NV_ENC_CODEC_H264_GUID)) have_h264 = true;
            if (guid_eq(guids[i], NV_ENC_CODEC_HEVC_GUID)) have_hevc = true;
        }
    }

    auto query_cap = [&](const GUID &codec, NV_ENC_CAPS which) -> int {
        NV_ENC_CAPS_PARAM p = {};
        p.version = NV_ENC_CAPS_PARAM_VER;
        p.capsToQuery = which;
        int val = 0;
        return api.nvEncGetEncodeCaps(session, codec, &p, &val) == NV_ENC_SUCCESS ? val : 0;
    };

    if (have_h264 && query_cap(NV_ENC_CODEC_H264_GUID, NV_ENC_CAPS_ASYNC_ENCODE_SUPPORT)) {
        if (native_nv12 && codec_has_format(api, session, NV_ENC_CODEC_H264_GUID, NV_ENC_BUFFER_FORMAT_NV12))
            mask |= 1u;
        if (codec_has_format(api, session, NV_ENC_CODEC_H264_GUID, NV_ENC_BUFFER_FORMAT_ARGB))
            mask |= 16u;
        if (query_cap(NV_ENC_CODEC_H264_GUID, NV_ENC_CAPS_SUPPORT_DYN_BITRATE_CHANGE))
            mask |= 8u;
        int w = query_cap(NV_ENC_CODEC_H264_GUID, NV_ENC_CAPS_WIDTH_MAX);
        int h = query_cap(NV_ENC_CODEC_H264_GUID, NV_ENC_CAPS_HEIGHT_MAX);
        if (w > 0 && static_cast<uint32_t>(w) > wmax) wmax = static_cast<uint32_t>(w);
        if (h > 0 && static_cast<uint32_t>(h) > hmax) hmax = static_cast<uint32_t>(h);
    }
    if (have_hevc && query_cap(NV_ENC_CODEC_HEVC_GUID, NV_ENC_CAPS_ASYNC_ENCODE_SUPPORT)) {
        if (native_nv12 && codec_has_format(api, session, NV_ENC_CODEC_HEVC_GUID, NV_ENC_BUFFER_FORMAT_NV12))
            mask |= 2u;
        if (native_p010 &&
            query_cap(NV_ENC_CODEC_HEVC_GUID, NV_ENC_CAPS_SUPPORT_10BIT_ENCODE) &&
            codec_has_format(api, session, NV_ENC_CODEC_HEVC_GUID, NV_ENC_BUFFER_FORMAT_YUV420_10BIT)) {
            mask |= 4u;
        }
        if (query_cap(NV_ENC_CODEC_HEVC_GUID, NV_ENC_CAPS_SUPPORT_DYN_BITRATE_CHANGE))
            mask |= 8u;
        int w = query_cap(NV_ENC_CODEC_HEVC_GUID, NV_ENC_CAPS_WIDTH_MAX);
        int h = query_cap(NV_ENC_CODEC_HEVC_GUID, NV_ENC_CAPS_HEIGHT_MAX);
        if (w > 0 && static_cast<uint32_t>(w) > wmax) wmax = static_cast<uint32_t>(w);
        if (h > 0 && static_cast<uint32_t>(h) > hmax) hmax = static_cast<uint32_t>(h);
    }

    if (FAILED(dev->GetDeviceRemovedReason())) {
        if (out_info) out_info->flags |= 1u;
        if (transient) *transient = 1;
    }
    if (api.nvEncDestroyEncoder(session) == NV_ENC_SUCCESS) {
        InterlockedDecrement(&g_sessions);
        FreeLibrary(lib);
        blood_dxgi_release();
    } else {
        // Keep library, DXGI pin and g_sessions count if destroy failed.
        blood_dxgi_quarantine_pin();
        if (transient) *transient = 1;
    }
    if (max_w) *max_w = wmax;
    if (max_h) *max_h = hmax;
    return mask;
}

// flags_out: bit 0 = transient, bit 1 = retained, bit 2 = device removed.
int32_t blood_nvencwin_open(const Settings *cfg, uint64_t *id, int32_t *status_out,
                            uint32_t *flags_out, uint8_t *err, size_t err_cap) {
    if (id) *id = 0;
    if (status_out) *status_out = 0;
    if (flags_out) *flags_out = 0;
    write_err(err, err_cap, "");
    if (!cfg || !id) return RC_BAD;
    if (!has_nvenc_dll()) {
        write_err(err, err_cap, "nvEncodeAPI64.dll is not installed");
        return RC_DISABLED;
    }

    ID3D11Device *dev = nullptr;
    ID3D11DeviceContext *ctx = nullptr;
    if (blood_dxgi_acquire(0, &dev, &ctx) != 0) {
        write_err(err, err_cap, "cannot acquire shared D3D11 device");
        if (flags_out) *flags_out |= 1u;
        return RC_DISABLED;
    }
    AdapterInfo info = {};
    if (!query_adapter(dev, &info, nullptr, 0, nullptr) || info.vendor != NVIDIA_VENDOR_ID) {
        write_err(err, err_cap, "active D3D11 adapter is not NVIDIA");
        if ((info.flags & 1u) && flags_out) *flags_out |= 5u;
        blood_dxgi_release();
        return RC_DISABLED;
    }
    if (info.flags & 1u) {
        write_err(err, err_cap, "D3D11 device was removed");
        if (flags_out) *flags_out |= 5u;
        blood_dxgi_release();
        return RC_FAULT;
    }

    AcquireSRWLockExclusive(&g_guard);
    int slot = -1;
    for (unsigned i = 0; i < MAX_SESSIONS; ++i) {
        if (!g_table[i] && g_gens[i] != UINT32_MAX) { slot = static_cast<int>(i); break; }
    }
    if (slot < 0) {
        ReleaseSRWLockExclusive(&g_guard);
        blood_dxgi_release();
        write_err(err, err_cap, "NVENC session table full");
        if (flags_out) *flags_out |= 1u;
        return RC_BUSY;
    }
    Session *s = static_cast<Session *>(calloc(1, sizeof(Session)));
    Encoder *enc = static_cast<Encoder *>(calloc(1, sizeof(Encoder)));
    if (!s || !enc) {
        free(s);
        free(enc);
        ReleaseSRWLockExclusive(&g_guard);
        blood_dxgi_release();
        write_err(err, err_cap, "allocate NVIDIA encoder state: out of memory");
        if (flags_out) *flags_out |= 1u;
        return RC_FAULT;
    }
    bool disabled = false;
    int orc = enc->open(dev, *cfg, &disabled);
    if (orc != 0) {
        bool removed = FAILED(dev->GetDeviceRemovedReason());
        bool trans = enc->transient || is_transient_nvenc(orc) || removed;
        write_err(err, err_cap, enc->error);
        if (status_out) *status_out = orc;
        bool retained = false;
        if (enc->release() == 0) {
            free(enc);
            blood_dxgi_release();
        } else {
            blood_dxgi_quarantine_pin();
            retained = true;
        }
        free(s);
        ReleaseSRWLockExclusive(&g_guard);
        if (flags_out) *flags_out = (trans ? 1u : 0u) | (retained ? 2u : 0u) | (removed ? 4u : 0u);
        if (disabled) return RC_DISABLED;
        if (orc == NV_ENC_ERR_INVALID_PARAM || orc == NV_ENC_ERR_UNSUPPORTED_PARAM) return RC_BAD;
        return RC_FAULT;
    }
    s->cfg = *cfg;
    s->enc = enc;
    s->pinned = true;
    g_table[slot] = s;
    *id = (static_cast<uint64_t>(++g_gens[slot]) << 32) | static_cast<uint64_t>(slot);
    ReleaseSRWLockExclusive(&g_guard);
    return RC_OK;
}

uint64_t blood_nvencwin_headers(uint64_t id, uint8_t *dst, size_t cap) {
    AcquireSRWLockShared(&g_guard);
    Session *s = lookup(id);
    uint64_t n = 0;
    if (s && s->enc) {
        n = s->enc->headers_size;
        if (cap > 0) {
            if (cap >= n) memcpy(dst, s->enc->headers, static_cast<size_t>(n));
            else n = 0;
        }
    }
    ReleaseSRWLockShared(&g_guard);
    return n;
}

int32_t blood_nvencwin_submit(uint64_t id, uint64_t bits, int64_t pts, int64_t duration,
                              uint64_t epoch, uint32_t track, bool force) {
    if (duration <= 0 || pts > INT64_MAX - duration) return RC_OVERFLOW;
    AcquireSRWLockExclusive(&g_guard);
    Session *s = lookup(id);
    if (!s) { ReleaseSRWLockExclusive(&g_guard); return RC_STALE; }
    if (s->fault || s->aborted || !s->enc) { ReleaseSRWLockExclusive(&g_guard); return RC_FAULT; }
    if (int32_t rhr = blood_dxgi_device_removed(s->enc->device)) {
        s->aborted = true;
        s->status = rhr;
        if (s->enc->device && FAILED(s->enc->device->GetDeviceRemovedReason())) s->fault = true;
        ReleaseSRWLockExclusive(&g_guard);
        return RC_FAULT;
    }
    if (s->started && epoch < s->epoch) { ReleaseSRWLockExclusive(&g_guard); return RC_EPOCH; }

    // Privacy cut: latch the new epoch and forced-IDR fence immediately so a
    // later RC_BUSY/RC_BAD return cannot let a stale epoch or P-frame slip
    // through. Drain all pre-cut frames (returning their surface leases) and
    // drop queued pre-cut packets under one shared deadline.
    if (s->started && epoch > s->epoch) {
        const ULONGLONG cut_dl = GetTickCount64() + FINISH_WAIT_MS;
        s->epoch = epoch;
        s->force = true;
        s->header_sent = false;
        if (s->enc->need_more && s->enc->count > 0 && !s->enc->flushing) {
            while (!s->enc->flushing) {
                int erc = s->enc->send_eos();
                if (erc == 0) { s->eos_sent = true; break; }
                if (erc != AGAIN || GetTickCount64() >= cut_dl) {
                    clear_queue(s);
                    mark_fault(s, erc == AGAIN ? INTERNAL_ERROR : erc);
                    ReleaseSRWLockExclusive(&g_guard);
                    return RC_FAULT;
                }
                Sleep(BUSY_RETRY_MS);
            }
        }
        int drc = drain_inflight(s, remaining_ms(cut_dl), true);
        clear_queue(s);
        if (drc != RC_OK) { ReleaseSRWLockExclusive(&g_guard); return drc; }
        if (s->eos_sent && !finish_eos(s->enc, remaining_ms(cut_dl))) {
            mark_fault(s, INTERNAL_ERROR);
            ReleaseSRWLockExclusive(&g_guard);
            return RC_FAULT;
        }
        force = true;
    }

    // Reopen only if an earlier flush/cut had to emit EOS (NEED_MORE_INPUT guard).
    if (s->eos_sent) {
        ID3D11Device *dev = s->enc->device;
        if (!teardown_encoder(s)) {
            if (s->pinned) { blood_dxgi_quarantine_pin(); s->pinned = false; }
            mark_fault(s, INTERNAL_ERROR);
            ReleaseSRWLockExclusive(&g_guard);
            return RC_FAULT;
        }
        Encoder *next = static_cast<Encoder *>(calloc(1, sizeof(Encoder)));
        bool disabled = false;
        if (!next || next->open(dev, s->cfg, &disabled) != 0) {
            if (next && next->release() == 0) free(next);
            else if (next && s->pinned) { blood_dxgi_quarantine_pin(); s->pinned = false; }
            mark_fault(s, INTERNAL_ERROR);
            ReleaseSRWLockExclusive(&g_guard);
            return RC_FAULT;
        }
        s->enc = next;
        s->eos_sent = false;
        s->header_sent = false;
        s->force = true;
        force = true;
    }

    int prc = pump(s, 0, false);
    if (prc == RC_FAULT) { ReleaseSRWLockExclusive(&g_guard); return RC_FAULT; }
    // Return RC_BUSY promptly when the 4-slot ring or output queue is full so
    // isocastd-core's bounded backpressure policy can defer, retry, drop, or
    // detect a 5 s stall without blocking past BP_STALL_GAP_US (1 s) under g_guard.
    if (s->q_count + 3 > DEPTH || s->d_count + SLOTS_COUNT >= DEPTH ||
        s->enc->count == SLOTS_COUNT) {
        ReleaseSRWLockExclusive(&g_guard);
        return RC_BUSY;
    }

    BloodDxgiSurface surf = {};
    if (blood_dxgi_copy_surface(bits, &surf) != 0) {
        ReleaseSRWLockExclusive(&g_guard);
        return RC_BAD;
    }
    if (!surf.texture[0] || surf.texture[1] ||
        surf.width != s->cfg.width || surf.height != s->cfg.height ||
        surf.format != s->enc->texture_format) {
        if (surf.texture[1]) surf.texture[1]->Release();
        if (surf.texture[0]) surf.texture[0]->Release();
        ReleaseSRWLockExclusive(&g_guard);
        return RC_BAD;
    }

    const bool want_key = force || s->force || !s->started;
    const uint64_t seq = ++s->serial;
    int32_t rc = RC_OK;
    bool retain_src = false;
    int src = s->enc->submit(surf.texture[0], seq, want_key);
    if (src != 0) {
        // Prove any queued CopyResource finished before releasing the source
        // texture or returning a rejection to the caller.
        int wrc = s->enc->wait_copy(STALL_WAIT_MS);
        if (wrc != 0) {
            retain_src = true;
            mark_fault(s, src == AGAIN ? wrc : src);
            rc = RC_FAULT;
        } else if (src == AGAIN && s->enc->rejected) {
            rc = RC_BUSY;
        } else {
            mark_fault(s, src);
            rc = RC_FAULT;
        }
    }
    if (!retain_src) surf.texture[0]->Release();
    if (rc == RC_OK) {
        Stamp m = { pts, duration, epoch, bits, seq, track };
        s->inflight[(s->in_head + s->in_count) % SLOTS_COUNT] = m;
        ++s->in_count;
        s->started = true;
        s->epoch = epoch;
        s->force = false;
    }
    ReleaseSRWLockExclusive(&g_guard);
    return rc;
}

int32_t blood_nvencwin_poll(uint64_t id, Output *out) {
    AcquireSRWLockExclusive(&g_guard);
    Session *s = lookup(id);
    if (!s) { ReleaseSRWLockExclusive(&g_guard); return RC_STALE; }
    int rc = RC_OK;
    if (s->q_count == 0 && s->started) {
        rc = pump(s, 0, false);
        if (rc == RC_BUSY && s->q_count == 0) rc = RC_OK;
    }
    if (s->q_count > 0) {
        Packet *p = s->queue[s->q_head];
        s->q_head = (s->q_head + 1) % DEPTH;
        --s->q_count;
        AcquireSRWLockExclusive(&g_pkt_guard);
        p->leased = true;
        *out = p->out;
        ReleaseSRWLockExclusive(&g_pkt_guard);
        rc = 1;
    }
    ReleaseSRWLockExclusive(&g_guard);
    return rc;
}

uint64_t blood_nvencwin_completed(uint64_t id) {
    AcquireSRWLockExclusive(&g_guard);
    Session *s = lookup(id);
    uint64_t bits = 0;
    if (s) {
        if (s->d_count == 0 && s->enc && s->enc->count > 0 && !s->fault) {
            pump(s, 0, false);
        }
        if (s->d_count > 0) {
            bits = s->done[s->d_head];
            s->d_head = (s->d_head + 1) % DEPTH;
            --s->d_count;
        }
    }
    ReleaseSRWLockExclusive(&g_guard);
    return bits;
}

bool blood_nvencwin_wait(uint64_t id, uint32_t ms) {
    AcquireSRWLockExclusive(&g_guard);
    Session *s = lookup(id);
    bool ready = false;
    if (s) {
        if (s->d_count == 0 && s->enc && s->enc->count > 0 && !s->fault &&
            !blood_dxgi_device_removed(s->enc->device)) {
            pump(s, ms, false);
        }
        ready = s->d_count > 0;
    }
    ReleaseSRWLockExclusive(&g_guard);
    return ready;
}

int32_t blood_nvencwin_control(uint64_t id, uint32_t op, uint32_t value) {
    AcquireSRWLockExclusive(&g_guard);
    Session *s = lookup(id);
    if (!s) { ReleaseSRWLockExclusive(&g_guard); return RC_STALE; }
    int32_t rc = RC_BAD;
    if (op == 4) {
        s->aborted = true;
        rc = RC_OK;
    } else if (s->fault || s->aborted || !s->enc) {
        rc = RC_FAULT;
    } else if (op == 0) {
        s->force = true;
        rc = RC_OK;
    } else if (op == 1) {
        if (value == 0 || value > UINT32_MAX / 1000u) rc = RC_BAD;
        else if (s->enc->recording) rc = RC_DISABLED;
        else {
            uint32_t bps = value * 1000u;
            if (s->cfg.bitrate == bps && s->cfg.max_bitrate == bps) rc = RC_OK;
            else {
                int rrc = s->enc->set_bitrate(bps);
                if (rrc == 0) {
                    s->cfg.bitrate = s->cfg.max_bitrate = bps;
                    rc = RC_OK;
                } else {
                    bool removed = FAILED(s->enc->device->GetDeviceRemovedReason());
                    if (set_rate_is_fatal(rrc, removed)) {
                        mark_fault(s, rrc);
                        rc = RC_FAULT;
                    } else {
                        rc = RC_DISABLED;
                    }
                }
            }
        }
    } else if (op == 2) {
        // Lookahead, temporal AQ, B-frames and multipass are already disabled;
        // spatial AQ8 and the chosen preset are never silently stripped.
        (void)value;
        rc = RC_OK;
    } else if (op == 3) {
        if (int32_t rhr = blood_dxgi_device_removed(s->enc->device)) {
            s->aborted = true;
            s->status = rhr;
            if (s->enc->device && FAILED(s->enc->device->GetDeviceRemovedReason())) s->fault = true;
            ReleaseSRWLockExclusive(&g_guard);
            return RC_FAULT;
        }
        // Warm-up, arm, split and pause flush without ending the session.
        // With no B-frames, no lookahead and zeroReorderDelay=1, every
        // submitted picture completes without EOS.
        const ULONGLONG flush_dl = GetTickCount64() + FINISH_WAIT_MS;
        if (!s->started || s->enc->count == 0) {
            rc = s->enc->wait_copy(remaining_ms(flush_dl)) == 0 ? RC_OK : RC_FAULT;
            if (rc == RC_OK && s->eos_sent && !finish_eos(s->enc, remaining_ms(flush_dl))) rc = RC_FAULT;
            if (rc != RC_OK) mark_fault(s, INTERNAL_ERROR);
        } else {
            if (s->enc->need_more && !s->enc->flushing) {
                int erc = s->enc->send_eos();
                if (erc == AGAIN) { ReleaseSRWLockExclusive(&g_guard); return RC_BUSY; }
                if (erc != 0) { mark_fault(s, erc); ReleaseSRWLockExclusive(&g_guard); return RC_FAULT; }
                s->eos_sent = true;
            }
            rc = drain_inflight(s, remaining_ms(flush_dl), false);
            if (rc == RC_OK && s->eos_sent && !finish_eos(s->enc, remaining_ms(flush_dl))) {
                mark_fault(s, INTERNAL_ERROR);
                rc = RC_FAULT;
            }
        }
    }
    ReleaseSRWLockExclusive(&g_guard);
    return rc;
}

int32_t blood_nvencwin_status(uint64_t id) {
    AcquireSRWLockShared(&g_guard);
    Session *s = lookup(id);
    int32_t st = s ? s->status : 0;
    ReleaseSRWLockShared(&g_guard);
    return st;
}

// Bits 0..7: preset (1..7); bit 8: has_qp; bits 16..23: qp_i (0..51); bit 9: 10-bit;
// bits 24..27: input_format.
uint32_t blood_nvencwin_info(uint64_t id) {
    AcquireSRWLockShared(&g_guard);
    Session *s = lookup(id);
    uint32_t out = 0;
    if (s) {
        out = (s->cfg.preset & 0xffu) |
              ((s->cfg.input_format & 0x0fu) << 24) |
              (s->cfg.output_depth == 10 ? (1u << 9) : 0u);
        if (s->cfg.qp_i != UINT32_MAX) {
            out |= (1u << 8) | ((s->cfg.qp_i & 0xffu) << 16);
        }
    }
    ReleaseSRWLockShared(&g_guard);
    return out;
}

uint64_t blood_nvencwin_read(uint64_t bits, uint8_t *dst, size_t cap) {
    AcquireSRWLockShared(&g_pkt_guard);
    Packet *p = lease_locked(bits);
    size_t n = p ? static_cast<size_t>(p->out.length) : 0;
    if (n && cap >= n) memcpy(dst, p->data, n);
    ReleaseSRWLockShared(&g_pkt_guard);
    return cap && cap < n ? 0 : static_cast<uint64_t>(n);
}

bool blood_nvencwin_replace(uint64_t bits, const uint8_t *src, size_t n) {
    if (!n || n > MAX_BYTES) return false;
    AcquireSRWLockExclusive(&g_pkt_guard);
    Packet *p = lease_locked(bits);
    uint8_t *data = p ? static_cast<uint8_t *>(realloc(p->data, n)) : nullptr;
    if (data) {
        p->data = data;
        p->out.length = n;
        memcpy(data, src, n);
    }
    ReleaseSRWLockExclusive(&g_pkt_guard);
    return data != nullptr;
}

void blood_nvencwin_release(uint64_t bits) {
    AcquireSRWLockExclusive(&g_pkt_guard);
    Packet *p = lease_locked(bits);
    if (p) {
        free(p->data);
        p->data = nullptr;
        p->leased = false;
        --g_pkt_used;
    }
    ReleaseSRWLockExclusive(&g_pkt_guard);
}

void blood_nvencwin_close(uint64_t id) {
    AcquireSRWLockExclusive(&g_guard);
    Session *s = lookup(id);
    if (!s) { ReleaseSRWLockExclusive(&g_guard); return; }
    g_table[static_cast<unsigned>(id & 0xffffffffu)] = nullptr;
    bool clean = teardown_encoder(s);
    clear_queue(s);
    bool unpin = clean && s->pinned;
    bool quarantine = !clean && s->pinned;
    free(s);
    ReleaseSRWLockExclusive(&g_guard);
    if (unpin) blood_dxgi_release();
    else if (quarantine) blood_dxgi_quarantine_pin();
}

} // extern "C"
