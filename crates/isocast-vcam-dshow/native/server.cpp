#include "registration.h"

class Factory final : public IClassFactory, public Counted {
    const CameraApi &api;
  public:
    explicit Factory(const CameraApi &api) : api(api) {}
    REFCOUNT()
    HRESULT STDMETHODCALLTYPE QueryInterface(REFIID id, void **out) override {
        if (!out)
            return E_POINTER;
        *out = nullptr;
        if (id != IID_IUnknown && id != IID_IClassFactory)
            return E_NOINTERFACE;
        *out = static_cast<IClassFactory *>(this);
        AddRef();
        return S_OK;
    }
    HRESULT STDMETHODCALLTYPE CreateInstance(IUnknown *outer, REFIID id, void **out) override {
        if (!out)
            return E_POINTER;
        *out = nullptr;
        return outer ? CLASS_E_NOAGGREGATION : create_camera(api, id, out);
    }
    HRESULT STDMETHODCALLTYPE LockServer(BOOL lock) override {
        if (lock)
            ++camera_objects;
        else
            --camera_objects;
        return S_OK;
    }
};
extern "C" HRESULT camera_factory(const CameraApi &api, REFCLSID cls, REFIID id, void **out) {
    if (!out)
        return E_POINTER;
    *out = nullptr;
    if (cls != camera_id)
        return CLASS_E_CLASSNOTAVAILABLE;
    auto f = new (std::nothrow) Factory(api);
    if (!f)
        return E_OUTOFMEMORY;
    HRESULT hr = f->QueryInterface(id, out);
    f->Release();
    return hr;
}
STDAPI DllCanUnloadNow() { return camera_objects == 0 ? S_OK : S_FALSE; }

static HRESULT camera_register(bool install) {
    HMODULE module{};
    if (!GetModuleHandleExW(GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS |
                                GET_MODULE_HANDLE_EX_FLAG_UNCHANGED_REFCOUNT,
                            reinterpret_cast<LPCWSTR>(&camera_register), &module))
        return HRESULT_FROM_WIN32(GetLastError());
    wchar_t dll[32768];
    DWORD n = GetModuleFileNameW(module, dll, ARRAYSIZE(dll));
    if (!n || n >= ARRAYSIZE(dll))
        return HRESULT_FROM_WIN32(ERROR_BAD_PATHNAME);
    constexpr REGSAM view = sizeof(void *) == 8 ? KEY_WOW64_64KEY : KEY_WOW64_32KEY;
    return CameraRegistration(dll, view).change(install);
}
STDAPI DllRegisterServer() { return camera_register(true); }
STDAPI DllUnregisterServer() { return camera_register(false); }
