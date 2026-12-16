// A single live, uncompressed capture stream. The host can negotiate a type
// before a publisher exists; only Start opens the same-session receiver.
#include "../../isocast-vcam-receiver/native/receiver.h"
#include "activation.h"
#include <mferror.h>
#include <ks.h>
#include <ksmedia.h>
#include <ksproxy.h>
#include <array>
#include <atomic>
#include <mutex>
#include <new>
#include <utility>

namespace {
using Microsoft::WRL::ComPtr;

constexpr GUID cameraId = {
    0xc9bc65a0, 0x59cf, 0x4b19, {0xa9, 0x54, 0xb0, 0x10, 0x71, 0xa3, 0x59, 0xb8}};
constexpr Format mode{1280, 720, 30};
constexpr DWORD bytes = mode.width * mode.height * 3 / 2;
constexpr MFTIME second = 10000000;

#define CHECK_HR(expr)                          \
    do {                                        \
        const HRESULT result_ = (expr);         \
        if (FAILED(result_))                    \
            return result_;                     \
    } while (false)

HRESULT mediaType(IMFMediaType **out) {
    ComPtr<IMFMediaType> type;
    CHECK_HR(MFCreateMediaType(&type));
    CHECK_HR(type->SetGUID(MF_MT_MAJOR_TYPE, MFMediaType_Video));
    CHECK_HR(type->SetGUID(MF_MT_SUBTYPE, MFVideoFormat_NV12));
    CHECK_HR(MFSetAttributeSize(type.Get(), MF_MT_FRAME_SIZE, mode.width, mode.height));
    CHECK_HR(MFSetAttributeRatio(type.Get(), MF_MT_FRAME_RATE, mode.fps, 1));
    CHECK_HR(MFSetAttributeRatio(type.Get(), MF_MT_PIXEL_ASPECT_RATIO, 1, 1));
    CHECK_HR(type->SetUINT32(MF_MT_DEFAULT_STRIDE, mode.width));
    CHECK_HR(type->SetUINT32(MF_MT_FIXED_SIZE_SAMPLES, TRUE));
    CHECK_HR(type->SetUINT32(MF_MT_SAMPLE_SIZE, bytes));
    CHECK_HR(type->SetUINT32(MF_MT_ALL_SAMPLES_INDEPENDENT, TRUE));
    CHECK_HR(type->SetUINT32(MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive));
    CHECK_HR(type->SetUINT32(MF_MT_VIDEO_NOMINAL_RANGE, MFNominalRange_16_235));
    CHECK_HR(type->SetUINT32(MF_MT_VIDEO_PRIMARIES, MFVideoPrimaries_BT709));
    CHECK_HR(type->SetUINT32(MF_MT_TRANSFER_FUNCTION, MFVideoTransFunc_709));
    CHECK_HR(type->SetUINT32(MF_MT_YUV_MATRIX, MFVideoTransferMatrix_BT709));
    return type.CopyTo(out);
}

HRESULT streamDescriptor(IMFStreamDescriptor **out) {
    ComPtr<IMFMediaType> type;
    ComPtr<IMFStreamDescriptor> descriptor;
    ComPtr<IMFMediaTypeHandler> handler;
    CHECK_HR(mediaType(&type));
    CHECK_HR(MFCreateStreamDescriptor(0, 1, type.GetAddressOf(), &descriptor));
    CHECK_HR(descriptor->GetMediaTypeHandler(&handler));
    CHECK_HR(handler->SetCurrentMediaType(type.Get()));
    CHECK_HR(descriptor->SetUINT32(MF_DEVICESTREAM_STREAM_ID, 0));
    CHECK_HR(descriptor->SetGUID(MF_DEVICESTREAM_STREAM_CATEGORY, PINNAME_VIDEO_CAPTURE));
    CHECK_HR(descriptor->SetUINT32(MF_DEVICESTREAM_ATTRIBUTE_FRAMESOURCE_TYPES, MFFrameSourceTypes_Color));
    return descriptor.CopyTo(out);
}

HRESULT validate(IMFPresentationDescriptor *pd, const GUID *format, const PROPVARIANT *position) {
    if (!pd || !position)
        return E_INVALIDARG;
    if (format && *format != GUID_NULL)
        return MF_E_UNSUPPORTED_TIME_FORMAT;
    if (position->vt != VT_EMPTY && !(position->vt == VT_I8 && position->hVal.QuadPart == 0))
        return MF_E_INVALID_POSITION;

    DWORD count{}, id{};
    BOOL selected{}, matches{};
    ComPtr<IMFStreamDescriptor> descriptor;
    ComPtr<IMFMediaTypeHandler> handler;
    ComPtr<IMFMediaType> proposed, expected;
    CHECK_HR(pd->GetStreamDescriptorCount(&count));
    if (count != 1)
        return E_INVALIDARG;
    CHECK_HR(pd->GetStreamDescriptorByIndex(0, &selected, &descriptor));
    CHECK_HR(descriptor->GetStreamIdentifier(&id));
    if (!selected || id != 0)
        return E_INVALIDARG;
    CHECK_HR(descriptor->GetMediaTypeHandler(&handler));
    CHECK_HR(handler->GetCurrentMediaType(&proposed));
    // The client can edit every attribute on its descriptor, including the
    // nominal buffer size. Compare against a fresh, private definition.
    CHECK_HR(mediaType(&expected));
    CHECK_HR(expected->Compare(proposed.Get(), MF_ATTRIBUTES_MATCH_OUR_ITEMS, &matches));
    return matches ? S_OK : MF_E_INVALIDMEDIATYPE;
}

std::atomic<ULONG> objects{0}, locks{0};
struct Counted {
    std::atomic<ULONG> refs{1};
    Counted() { ++objects; }
    ~Counted() { --objects; }
};
#define REFCOUNT()                                               \
    STDMETHODIMP_(ULONG) AddRef() override { return ++refs; }     \
    STDMETHODIMP_(ULONG) Release() override {                     \
        const ULONG n = --refs;                                  \
        if (!n)                                                  \
            delete this;                                         \
        return n;                                                \
    }

// These queues live until final Release. Shutdown wakes a blocking GetEvent;
// never hold the source mutex while waiting for an event.
template <typename Interface> struct Events : Interface {
    ComPtr<IMFMediaEventQueue> events;
    STDMETHODIMP GetEvent(DWORD flags, IMFMediaEvent **out) override {
        return events->GetEvent(flags, out);
    }
    STDMETHODIMP BeginGetEvent(IMFAsyncCallback *callback, IUnknown *state) override {
        return events->BeginGetEvent(callback, state);
    }
    STDMETHODIMP EndGetEvent(IMFAsyncResult *result, IMFMediaEvent **out) override {
        return events->EndGetEvent(result, out);
    }
    STDMETHODIMP QueueEvent(MediaEventType type, REFGUID ext, HRESULT hr, const PROPVARIANT *value) override {
        return events->QueueEventParamVar(type, ext, hr, value);
    }
};

// Only the front request is scheduled. Move the whole queue out when
// stopping, so cancellation and releasing client tokens happen after unlock.
struct Requests {
    std::array<ComPtr<IMFAsyncResult>, 8> items;
    size_t count{};
    MFWORKITEM_KEY timer{};

    void retireInto(Requests &retired) {
        items.swap(retired.items);
        retired.timer = std::exchange(timer, 0);
        count = 0;
    }
    ~Requests() {
        if (timer)
            MFCancelWorkItem(timer); // an already-dispatched callback can still arrive
    }
};

class Source;
class Stream final : public Events<IMFMediaStream2>, public IMFAsyncCallback {
    friend class Source;
    Source &source;
    ComPtr<IMFStreamDescriptor> descriptor;
    MF_STREAM_STATE state = MF_STREAM_STATE_STOPPED;
    Requests requests;
    MFTIME next{}, remainder{};

    HRESULT schedule() {
        const auto delay = next - MFGetSystemTime();
        auto work = requests.items[0].Get();
        if (delay <= 0)
            return MFPutWorkItemEx(MFASYNC_CALLBACK_QUEUE_STANDARD, work);
        // MF scheduled work uses negative relative milliseconds.
        return MFScheduleWorkItemEx(work, -((delay + 9999) / 10000), &requests.timer);
    }
    HRESULT deliver(IMFSample *sample);

  public:
    explicit Stream(Source &owner) : source(owner) {}
    STDMETHODIMP_(ULONG) AddRef() override;
    STDMETHODIMP_(ULONG) Release() override;
    STDMETHODIMP QueryInterface(REFIID id, void **out) override {
        if (!out)
            return E_POINTER;
        *out = nullptr;
        if (id == IID_IUnknown || id == __uuidof(IMFMediaEventGenerator) ||
            id == __uuidof(IMFMediaStream) || id == __uuidof(IMFMediaStream2))
            *out = static_cast<IMFMediaStream2 *>(this);
        else if (id == __uuidof(IMFAsyncCallback))
            *out = static_cast<IMFAsyncCallback *>(this);
        else
            return E_NOINTERFACE;
        AddRef();
        return S_OK;
    }
    STDMETHODIMP GetMediaSource(IMFMediaSource **out) override;
    STDMETHODIMP GetStreamDescriptor(IMFStreamDescriptor **out) override;
    STDMETHODIMP RequestSample(IUnknown *token) override;
    STDMETHODIMP SetStreamState(MF_STREAM_STATE value) override;
    STDMETHODIMP GetStreamState(MF_STREAM_STATE *value) override;
    STDMETHODIMP GetParameters(DWORD *, DWORD *) override { return E_NOTIMPL; }
    STDMETHODIMP Invoke(IMFAsyncResult *work) override;
};

class Source final : private Counted, public Events<IMFMediaSourceEx>, public Activation,
                     public IMFGetService, public IKsControl, public IMFSampleAllocatorControl {
    friend class Stream;
    const CameraApi &api;
    Stream stream{*this};
    std::atomic<bool> closed{false};
    std::mutex lock; // serializes transitions, request submission and sample delivery
    Receiver *receiver{};
    bool announced{};

    HRESULT halt(bool shutdown) {
        Requests retired;
        Receiver *old;
        HRESULT hr = S_OK;
        {
            std::lock_guard guard(lock);
            if (closed)
                return MF_E_SHUTDOWN;
            closed = shutdown;
            old = std::exchange(receiver, nullptr);
            stream.state = MF_STREAM_STATE_STOPPED;
            stream.requests.retireInto(retired);
            if (!shutdown) {
                hr = stream.QueueEvent(MEStreamStopped, GUID_NULL, S_OK, nullptr);
                if (SUCCEEDED(hr))
                    hr = QueueEvent(MESourceStopped, GUID_NULL, S_OK, nullptr);
            }
        }
        if (old)
            api.close(old);
        if (shutdown) {
            hr = stream.events->Shutdown();
            const auto other = events->Shutdown();
            attributes->DeleteAllItems();
            if (SUCCEEDED(hr))
                hr = other;
        }
        return hr;
    }

  public:
    explicit Source(const CameraApi &api) : api(api) {}
    ~Source() {
        if (receiver)
            api.close(receiver);
    }
    HRESULT initialize() {
        CHECK_HR(MFCreateAttributes(&attributes, 2));
        CHECK_HR(attributes->SetGUID(MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE, MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE_VIDCAP_GUID));
        CHECK_HR(MFCreateEventQueue(&events));
        CHECK_HR(MFCreateEventQueue(&stream.events));
        return streamDescriptor(&stream.descriptor);
    }
    REFCOUNT()
    STDMETHODIMP QueryInterface(REFIID id, void **out) override {
        if (!out)
            return E_POINTER;
        *out = nullptr;
        if (id == IID_IUnknown || id == __uuidof(IMFMediaEventGenerator) ||
            id == __uuidof(IMFMediaSource) || id == __uuidof(IMFMediaSourceEx))
            *out = static_cast<IMFMediaSourceEx *>(this);
        else if (id == __uuidof(IMFActivate) || id == __uuidof(IMFAttributes))
            *out = static_cast<IMFActivate *>(this);
        else if (id == __uuidof(IMFGetService))
            *out = static_cast<IMFGetService *>(this);
        else if (id == __uuidof(IKsControl))
            *out = static_cast<IKsControl *>(this);
        else if (id == __uuidof(IMFSampleAllocatorControl))
            *out = static_cast<IMFSampleAllocatorControl *>(this);
        else
            return E_NOINTERFACE;
        AddRef();
        return S_OK;
    }
    STDMETHODIMP ActivateObject(REFIID id, void **out) override {
        if (!out)
            return E_POINTER;
        *out = nullptr;
        return closed ? MF_E_SHUTDOWN : QueryInterface(id, out);
    }
    STDMETHODIMP GetCharacteristics(DWORD *out) override {
        if (!out)
            return E_POINTER;
        *out = MFMEDIASOURCE_IS_LIVE;
        return closed ? MF_E_SHUTDOWN : S_OK;
    }
    STDMETHODIMP CreatePresentationDescriptor(IMFPresentationDescriptor **out) override {
        if (!out)
            return E_POINTER;
        *out = nullptr;
        if (closed)
            return MF_E_SHUTDOWN;
        // A presentation clone alone would still share its mutable type handler.
        ComPtr<IMFStreamDescriptor> sd;
        ComPtr<IMFPresentationDescriptor> pd;
        CHECK_HR(streamDescriptor(&sd));
        CHECK_HR(MFCreatePresentationDescriptor(1, sd.GetAddressOf(), &pd));
        CHECK_HR(pd->SelectStream(0));
        return pd.CopyTo(out);
    }
    STDMETHODIMP Start(IMFPresentationDescriptor *pd, const GUID *format, const PROPVARIANT *position) override {
        if (closed)
            return MF_E_SHUTDOWN;
        CHECK_HR(validate(pd, format, position));
        std::unique_lock guard(lock);
        if (closed)
            return MF_E_SHUTDOWN;
        if (receiver)
            return MF_E_INVALID_STATE_TRANSITION;
        receiver = api.open(mode, false);
        if (!receiver)
            return E_OUTOFMEMORY;
        stream.state = MF_STREAM_STATE_RUNNING;
        stream.next = 0;
        PROPVARIANT start{};
        start.vt = VT_I8;
        start.hVal.QuadPart = MFGetSystemTime();
        HRESULT hr = events->QueueEventParamUnk(announced ? MEUpdatedStream : MENewStream, GUID_NULL,
                                                S_OK, static_cast<IMFMediaStream *>(&stream));
        if (SUCCEEDED(hr)) {
            announced = true;
            hr = stream.QueueEvent(MEStreamStarted, GUID_NULL, S_OK, &start);
        }
        if (SUCCEEDED(hr))
            hr = QueueEvent(MESourceStarted, GUID_NULL, S_OK, &start);
        if (FAILED(hr)) {
            stream.state = MF_STREAM_STATE_STOPPED;
            auto old = std::exchange(receiver, nullptr);
            guard.unlock();
            api.close(old);
        }
        return hr;
    }
    STDMETHODIMP Pause() override { return closed ? MF_E_SHUTDOWN : MF_E_INVALID_STATE_TRANSITION; }
    STDMETHODIMP Stop() override { return halt(false); }
    STDMETHODIMP Shutdown() override { return halt(true); }

    STDMETHODIMP GetSourceAttributes(IMFAttributes **out) override {
        return ActivateObject(__uuidof(IMFAttributes), reinterpret_cast<void **>(out));
    }
    STDMETHODIMP GetStreamAttributes(DWORD id, IMFAttributes **out) override {
        if (!out)
            return E_POINTER;
        *out = nullptr;
        if (closed)
            return MF_E_SHUTDOWN;
        if (id != 0)
            return MF_E_INVALIDSTREAMNUMBER;
        return stream.descriptor.CopyTo(out);
    }
    // CPU NV12: create MF memory buffers ourselves, with no device manager.
    STDMETHODIMP SetD3DManager(IUnknown *) override { return closed ? MF_E_SHUTDOWN : E_NOTIMPL; }
    STDMETHODIMP SetDefaultAllocator(DWORD, IUnknown *) override { return closed ? MF_E_SHUTDOWN : E_NOTIMPL; }
    STDMETHODIMP GetAllocatorUsage(DWORD id, DWORD *input, MFSampleAllocatorUsage *usage) override {
        if (closed)
            return MF_E_SHUTDOWN;
        if (id != 0)
            return MF_E_INVALIDSTREAMNUMBER;
        if (!input || !usage)
            return E_POINTER;
        *input = 0;
        *usage = MFSampleAllocatorUsage_UsesCustomAllocator;
        return S_OK;
    }
    STDMETHODIMP GetService(REFGUID, REFIID, void **out) override {
        if (!out)
            return E_POINTER;
        *out = nullptr;
        return closed ? MF_E_SHUTDOWN : MF_E_UNSUPPORTED_SERVICE;
    }
    // No hardware controls or custom property sets.
    STDMETHODIMP KsProperty(PKSPROPERTY, ULONG, void *, ULONG, ULONG *) override {
        return closed ? MF_E_SHUTDOWN : HRESULT_FROM_WIN32(ERROR_SET_NOT_FOUND);
    }
    STDMETHODIMP KsMethod(PKSMETHOD, ULONG, void *, ULONG, ULONG *) override {
        return closed ? MF_E_SHUTDOWN : HRESULT_FROM_WIN32(ERROR_SET_NOT_FOUND);
    }
    STDMETHODIMP KsEvent(PKSEVENT, ULONG, void *, ULONG, ULONG *) override {
        return closed ? MF_E_SHUTDOWN : HRESULT_FROM_WIN32(ERROR_SET_NOT_FOUND);
    }
};

// The stream is embedded: external stream references and queued work both
// pin the source (and thus the DLL) without a permanent back-reference.
STDMETHODIMP_(ULONG) Stream::AddRef() { return source.AddRef(); }
STDMETHODIMP_(ULONG) Stream::Release() { return source.Release(); }
STDMETHODIMP Stream::GetMediaSource(IMFMediaSource **out) {
    return source.ActivateObject(__uuidof(IMFMediaSource), reinterpret_cast<void **>(out));
}
STDMETHODIMP Stream::GetStreamDescriptor(IMFStreamDescriptor **out) {
    if (!out)
        return E_POINTER;
    *out = nullptr;
    return source.closed ? MF_E_SHUTDOWN : descriptor.CopyTo(out);
}
STDMETHODIMP Stream::SetStreamState(MF_STREAM_STATE value) {
    Requests retired;
    std::lock_guard guard(source.lock);
    if (source.closed)
        return MF_E_SHUTDOWN;
    if (value != MF_STREAM_STATE_STOPPED && value != MF_STREAM_STATE_RUNNING && value != MF_STREAM_STATE_PAUSED)
        return E_INVALIDARG;
    if (value == state)
        return S_OK;
    if (!source.receiver)
        return MF_E_INVALID_STATE_TRANSITION;
    requests.retireInto(retired);
    state = value;
    next = 0;
    return S_OK;
}
STDMETHODIMP Stream::GetStreamState(MF_STREAM_STATE *value) {
    if (!value)
        return E_POINTER;
    std::lock_guard guard(source.lock);
    if (source.closed)
        return MF_E_SHUTDOWN;
    *value = state;
    return S_OK;
}
STDMETHODIMP Stream::RequestSample(IUnknown *token) {
    ComPtr<IMFAsyncResult> work;
    CHECK_HR(MFCreateAsyncResult(nullptr, this, token, &work));
    std::lock_guard guard(source.lock);
    if (source.closed)
        return MF_E_SHUTDOWN;
    if (state != MF_STREAM_STATE_RUNNING)
        return MF_E_INVALIDREQUEST;
    if (requests.count == requests.items.size())
        return MF_E_NOTACCEPTING;
    requests.items[requests.count++] = work;
    if (requests.count > 1)
        return S_OK;
    HRESULT hr = schedule();
    if (FAILED(hr))
        requests.items[--requests.count].Reset();
    return hr;
}
STDMETHODIMP Stream::Invoke(IMFAsyncResult *work) {
    if (!work)
        return E_POINTER;
    // Client token AddRef/Release must not re-enter us under the mutex.
    ComPtr<IMFSample> sample;
    HRESULT hr = MFCreateSample(&sample);
    if (auto token = work->GetStateNoAddRef(); token && SUCCEEDED(hr))
        hr = sample->SetUnknown(MFSampleExtension_Token, token);
    Requests retired;
    std::lock_guard guard(source.lock);
    // Stop or a stream transition can win the race with dispatch. A new
    // Start always has distinct async results, even for the same token.
    if (!requests.count || requests.items[0].Get() != work)
        return S_OK;
    requests.timer = 0;
    if (SUCCEEDED(hr))
        hr = deliver(sample.Get());
    if (SUCCEEDED(hr)) {
        requests.items[0].Reset();
        --requests.count;
        for (size_t i = 0; i < requests.count; ++i)
            requests.items[i] = std::move(requests.items[i + 1]);
        if (requests.count)
            hr = schedule();
    }
    if (FAILED(hr)) {
        state = MF_STREAM_STATE_STOPPED;
        requests.retireInto(retired);
        return source.QueueEvent(MEError, GUID_NULL, hr, nullptr);
    }
    return S_OK;
}
HRESULT Stream::deliver(IMFSample *sample) {
    ComPtr<IMFMediaBuffer> buffer;
    CHECK_HR(MFCreateMemoryBuffer(bytes, &buffer));
    BYTE *data{};
    DWORD capacity{};
    CHECK_HR(buffer->Lock(&data, &capacity, nullptr));
    const bool filled = capacity >= bytes && source.api.fill(source.receiver, data, bytes);
    CHECK_HR(buffer->Unlock());
    if (!filled)
        return E_FAIL;
    CHECK_HR(buffer->SetCurrentLength(bytes));
    CHECK_HR(sample->AddBuffer(buffer.Get()));

    // Publisher times are local to a pipe generation. Pace on QPC in 100 ns
    // ticks even for a held picture, carrying the fractional tick across frames.
    const auto now = MFGetSystemTime();
    if (!next || now - next >= second / mode.fps) {
        next = now;
        remainder = 0;
        CHECK_HR(sample->SetUINT32(MFSampleExtension_Discontinuity, TRUE));
    }
    const auto duration = (second + remainder) / mode.fps;
    remainder = (second + remainder) % mode.fps;
    CHECK_HR(sample->SetSampleTime(next));
    CHECK_HR(sample->SetSampleDuration(duration));
    CHECK_HR(sample->SetUINT32(MFSampleExtension_CleanPoint, TRUE));
    next += duration;
    return events->QueueEventParamUnk(MEMediaSample, GUID_NULL, S_OK, sample);
}

class Factory final : private Counted, public IClassFactory {
    const CameraApi &api;

  public:
    explicit Factory(const CameraApi &api) : api(api) {}
    REFCOUNT()
    STDMETHODIMP QueryInterface(REFIID id, void **out) override {
        if (!out)
            return E_POINTER;
        *out = nullptr;
        if (id != IID_IUnknown && id != IID_IClassFactory)
            return E_NOINTERFACE;
        *out = static_cast<IClassFactory *>(this);
        AddRef();
        return S_OK;
    }
    STDMETHODIMP CreateInstance(IUnknown *outer, REFIID id, void **out) override {
        if (!out)
            return E_POINTER;
        *out = nullptr;
        if (outer)
            return CLASS_E_NOAGGREGATION;
        auto source = new (std::nothrow) Source(api);
        if (!source)
            return E_OUTOFMEMORY;
        HRESULT hr = source->initialize();
        if (SUCCEEDED(hr))
            hr = source->QueryInterface(id, out);
        source->Release();
        return hr;
    }
    STDMETHODIMP LockServer(BOOL hold) override {
        if (hold)
            ++locks;
        else {
            auto n = locks.load();
            while (n && !locks.compare_exchange_weak(n, n - 1)) {}
            if (!n)
                return E_UNEXPECTED;
        }
        return S_OK;
    }
};
} // namespace

extern "C" HRESULT mf_factory(const CameraApi &api, const CLSID *cls, const IID *id, void **out) {
    if (!out)
        return E_POINTER;
    *out = nullptr;
    if (!cls || !id)
        return E_POINTER;
    if (*cls != cameraId)
        return CLASS_E_CLASSNOTAVAILABLE;
    auto f = new (std::nothrow) Factory(api);
    if (!f)
        return E_OUTOFMEMORY;
    HRESULT hr = f->QueryInterface(*id, out);
    f->Release();
    return hr;
}
extern "C" HRESULT mf_can_unload() { return objects == 0 && locks == 0 ? S_OK : S_FALSE; }
