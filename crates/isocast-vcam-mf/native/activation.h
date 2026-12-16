// Frame Server sets activation attributes before calling ActivateObject.
// Source also implements IMFActivate, so both views use this same MF store.
#pragma once
#include <mfapi.h>
#include <mfidl.h>
#include <wrl/client.h>

class Activation : public IMFActivate {
  protected:
    Microsoft::WRL::ComPtr<IMFAttributes> attributes;

  public:
    // Frame Server owns IMFMediaSource::Shutdown directly.
    STDMETHODIMP DetachObject() override { return E_NOTIMPL; }
    STDMETHODIMP ShutdownObject() override { return E_NOTIMPL; }

#define ATTRIBUTE(method, args, call) \
    STDMETHODIMP method args override { return attributes->method call; }
    ATTRIBUTE(GetItem, (REFGUID k, PROPVARIANT *v), (k, v))
    ATTRIBUTE(GetItemType, (REFGUID k, MF_ATTRIBUTE_TYPE *v), (k, v))
    ATTRIBUTE(CompareItem, (REFGUID k, REFPROPVARIANT v, BOOL *b), (k, v, b))
    ATTRIBUTE(Compare, (IMFAttributes *a, MF_ATTRIBUTES_MATCH_TYPE m, BOOL *b), (a, m, b))
    ATTRIBUTE(GetUINT32, (REFGUID k, UINT32 *v), (k, v))
    ATTRIBUTE(GetUINT64, (REFGUID k, UINT64 *v), (k, v))
    ATTRIBUTE(GetDouble, (REFGUID k, double *v), (k, v))
    ATTRIBUTE(GetGUID, (REFGUID k, GUID *v), (k, v))
    ATTRIBUTE(GetStringLength, (REFGUID k, UINT32 *n), (k, n))
    ATTRIBUTE(GetString, (REFGUID k, LPWSTR s, UINT32 n, UINT32 *len), (k, s, n, len))
    ATTRIBUTE(GetAllocatedString, (REFGUID k, LPWSTR *s, UINT32 *n), (k, s, n))
    ATTRIBUTE(GetBlobSize, (REFGUID k, UINT32 *n), (k, n))
    ATTRIBUTE(GetBlob, (REFGUID k, UINT8 *p, UINT32 n, UINT32 *len), (k, p, n, len))
    ATTRIBUTE(GetAllocatedBlob, (REFGUID k, UINT8 **p, UINT32 *n), (k, p, n))
    ATTRIBUTE(GetUnknown, (REFGUID k, REFIID id, void **p), (k, id, p))
    ATTRIBUTE(SetItem, (REFGUID k, REFPROPVARIANT v), (k, v))
    ATTRIBUTE(DeleteItem, (REFGUID k), (k))
    ATTRIBUTE(DeleteAllItems, (), ())
    ATTRIBUTE(SetUINT32, (REFGUID k, UINT32 v), (k, v))
    ATTRIBUTE(SetUINT64, (REFGUID k, UINT64 v), (k, v))
    ATTRIBUTE(SetDouble, (REFGUID k, double v), (k, v))
    ATTRIBUTE(SetGUID, (REFGUID k, REFGUID v), (k, v))
    ATTRIBUTE(SetString, (REFGUID k, LPCWSTR s), (k, s))
    ATTRIBUTE(SetBlob, (REFGUID k, const UINT8 *p, UINT32 n), (k, p, n))
    ATTRIBUTE(SetUnknown, (REFGUID k, IUnknown *p), (k, p))
    ATTRIBUTE(LockStore, (), ())
    ATTRIBUTE(UnlockStore, (), ())
    ATTRIBUTE(GetCount, (UINT32 *n), (n))
    ATTRIBUTE(GetItemByIndex, (UINT32 n, GUID *k, PROPVARIANT *v), (n, k, v))
    ATTRIBUTE(CopyAllItems, (IMFAttributes *a), (a))
#undef ATTRIBUTE
};
