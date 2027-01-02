// Local clips are pulled by the media worker. Separate readers let the
// picture and the mixer advance independently, with one picture of lookahead
// and a short PCM history shared by the program and stream mixers.
#define WIN32_LEAN_AND_MEAN
#define COBJMACROS
#include <windows.h>
#include <objidl.h>
#include <wincodec.h>
#include "../../isocastd-core/native/still.h"
#include <mfapi.h>
#include <mfidl.h>
#include <mfreadwrite.h>
#include <stdbool.h>
#include <string.h>
#include <wchar.h>
#include <stdlib.h>
#include <stdint.h>
#include <math.h>
#include "../../../pkg/frame/dxgi/include/blood_dxgi.h"

extern void iso_random(uint8_t *, size_t);

enum {
    LIMIT = 16,
    CACHE = 65536,
    CLIP_VIDEO_MIN_STEP = 200,
    CLIP_VIDEO_EXCESS_STEPS = 16,
    CLIP_VIDEO_EXCESS_BYTES = 32 * 1024 * 1024,
    CLIP_VIDEO_EXCESS_US = 8000,
    CLIP_AUDIO_WIN_US = 30000,
    CLIP_AUDIO_WIN_MAX_US = 12000,
    CLIP_AUDIO_WIN_MAX_STEPS = 64,
    CLIP_AUDIO_WIN_MAX_BYTES = 4 * 1024 * 1024,
    CLIP_HARD_WAIT_US = 1000000,
};

static uint64_t clip_now_us(void) {
    LARGE_INTEGER n, f;
    if (!QueryPerformanceCounter(&n) || !QueryPerformanceFrequency(&f) || !f.QuadPart) return 0;
    return (uint64_t)(n.QuadPart / f.QuadPart) * 1000000u +
           (uint64_t)(n.QuadPart % f.QuadPart) * 1000000u / (uint64_t)f.QuadPart;
}
// The clip and each MF cursor own a share of one validated disk handle.
// A delayed MF release must never reach back into the worker's TLS.
typedef struct {
    HANDLE handle;
    LONG refs;
    int64_t size;
    const WCHAR *name, *mime;
} ClipFile;

static void release_file(ClipFile *file) {
    if (!InterlockedDecrement(&file->refs)) {
        CloseHandle(file->handle);
        free(file);
    }
}

static bool local_drive(const WCHAR *path) {
    if (!((path[0] >= 'A' && path[0] <= 'Z') || (path[0] >= 'a' && path[0] <= 'z')) ||
        path[1] != ':' || (path[2] != '\\' && path[2] != '/')) return false;
    WCHAR root[] = {path[0], ':', '\\', 0};
    UINT drive = GetDriveTypeW(root);
    return drive != DRIVE_REMOTE && drive != DRIVE_UNKNOWN && drive != DRIVE_NO_ROOT_DIR;
}

static ClipFile *open_file(const WCHAR *path, const WCHAR *name, const WCHAR *mime) {
    HANDLE h = CreateFileW(path, GENERIC_READ, FILE_SHARE_READ, NULL, OPEN_EXISTING,
                           FILE_FLAG_OPEN_REPARSE_POINT | FILE_FLAG_RANDOM_ACCESS |
                           SECURITY_SQOS_PRESENT | SECURITY_IDENTIFICATION, NULL);
    if (h == INVALID_HANDLE_VALUE) return NULL;
    BY_HANDLE_FILE_INFORMATION info;
    WCHAR absolute[4096], final[4100];
    if (GetFileType(h) != FILE_TYPE_DISK || !GetFileInformationByHandle(h, &info) ||
        (info.dwFileAttributes & (FILE_ATTRIBUTE_DIRECTORY | FILE_ATTRIBUTE_REPARSE_POINT | FILE_ATTRIBUTE_DEVICE)) ||
        info.nFileSizeHigh > INT32_MAX) goto fail;
    // Compare the opened target with the lexical DOS path. A redirected
    // parent (including a junction to a share) must not change the target.
    DWORD n = GetFinalPathNameByHandleW(h, final, ARRAYSIZE(final), FILE_NAME_NORMALIZED | VOLUME_NAME_DOS);
    if (!n || n >= ARRAYSIZE(final)) goto fail;
    const WCHAR *disk = !wcsncmp(final, L"\\\\?\\", 4) ? final + 4 : final;
    n = GetFullPathNameW(path, ARRAYSIZE(absolute), absolute, NULL);
    if (!n || n >= ARRAYSIZE(absolute) || !local_drive(disk)) goto fail;
    if (CompareStringOrdinal(absolute, -1, disk, -1, TRUE) != CSTR_EQUAL) {
        n = GetLongPathNameW(absolute, absolute, ARRAYSIZE(absolute));
        if (!n || n >= ARRAYSIZE(absolute) ||
            CompareStringOrdinal(absolute, -1, disk, -1, TRUE) != CSTR_EQUAL) goto fail;
    }
    ClipFile *file = malloc(sizeof(*file));
    if (!file) goto fail;
    int64_t size = ((int64_t)info.nFileSizeHigh << 32) | info.nFileSizeLow;
    *file = (ClipFile){h, 1, size, name, mime};
    return file;
fail:
    CloseHandle(h);
    return NULL;
}

typedef struct {
    IStream iface;
    LONG refs;
    ClipFile *file;
    SRWLOCK lock;
    int64_t pos;
} ClipStream;

static IStream *new_stream(ClipFile *file, int64_t pos);

static ULONG STDMETHODCALLTYPE stream_add(IStream *self) {
    return (ULONG)InterlockedIncrement(&((ClipStream *)self)->refs);
}

static ULONG STDMETHODCALLTYPE stream_release(IStream *self) {
    ClipStream *s = (ClipStream *)self;
    ULONG n = (ULONG)InterlockedDecrement(&s->refs);
    if (!n) {
        release_file(s->file);
        free(s);
    }
    return n;
}

static HRESULT STDMETHODCALLTYPE stream_query(IStream *self, REFIID iid, void **out) {
    if (!out) return E_POINTER;
    *out = NULL;
    if (!IsEqualIID(iid, &IID_IUnknown) && !IsEqualIID(iid, &IID_ISequentialStream) &&
        !IsEqualIID(iid, &IID_IStream)) return E_NOINTERFACE;
    stream_add(self);
    *out = self;
    return S_OK;
}

static HRESULT STDMETHODCALLTYPE stream_read(IStream *self, void *buf, ULONG len, ULONG *read) {
    ClipStream *s = (ClipStream *)self;
    if (read) *read = 0;
    if (!len) return S_OK;
    if (!buf) return STG_E_INVALIDPOINTER;
    AcquireSRWLockExclusive(&s->lock);
    DWORD got = 0;
    HRESULT hr = S_FALSE;
    if (s->pos < s->file->size) {
        // This synchronous handle waits for completion. Always supply the
        // offset; neither reader depends on the kernel's file pointer.
        OVERLAPPED at = {0};
        at.Offset = (DWORD)s->pos;
        at.OffsetHigh = (DWORD)(s->pos >> 32);
        DWORD want = (DWORD)min(s->file->size - s->pos, len);
        if (ReadFile(s->file->handle, buf, want, &got, &at)) {
            s->pos += got;
            if (read) *read = got;
            if (got == len) hr = S_OK;
        } else {
            DWORD err = GetLastError();
            if (err != ERROR_HANDLE_EOF) hr = HRESULT_FROM_WIN32(err);
        }
    }
    ReleaseSRWLockExclusive(&s->lock);
    return hr;
}

static HRESULT STDMETHODCALLTYPE stream_seek(IStream *self, LARGE_INTEGER move, DWORD origin, ULARGE_INTEGER *out) {
    ClipStream *s = (ClipStream *)self;
    if (origin != STREAM_SEEK_SET && origin != STREAM_SEEK_CUR && origin != STREAM_SEEK_END)
        return STG_E_INVALIDFUNCTION;
    AcquireSRWLockExclusive(&s->lock);
    int64_t base = origin == STREAM_SEEK_SET ? 0 : origin == STREAM_SEEK_CUR ? s->pos : s->file->size;
    bool valid = move.QuadPart >= -base && move.QuadPart <= INT64_MAX - base;
    if (valid) {
        s->pos = base + move.QuadPart;
        if (out) out->QuadPart = (uint64_t)s->pos;
    }
    ReleaseSRWLockExclusive(&s->lock);
    return valid ? S_OK : STG_E_INVALIDFUNCTION;
}

static HRESULT STDMETHODCALLTYPE stream_stat(IStream *self, STATSTG *stat, DWORD flags) {
    if (!stat) return STG_E_INVALIDPOINTER;
    ClipFile *file = ((ClipStream *)self)->file;
    *stat = (STATSTG){0};
    stat->type = STGTY_STREAM;
    stat->grfMode = STGM_READ | STGM_SHARE_DENY_WRITE;
    stat->cbSize.QuadPart = (uint64_t)file->size;
    if (!(flags & STATFLAG_NONAME)) {
        size_t bytes = (wcslen(file->name) + 1) * sizeof(WCHAR);
        stat->pwcsName = CoTaskMemAlloc(bytes);
        if (!stat->pwcsName) return E_OUTOFMEMORY;
        memcpy(stat->pwcsName, file->name, bytes);
    }
    return S_OK;
}

static HRESULT STDMETHODCALLTYPE stream_clone(IStream *self, IStream **out) {
    if (!out) return E_POINTER;
    ClipStream *s = (ClipStream *)self;
    AcquireSRWLockExclusive(&s->lock);
    int64_t pos = s->pos;
    ReleaseSRWLockExclusive(&s->lock);
    *out = new_stream(s->file, pos);
    return *out ? S_OK : E_OUTOFMEMORY;
}

static HRESULT STDMETHODCALLTYPE stream_write(IStream *self, const void *buf, ULONG len, ULONG *written) {
    (void)self; (void)buf; (void)len;
    if (written) *written = 0;
    return STG_E_ACCESSDENIED;
}

static HRESULT STDMETHODCALLTYPE stream_resize(IStream *self, ULARGE_INTEGER size) {
    (void)self; (void)size;
    return STG_E_ACCESSDENIED;
}

static HRESULT STDMETHODCALLTYPE stream_copy(IStream *self, IStream *dst, ULARGE_INTEGER n,
                                              ULARGE_INTEGER *read, ULARGE_INTEGER *written) {
    (void)self; (void)dst; (void)n; (void)read; (void)written;
    return E_NOTIMPL;
}

static HRESULT STDMETHODCALLTYPE stream_commit(IStream *self, DWORD flags) {
    (void)self; (void)flags;
    return STG_E_ACCESSDENIED;
}

static HRESULT STDMETHODCALLTYPE stream_revert(IStream *self) {
    (void)self;
    return E_NOTIMPL;
}

static HRESULT STDMETHODCALLTYPE stream_region(IStream *self, ULARGE_INTEGER off, ULARGE_INTEGER len, DWORD kind) {
    (void)self; (void)off; (void)len; (void)kind;
    return E_NOTIMPL;
}

static IStream *new_stream(ClipFile *file, int64_t pos) {
    static IStreamVtbl methods = {
        stream_query, stream_add, stream_release, stream_read, stream_write, stream_seek,
        stream_resize, stream_copy, stream_commit, stream_revert, stream_region, stream_region,
        stream_stat, stream_clone
    };
    ClipStream *s = calloc(1, sizeof(*s));
    if (!s) return NULL;
    s->iface.lpVtbl = &methods;
    s->refs = 1;
    InitializeSRWLock(&s->lock);
    InterlockedIncrement(&file->refs);
    s->file = file;
    s->pos = pos;
    return &s->iface;
}

static bool open_reader(ClipFile *file, IMFAttributes *attrs, IMFSourceReader **reader) {
    IStream *stream = new_stream(file, 0);
    if (!stream) return false;
    IMFByteStream *bytes = NULL;
    IMFAttributes *meta = NULL;
    bool ok = SUCCEEDED(MFCreateMFByteStreamOnStream(stream, &bytes)) &&
              SUCCEEDED(IMFByteStream_QueryInterface(bytes, &IID_IMFAttributes, (void **)&meta)) &&
              SUCCEEDED(IMFAttributes_SetString(meta, &MF_BYTESTREAM_ORIGIN_NAME, file->name)) &&
              SUCCEEDED(IMFAttributes_SetString(meta, &MF_BYTESTREAM_CONTENT_TYPE, file->mime)) &&
              SUCCEEDED(MFCreateSourceReaderFromByteStream(bytes, attrs, reader));
    if (meta) IMFAttributes_Release(meta);
    if (bytes) IMFByteStream_Release(bytes);
    IStream_Release(stream);
    return ok;
}

// One outstanding read per track. MF owns a callback reference while the
// read is pending; a late completion never touches a released clip or TLS.
typedef struct {
    IMFSourceReaderCallback iface;
    LONG refs;
    HANDLE ready;
    HRESULT status;
    DWORD flags;
    LONGLONG pts;
    IMFSample *sample;
} Completion;

static ULONG STDMETHODCALLTYPE retain(IMFSourceReaderCallback *self) {
    return (ULONG)InterlockedIncrement(&((Completion *)self)->refs);
}

static ULONG STDMETHODCALLTYPE drop(IMFSourceReaderCallback *self) {
    Completion *r = (Completion *)self;
    ULONG n = (ULONG)InterlockedDecrement(&r->refs);
    if (!n) {
        if (r->sample) IMFSample_Release(r->sample);
        if (r->ready) CloseHandle(r->ready);
        free(r);
    }
    return n;
}

static HRESULT STDMETHODCALLTYPE query(IMFSourceReaderCallback *self, REFIID iid, void **out) {
    if (!out) return E_POINTER;
    *out = NULL;
    if (!IsEqualIID(iid, &IID_IUnknown) && !IsEqualIID(iid, &IID_IMFSourceReaderCallback)) return E_NOINTERFACE;
    retain(self);
    *out = self;
    return S_OK;
}

static HRESULT STDMETHODCALLTYPE complete(IMFSourceReaderCallback *self, HRESULT hr, DWORD stream,
                                          DWORD flags, LONGLONG pts, IMFSample *sample) {
    (void)stream;
    Completion *r = (Completion *)self;
    if (sample) IMFSample_AddRef(sample);
    r->status = hr;
    r->flags = flags;
    r->pts = pts;
    r->sample = sample;
    SetEvent(r->ready);
    return S_OK;
}

static HRESULT STDMETHODCALLTYPE flushed(IMFSourceReaderCallback *self, DWORD stream) {
    (void)self;
    (void)stream;
    return S_OK;
}

static HRESULT STDMETHODCALLTYPE event(IMFSourceReaderCallback *self, DWORD stream, IMFMediaEvent *e) {
    (void)self;
    (void)stream;
    (void)e;
    return S_OK;
}

static IMFSourceReaderCallbackVtbl callbacks = {query, retain, drop, complete, flushed, event};

typedef struct {
    IMFSourceReader *reader;
    Completion *read;
    IMFSample *next;
    int64_t at, last;
    bool eof;
} Track;
typedef struct {
    UINT w, h, x, y, rows;
    LONG stride;
} Layout;

typedef struct {
    ClipFile *file;
    Track video, audio;
    int64_t length, from, until;
    double speed;
    bool loop, com, mf;
    UINT w, h;
    Layout layout;
    uint64_t token;
    ID3D11Texture2D *image;
    float *pcm;
    int64_t audio_epoch, audio_max;
    uint64_t audio_win_start, audio_win_us;
    unsigned audio_win_steps;
    size_t audio_win_bytes;
} Clip;
static _Thread_local Clip clips[LIMIT];

static void close_track(Track *t) {
    if (t->next) IMFSample_Release(t->next);
    if (t->reader) IMFSourceReader_Release(t->reader);
    if (t->read) drop(&t->read->iface);
}

static void close_clip(Clip *c) {
    if (c->token) blood_dxgi_unbind(c->token);
    if (c->image) ID3D11Texture2D_Release(c->image);
    close_track(&c->audio);
    close_track(&c->video);
    if (c->file) release_file(c->file);
    free(c->pcm);
    if (c->mf) MFShutdown();
    if (c->com) CoUninitialize();
    *c = (Clip){0};
}

void iso_clips_close(void) {
    for (unsigned i=0; i<LIMIT; i++) close_clip(&clips[i]);
    blood_dxgi_free_bank(19000);
}

static bool checked_format(Clip *c, bool video) {
    IMFMediaType *actual = NULL;
    Track *t = video ? &c->video : &c->audio;
    DWORD stream = video ? MF_SOURCE_READER_FIRST_VIDEO_STREAM : MF_SOURCE_READER_FIRST_AUDIO_STREAM;
    if (FAILED(IMFSourceReader_GetCurrentMediaType(t->reader, stream, &actual))) return false;
    bool ok = false;
    GUID sub;
    if (FAILED(IMFMediaType_GetGUID(actual, &MF_MT_SUBTYPE, &sub))) goto done;
    if (video) {
        UINT64 size;
        UINT32 pitch;
        if (!IsEqualGUID(&sub, &MFVideoFormat_RGB32) || FAILED(IMFMediaType_GetUINT64(actual, &MF_MT_FRAME_SIZE, &size))) goto done;
        // The first decode can report a padded coded size (e.g. 180 to
        // 192 lines). Honor the visible aperture instead of scaling padding.
        UINT w = (UINT)(size>>32), h = (UINT)size;
        if (!w || !h || w > 8192 || h > 8192 || (uint64_t)w*h > 16777216) goto done;
        Layout layout = {w, h, 0, 0, h, -(LONG)(4*w)};
        if (SUCCEEDED(IMFMediaType_GetUINT32(actual, &MF_MT_DEFAULT_STRIDE, &pitch))) layout.stride = (LONG)pitch;
        MFVideoArea area;
        UINT32 bytes;
        if (SUCCEEDED(IMFMediaType_GetBlob(actual, &MF_MT_MINIMUM_DISPLAY_APERTURE, (BYTE *)&area, sizeof area, &bytes)) ||
            SUCCEEDED(IMFMediaType_GetBlob(actual, &MF_MT_GEOMETRIC_APERTURE, (BYTE *)&area, sizeof area, &bytes))) {
            if (bytes != sizeof area || area.OffsetX.value < 0 || area.OffsetY.value < 0 ||
                area.Area.cx < 1 || area.Area.cy < 1) goto done;
            layout.x = (UINT)area.OffsetX.value;
            layout.y = (UINT)area.OffsetY.value;
            layout.w = (UINT)area.Area.cx;
            layout.h = (UINT)area.Area.cy;
            if (layout.x+layout.w > w || layout.y+layout.h > h) goto done;
        }
        c->layout = layout;
    } else {
        UINT32 rate, channels;
        if (!IsEqualGUID(&sub, &MFAudioFormat_Float) ||
            FAILED(IMFMediaType_GetUINT32(actual, &MF_MT_AUDIO_SAMPLES_PER_SECOND, &rate)) || rate != 48000 ||
            FAILED(IMFMediaType_GetUINT32(actual, &MF_MT_AUDIO_NUM_CHANNELS, &channels)) || channels != 2) goto done;
    }
    ok = true;
done:
    IMFMediaType_Release(actual);
    return ok;
}

static bool open_track(Clip *c, bool video) {
    Track *t = video ? &c->video : &c->audio;
    DWORD stream = video ? MF_SOURCE_READER_FIRST_VIDEO_STREAM : MF_SOURCE_READER_FIRST_AUDIO_STREAM;
    IMFAttributes *attrs = NULL;
    IMFMediaType *type = NULL;
    PROPVARIANT length = {0};
    bool ok = false;
    t->last = -1;
    t->read = calloc(1, sizeof(*t->read));
    if (!t->read) return false;
    t->read->iface.lpVtbl = &callbacks;
    t->read->refs = 1;
    t->read->ready = CreateEventW(NULL, FALSE, FALSE, NULL);
    if (!t->read->ready || FAILED(MFCreateAttributes(&attrs, 3)) ||
        FAILED(IMFAttributes_SetUnknown(attrs, &MF_SOURCE_READER_ASYNC_CALLBACK, (IUnknown *)&t->read->iface)) ||
        FAILED(IMFAttributes_SetUINT32(attrs, &MF_READWRITE_ENABLE_HARDWARE_TRANSFORMS, TRUE)) ||
        (video && FAILED(IMFAttributes_SetUINT32(attrs, &MF_SOURCE_READER_ENABLE_VIDEO_PROCESSING, TRUE))) ||
        !open_reader(c->file, attrs, &t->reader) ||
        FAILED(IMFSourceReader_SetStreamSelection(t->reader, MF_SOURCE_READER_ALL_STREAMS, FALSE)) ||
        FAILED(IMFSourceReader_SetStreamSelection(t->reader, stream, TRUE)) ||
        FAILED(IMFSourceReader_GetPresentationAttribute(t->reader, MF_SOURCE_READER_MEDIASOURCE, &MF_PD_DURATION, &length)) ||
        length.vt != VT_UI8 || !length.uhVal.QuadPart || length.uhVal.QuadPart > (INT64_MAX-5000000)/48000 ||
        FAILED(MFCreateMediaType(&type))) goto done;
    c->length = (int64_t)((length.uhVal.QuadPart*48000+5000000)/10000000);
    if (!c->length || FAILED(IMFMediaType_SetGUID(type, &MF_MT_MAJOR_TYPE, video ? &MFMediaType_Video : &MFMediaType_Audio)) ||
        FAILED(IMFMediaType_SetGUID(type, &MF_MT_SUBTYPE, video ? &MFVideoFormat_RGB32 : &MFAudioFormat_Float))) goto done;
    if (!video) {
        if (FAILED(IMFMediaType_SetUINT32(type, &MF_MT_AUDIO_NUM_CHANNELS, 2)) ||
            FAILED(IMFMediaType_SetUINT32(type, &MF_MT_AUDIO_SAMPLES_PER_SECOND, 48000)) ||
            FAILED(IMFMediaType_SetUINT32(type, &MF_MT_AUDIO_BITS_PER_SAMPLE, 32)) ||
            FAILED(IMFMediaType_SetUINT32(type, &MF_MT_AUDIO_BLOCK_ALIGNMENT, 8)) ||
            FAILED(IMFMediaType_SetUINT32(type, &MF_MT_AUDIO_AVG_BYTES_PER_SECOND, 384000))) goto done;
    }
    if (FAILED(IMFSourceReader_SetCurrentMediaType(t->reader, stream, NULL, type)) || !checked_format(c, video)) goto done;
    if (!video && !(c->pcm = calloc(CACHE, 2*sizeof(float)))) goto done;
    ok = true;
done:
    PropVariantClear(&length);
    if (attrs) IMFAttributes_Release(attrs);
    if (type) IMFMediaType_Release(type);
    return ok;
}

static bool upload_bgra(Clip *c, const BYTE *pixels, UINT w, UINT h) {
    ID3D11Device *dev;
    ID3D11DeviceContext *ctx;
    if (blood_dxgi_acquire(0, &dev, &ctx)) return false;
    D3D11_TEXTURE2D_DESC desc = {w, h, 1, 1, DXGI_FORMAT_B8G8R8A8_UNORM, {1,0},
        D3D11_USAGE_IMMUTABLE, D3D11_BIND_SHADER_RESOURCE, 0, 0};
    D3D11_SUBRESOURCE_DATA data = {pixels, 4*w, 0};
    ID3D11Texture2D *tex = NULL;
    bool ok = SUCCEEDED(ID3D11Device_CreateTexture2D(dev, &desc, &data, &tex));
    blood_dxgi_release();
    if (ok) {
        if (c->image) ID3D11Texture2D_Release(c->image);
        c->image = tex;
        c->w = w;
        c->h = h;
    }
    return ok;
}

extern bool iso_still_valid(const uint8_t *, size_t, bool, uint32_t, uint32_t);

static bool open_still(Clip *c, bool png) {
    if (c->file->size <= 0 || c->file->size > STILL_MAX_BYTES) return false;
    DWORD size = (DWORD)c->file->size, got = 0;
    BYTE *bytes = malloc(size), *pixels = NULL;
    IWICImagingFactory *factory = NULL;
    IWICStream *stream = NULL;
    IWICBitmapDecoder *decoder = NULL;
    IWICBitmapFrameDecode *frame = NULL;
    IWICFormatConverter *converter = NULL;
    GUID format;
    UINT w, h;
    uint32_t width, height;
    bool ok = false;
    if (!bytes || !ReadFile(c->file->handle, bytes, size, &got, NULL) || got != size ||
        !still_dimensions(bytes, size, png, &width, &height) ||
        !iso_still_valid(bytes, size, png, width, height) ||
        FAILED(CoCreateInstance(&CLSID_WICImagingFactory, NULL, CLSCTX_INPROC_SERVER,
                                &IID_IWICImagingFactory, (void **)&factory)) ||
        FAILED(IWICImagingFactory_CreateStream(factory, &stream)) ||
        FAILED(IWICStream_InitializeFromMemory(stream, bytes, size)) ||
        FAILED(IWICImagingFactory_CreateDecoderFromStream(factory, (IStream *)stream, NULL,
                                                          WICDecodeMetadataCacheOnDemand, &decoder)) ||
        FAILED(IWICBitmapDecoder_GetContainerFormat(decoder, &format)) ||
        !IsEqualGUID(&format, (png ? &GUID_ContainerFormatPng : &GUID_ContainerFormatJpeg)) ||
        FAILED(IWICBitmapDecoder_GetFrame(decoder, 0, &frame)) ||
        FAILED(IWICBitmapFrameDecode_GetSize(frame, &w, &h)) || w != width || h != height ||
        FAILED(IWICImagingFactory_CreateFormatConverter(factory, &converter)) ||
        FAILED(IWICFormatConverter_Initialize(converter, (IWICBitmapSource *)frame, &GUID_WICPixelFormat32bppBGRA,
                                              WICBitmapDitherTypeNone, NULL, 0.0, WICBitmapPaletteTypeCustom))) goto done;
    pixels = malloc((size_t)w * h * 4);
    if (pixels && SUCCEEDED(IWICFormatConverter_CopyPixels(converter, NULL, 4*w, 4*w*h, pixels)))
        ok = upload_bgra(c, pixels, w, h);
done:
    if (converter) IWICFormatConverter_Release(converter);
    if (frame) IWICBitmapFrameDecode_Release(frame);
    if (decoder) IWICBitmapDecoder_Release(decoder);
    if (stream) IWICStream_Release(stream);
    if (factory) IWICImagingFactory_Release(factory);
    free(pixels);
    free(bytes);
    return ok;
}

bool iso_clip_open(uint32_t i, const char *src, size_t n, double speed, bool loop, bool audio) {
    WCHAR path[4096];
    if (i >= LIMIT) return false;
    if (n == 0) { close_clip(&clips[i]); return false; }
    if (!src || n < 4 || n > 16384 || memchr(src, 0, n) ||
        !(speed > 0 && speed <= 8)) return false;
    int len = MultiByteToWideChar(CP_UTF8, MB_ERR_INVALID_CHARS, src, (int)n, path, ARRAYSIZE(path)-1);
    if (len < 4 || path[1] != ':' || (path[2] != '\\' && path[2] != '/')) return false;
    path[len] = 0;
    const WCHAR *ext = wcsrchr(path, '.');
    if (!ext || wcschr(path+2, ':') || !local_drive(path)) return false;
    bool wav = !_wcsicmp(ext, L".wav");
    bool png = !_wcsicmp(ext, L".png");
    bool still = png || !_wcsicmp(ext, L".jpg") || !_wcsicmp(ext, L".jpeg");
    const WCHAR *name, *mime;
    if (still && !audio) { name = NULL; mime = NULL; }
    else if (wav && audio) { name = L"clip.wav"; mime = L"audio/wav"; }
    else if (!_wcsicmp(ext, L".mp4")) { name = L"clip.mp4"; mime = L"video/mp4"; }
    else if (!_wcsicmp(ext, L".mov")) { name = L"clip.mov"; mime = L"video/quicktime"; }
    else if (!_wcsicmp(ext, L".m4v")) { name = L"clip.m4v"; mime = L"video/mp4"; }
    else return false;
    Clip *c = &clips[i];
    close_clip(c);
    c->file = open_file(path, name, mime);
    if (!c->file) return false;
    HRESULT hr = CoInitializeEx(NULL, COINIT_MULTITHREADED);
    if (FAILED(hr) && hr != RPC_E_CHANGED_MODE) {
        close_clip(c);
        return false;
    }
    c->com = SUCCEEDED(hr);
    if (still) {
        bool ok = open_still(c, png);
        release_file(c->file);
        c->file = NULL;
        if (!ok) close_clip(c);
        return ok;
    }
    c->mf = SUCCEEDED(MFStartup(MF_VERSION, MFSTARTUP_FULL));
    c->speed = speed;
    c->loop = loop;
    c->audio_max = -1;
    if (!c->mf || (!wav && !open_track(c, true)) || (audio && !open_track(c, false))) {
        close_clip(c);
        return false;
    }
    return true;
}

static bool seek(Track *t, int64_t pos) {
    PROPVARIANT v = {0};
    v.vt = VT_I8;
    v.hVal.QuadPart = pos*10000000/48000;
    if (t->next) IMFSample_Release(t->next);
    t->next = NULL;
    t->eof = false;
    return SUCCEEDED(IMFSourceReader_SetCurrentPosition(t->reader, &GUID_NULL, &v));
}

static bool pull(Clip *c, Track *t, DWORD stream, uint64_t deadline_us) {
    for (int k=0; k<16 && !t->eof && !t->next; k++) {
        // Synchronous ReadSample can wait forever on the media thread.
        // A missed completion must unwind the take so stop can finish.
        uint64_t now = clip_now_us();
        if (now >= deadline_us) return false;
        uint64_t rem_ms = (deadline_us - now + 999u) / 1000u;
        DWORD wait_ms = rem_ms > 1000u ? 1000u : (DWORD)rem_ms;
        Completion *r = t->read;
        if (FAILED(IMFSourceReader_ReadSample(t->reader, stream, 0, NULL, NULL, NULL, NULL)) ||
            WaitForSingleObject(r->ready, wait_ms) != WAIT_OBJECT_0 || FAILED(r->status)) return false;
        DWORD flags = r->flags;
        LONGLONG pts = r->pts;
        t->next = r->sample;
        r->sample = NULL;
        if ((flags & MF_SOURCE_READERF_ERROR) ||
            ((flags & MF_SOURCE_READERF_CURRENTMEDIATYPECHANGED) && !checked_format(c, t == &c->video)) ||
            pts < -100000000 || pts > (INT64_MAX-5000000)/48000) return false;
        t->eof = (flags & MF_SOURCE_READERF_ENDOFSTREAM) != 0;
        t->at = (pts*48000+5000000)/10000000;
    }
    return t->next || t->eof;
}

static void advance(Track *t) {
    IMFSample_Release(t->next);
    t->next = NULL;
}

// MF RGB32 is BGRX. Normalize bottom-up DIBs, padding and the undefined
// alpha byte before handing an immutable frame to the compositor.
static bool upload(Clip *c, IMFSample *sample, Layout src) {
    IMFMediaBuffer *buf = NULL;
    IMF2DBuffer2 *plane = NULL;
    BYTE *top = NULL, *base = NULL, *pixels = NULL;
    LONG stride = src.stride;
    DWORD len = 0;
    bool ok = false, locked = false;
    if (FAILED(IMFSample_ConvertToContiguousBuffer(sample, &buf))) return false;
    if (SUCCEEDED(IMFMediaBuffer_QueryInterface(buf, &IID_IMF2DBuffer2, (void **)&plane))) {
        if (FAILED(IMF2DBuffer2_Lock2DSize(plane, MF2DBuffer_LockFlags_Read, &top, &stride, &base, &len))) goto done;
        locked = true;
    } else {
        if (FAILED(IMFMediaBuffer_Lock(buf, &base, NULL, &len))) goto done;
        locked = true;
        if (llabs((long long)stride)*src.rows > len) goto done;
        top = stride < 0 ? base-(ptrdiff_t)(src.rows-1)*stride : base;
    }
    if (!base || !top || (uintptr_t)top < (uintptr_t)base ||
        (uintptr_t)top-(uintptr_t)base >= len || llabs((long long)stride) < 4*(src.x+src.w) ||
        llabs((long long)stride) > 65536) goto done;
    int64_t first = (int64_t)((uintptr_t)top-(uintptr_t)base)+(int64_t)src.y*stride+src.x*4;
    int64_t last = first+(int64_t)(src.h-1)*stride;
    if (min(first,last) < 0 || max(first,last)+4*src.w > len) goto done;
    pixels = malloc((size_t)src.w*src.h*4);
    if (!pixels) goto done;
    for (UINT y=0; y<src.h; y++) {
        BYTE *row = pixels+(size_t)y*src.w*4;
        memcpy(row, base+first+(ptrdiff_t)y*stride, (size_t)src.w*4);
        for (UINT x=0; x<src.w; x++) row[x*4+3] = 255;
    }
    ok = upload_bgra(c, pixels, src.w, src.h);
done:
    if (locked && plane) IMF2DBuffer2_Unlock2D(plane);
    else if (locked) IMFMediaBuffer_Unlock(buf);
    if (plane) IMF2DBuffer2_Release(plane);
    IMFMediaBuffer_Release(buf);
    free(pixels);
    return ok;
}

static bool bind_image(Clip *c, uint64_t token, UINT *w, UINT *h) {
    if (!c->image) return false;
    if (c->token) blood_dxgi_unbind(c->token);
    c->token = 0;
    if (blood_dxgi_bind_external(token, c->image)) return false;
    c->token = token;
    *w = c->w;
    *h = c->h;
    return true;
}

bool iso_clip_frame(uint32_t i, uint64_t token, uint64_t slot, UINT fps, UINT *w, UINT *h) {
    if (i >= LIMIT || !fps || !w || !h || slot > UINT32_MAX) return false;
    Clip *c = &clips[i];
    Track *t = &c->video;
    if (!t->reader) return bind_image(c, token, w, h);
    int64_t pos = (int64_t)((slot+0.5)*48000*c->speed/fps);
    pos = c->loop ? pos%c->length : min(pos,c->length-1);
    if (pos < t->last || pos - t->last > 48000) {
        if (!seek(t, pos)) return false;
        // Do not hold the last frame of a prior loop during decoder preroll.
        if (c->image) ID3D11Texture2D_Release(c->image);
        c->image = NULL;
    }
    t->last = pos;
    // Let ordinary advancing catch-up behave as in base; cap only non-advancing
    // or overly dense pictures and hold the current picture when hit.
    uint64_t hard_deadline = clip_now_us() + CLIP_HARD_WAIT_US;
    unsigned excess_steps = 0;
    size_t excess_bytes = 0;
    uint64_t excess_us = 0;
    bool has_max_pts = false;
    int64_t max_pts = 0;
    IMFSample *best = NULL;
    Layout layout = {0};
    bool ok = true;
    for (int k = 0; k < 256; k++) {
        uint64_t t0 = clip_now_us();
        if (!pull(c, t, MF_SOURCE_READER_FIRST_VIDEO_STREAM, hard_deadline)) { ok = false; break; }
        uint64_t t1 = clip_now_us();
        if (!t->next || (t->at > pos && (best || c->image))) break;
        bool advancing = !has_max_pts || t->at >= max_pts + CLIP_VIDEO_MIN_STEP;
        if (!advancing && (best || c->image) &&
            (excess_steps >= CLIP_VIDEO_EXCESS_STEPS ||
             excess_bytes >= CLIP_VIDEO_EXCESS_BYTES ||
             excess_us >= CLIP_VIDEO_EXCESS_US)) {
            break;
        }
        int64_t accepted_pts = t->at;
        if (best) IMFSample_Release(best);
        best = t->next;
        layout = c->layout;
        t->next = NULL;
        size_t frame_bytes = (size_t)layout.w * (size_t)layout.h * 4u;
        if (advancing) {
            max_pts = accepted_pts;
            has_max_pts = true;
        } else {
            excess_steps++;
            excess_bytes += frame_bytes;
            if (t1 > t0) excess_us += t1 - t0;
        }
    }
    if (ok && best) ok = upload(c, best, layout);
    if (best) IMFSample_Release(best);
    return ok && bind_image(c, token, w, h);
}

static void pcm_zero_range(Clip *c, int64_t from, int64_t to) {
    if (!c->pcm || to <= from) return;
    int64_t start = from;
    if (to - start > CACHE) start = to - CACHE;
    for (int64_t p = start; p < to; p++) {
        size_t idx = (size_t)((uint64_t)p % CACHE) * 2u;
        c->pcm[idx] = 0.0f;
        c->pcm[idx + 1u] = 0.0f;
    }
    if (c->until <= c->from || start > c->until) {
        c->from = start;
        c->until = to;
    } else {
        if (to > c->until) c->until = to;
        if (c->until - c->from > CACHE) c->from = c->until - CACHE;
    }
}

static void pcm_append_stereo(Clip *c, int64_t u_base, const BYTE *src, int64_t src_off, int64_t count) {
    if (!c->pcm || !src || count <= 0) return;
    int64_t u_end = u_base + count;
    if (c->until > c->from && u_base > c->until) {
        if (u_base - c->until <= CACHE / 2) {
            pcm_zero_range(c, c->until, u_base);
        } else {
            c->from = u_base;
            c->until = u_base;
        }
    }
    int64_t start = u_base;
    if (u_end - start > CACHE) start = u_end - CACHE;
    for (int64_t j = start; j < u_end; j++) {
        memcpy(&c->pcm[2 * ((uint64_t)j % CACHE)], src + (src_off + (j - u_base)) * 8, 8);
    }
    if (c->until <= c->from) {
        c->from = start;
        c->until = u_end;
    } else {
        if (start < c->from) c->from = start;
        if (u_end > c->until) c->until = u_end;
        if (c->until - c->from > CACHE) c->from = c->until - CACHE;
    }
}

static bool fill(Clip *c, int64_t raw_pos, uint64_t hard_deadline, bool *discard_exhausted) {
    Track *t = &c->audio;
    int64_t target_epoch = c->loop ? (raw_pos / c->length) : 0;
    int64_t file_pos = c->loop ? (raw_pos % c->length) : raw_pos;

    if (target_epoch > c->audio_epoch) {
        if (c->until > c->from && target_epoch == c->audio_epoch + 1) {
            int64_t boundary = target_epoch * c->length;
            if (boundary > c->until && boundary - c->until <= CACHE / 2) {
                pcm_zero_range(c, c->until, boundary);
            }
        }
        c->audio_epoch = target_epoch;
        if (!seek(t, file_pos)) return false;
    }

    for (;;) {
        uint64_t t0 = clip_now_us();
        if (!pull(c, t, MF_SOURCE_READER_FIRST_AUDIO_STREAM, hard_deadline)) return false;
        uint64_t t1 = clip_now_us();
        if (!t->next) return true;
        int64_t u_base = c->audio_epoch * c->length + t->at;
        if (c->loop && u_base >= (c->audio_epoch + 1) * c->length) {
            advance(t);
            return true;
        }
        if (raw_pos < u_base) return true;

        IMFMediaBuffer *buf = NULL;
        if (FAILED(IMFSample_ConvertToContiguousBuffer(t->next, &buf))) return false;
        BYTE *p = NULL;
        DWORD len = 0;
        HRESULT hr = IMFMediaBuffer_Lock(buf, &p, NULL, &len);
        bool ok = SUCCEEDED(hr) && len && len%8 == 0 && len <= 16*1024*1024;
        int64_t u_end = u_base + (int64_t)(len / 8);
        if (c->loop && u_end > (c->audio_epoch + 1) * c->length) u_end = (c->audio_epoch + 1) * c->length;
        if (ok) {
            if (raw_pos < u_end) {
                int64_t fill_from = (c->until > c->from && c->until > u_base && c->until <= raw_pos) ? c->until : u_base;
                int64_t fill_to = u_end;
                if (fill_to - fill_from > CACHE / 2) {
                    fill_to = raw_pos + 16384;
                    if (fill_to > u_end) fill_to = u_end;
                    if (fill_to - fill_from > CACHE / 2) fill_from = fill_to - CACHE / 2;
                }
                pcm_append_stereo(c, fill_from, p, fill_from - u_base, fill_to - fill_from);
            } else if (u_end > c->until && raw_pos - u_end < CACHE) {
                int64_t slice_from = (c->until > u_base && c->until < u_end) ? c->until : u_base;
                if (u_end - slice_from > CACHE / 2) slice_from = u_end - CACHE / 2;
                pcm_append_stereo(c, slice_from, p, slice_from - u_base, u_end - slice_from);
            }
        }
        if (SUCCEEDED(hr)) IMFMediaBuffer_Unlock(buf);
        IMFMediaBuffer_Release(buf);
        if (!ok) return false;
        if (raw_pos >= u_end || c->until >= u_end) advance(t);
        if (raw_pos < u_end) return true;
        // Charge the discard budget only for packets wholly before raw_pos.
        if (t1 > t0) c->audio_win_us += t1 - t0;
        c->audio_win_steps++;
        c->audio_win_bytes += len;
        if (*discard_exhausted ||
            c->audio_win_steps >= CLIP_AUDIO_WIN_MAX_STEPS ||
            c->audio_win_bytes >= CLIP_AUDIO_WIN_MAX_BYTES ||
            c->audio_win_us >= CLIP_AUDIO_WIN_MAX_US) {
            *discard_exhausted = true;
            return true;
        }
    }
}

// The graph uses two planes, the decoder produces interleaved stereo.
bool iso_clip_pcm(uint32_t i, uint64_t start, float *out, size_t n) {
    if (i >= LIMIT || !out || n != 256 || !clips[i].audio.reader || start > UINT64_C(1000000000000)) return false;
    Clip *c = &clips[i];
    // Charge the discard budget only for packets wholly before the requested sample.
    uint64_t call_start = clip_now_us();
    if (c->audio_win_start == 0 || call_start < c->audio_win_start ||
        call_start - c->audio_win_start >= CLIP_AUDIO_WIN_US) {
        c->audio_win_start = call_start;
        c->audio_win_us = 0;
        c->audio_win_steps = 0;
        c->audio_win_bytes = 0;
    }
    uint64_t hard_deadline = call_start + CLIP_HARD_WAIT_US;
    bool discard_exhausted = (c->audio_win_steps >= CLIP_AUDIO_WIN_MAX_STEPS ||
                              c->audio_win_bytes >= CLIP_AUDIO_WIN_MAX_BYTES ||
                              c->audio_win_us >= CLIP_AUDIO_WIN_MAX_US);
    for (size_t j=0; j<128; j++) {
        int64_t raw_pos = (int64_t)((start+j)*c->speed);
        if (!c->loop && raw_pos >= c->length) {
            out[j] = 0;
            out[128 + j] = 0;
            continue;
        }
        if (raw_pos < c->from || raw_pos >= c->until) {
            if (c->audio_max >= 0 && raw_pos < c->audio_max) {
                if (c->audio_max - raw_pos <= CACHE) {
                    out[j] = 0;
                    out[128 + j] = 0;
                    continue;
                }
                int64_t target_epoch = c->loop ? (raw_pos / c->length) : 0;
                int64_t file_pos = c->loop ? (raw_pos % c->length) : raw_pos;
                c->from = c->until = raw_pos;
                c->audio_epoch = target_epoch;
                c->audio_max = raw_pos;
                if (!seek(&c->audio, file_pos)) return false;
            }
            if (raw_pos > c->audio_max) c->audio_max = raw_pos;
            if (!discard_exhausted && !fill(c, raw_pos, hard_deadline, &discard_exhausted)) return false;
        }
        for (unsigned ch=0; ch<2; ch++) {
            float value = raw_pos >= c->from && raw_pos < c->until ? c->pcm[2*((uint64_t)raw_pos%CACHE)+ch] : 0;
            out[ch*128+j] = isfinite(value) ? value : 0;
        }
    }
    return true;
}

// --- Atomic no-follow picture file handles & immutable D3D11 still textures ---
enum { PIC_FILE_SLOTS = 16, STILL_POOL_SLOTS = 384, STILL_BIND_SLOTS = 256 };

static SRWLOCK pic_file_lock = SRWLOCK_INIT;
static HANDLE pic_handles[PIC_FILE_SLOTS];

int64_t iso_picture_open(const uint8_t *path, size_t n, uint64_t max_bytes, uint64_t *size) {
    WCHAR wpath[4096];
    if (!path || n < 4 || n > 16384 || memchr(path, 0, n) || !size) return -1;
    int len = MultiByteToWideChar(CP_UTF8, MB_ERR_INVALID_CHARS, (const char *)path, (int)n, wpath, ARRAYSIZE(wpath) - 1);
    if (len < 4 || wpath[1] != ':' || (wpath[2] != '\\' && wpath[2] != '/')) return -1;
    wpath[len] = 0;
    if (wcschr(wpath + 2, ':') || !local_drive(wpath)) return -1;
    ClipFile *file = open_file(wpath, NULL, NULL);
    if (!file) return -1;
    if (file->size < 0 || (uint64_t)file->size > max_bytes) {
        release_file(file);
        return -1;
    }
    HANDLE h = file->handle;
    uint64_t fsize = (uint64_t)file->size;
    free(file);
    int64_t handle = -1;
    AcquireSRWLockExclusive(&pic_file_lock);
    for (unsigned i = 0; i < PIC_FILE_SLOTS; ++i) {
        if (!pic_handles[i]) {
            pic_handles[i] = h;
            handle = (int64_t)(i + 1u);
            break;
        }
    }
    ReleaseSRWLockExclusive(&pic_file_lock);
    if (handle < 0) { CloseHandle(h); return -1; }
    *size = fsize;
    return handle;
}

int64_t iso_picture_read(int64_t handle, uint8_t *dst, size_t n) {
    if (handle < 1 || handle > PIC_FILE_SLOTS || (!dst && n)) return -1;
    AcquireSRWLockShared(&pic_file_lock);
    HANDLE h = pic_handles[handle - 1];
    ReleaseSRWLockShared(&pic_file_lock);
    if (!h) return -1;
    if (!n) return 0;
    DWORD want = n > (1u << 24) ? (1u << 24) : (DWORD)n;
    DWORD got = 0;
    if (!ReadFile(h, dst, want, &got, NULL)) return -1;
    return (int64_t)got;
}

void iso_picture_close(int64_t handle) {
    if (handle < 1 || handle > PIC_FILE_SLOTS) return;
    AcquireSRWLockExclusive(&pic_file_lock);
    HANDLE h = pic_handles[handle - 1];
    pic_handles[handle - 1] = NULL;
    ReleaseSRWLockExclusive(&pic_file_lock);
    if (h) CloseHandle(h);
}

typedef struct {
    uint64_t id;
    ID3D11Texture2D *tex;
    uint32_t w, h;
} StillSlot;

static SRWLOCK still_lock = SRWLOCK_INIT;
static StillSlot still_pool[STILL_POOL_SLOTS];
static uint64_t still_seq = 0;
static _Thread_local uint64_t still_bound[STILL_BIND_SLOTS];

uint64_t iso_still_stage(const uint8_t *pixels, size_t count, uint32_t w, uint32_t h, bool cacheable) {
    (void)cacheable;
    if (!pixels || !w || !h || w > 8192 || h > 8192 || (uint64_t)w * h > 67108864 ||
        count != (size_t)w * h * 4u) return 0;
    ID3D11Device *dev = NULL;
    ID3D11DeviceContext *ctx = NULL;
    if (blood_dxgi_acquire(0, &dev, &ctx)) return 0;
    D3D11_TEXTURE2D_DESC desc = {w, h, 1, 1, DXGI_FORMAT_B8G8R8A8_UNORM, {1, 0},
        D3D11_USAGE_IMMUTABLE, D3D11_BIND_SHADER_RESOURCE, 0, 0};
    D3D11_SUBRESOURCE_DATA data = {pixels, 4u * w, 0};
    ID3D11Texture2D *tex = NULL;
    bool ok = SUCCEEDED(ID3D11Device_CreateTexture2D(dev, &desc, &data, &tex)) && tex;
    blood_dxgi_release();
    if (!ok) return 0;
    uint64_t id = 0;
    AcquireSRWLockExclusive(&still_lock);
    for (unsigned i = 0; i < STILL_POOL_SLOTS; ++i) {
        if (!still_pool[i].id) {
            still_seq += 1u;
            id = (still_seq << 8) | (uint64_t)(i + 1u);
            still_pool[i] = (StillSlot){ id, tex, w, h };
            break;
        }
    }
    ReleaseSRWLockExclusive(&still_lock);
    if (!id) ID3D11Texture2D_Release(tex);
    return id;
}

bool iso_still_bind(uint32_t slot, uint64_t still_id, uint64_t token, uint32_t *w, uint32_t *h) {
    if (slot == UINT32_MAX) {
        for (unsigned i = 0; i < STILL_BIND_SLOTS; ++i) {
            if (still_bound[i]) {
                (void)blood_dxgi_unbind(still_bound[i]);
                still_bound[i] = 0;
            }
        }
        (void)blood_dxgi_free_bank(19170);
        (void)blood_dxgi_free_bank(19200);
        (void)blood_dxgi_free_bank(19201);
        return true;
    }
    if (slot >= STILL_BIND_SLOTS) return false;
    if (still_bound[slot]) {
        (void)blood_dxgi_unbind(still_bound[slot]);
        still_bound[slot] = 0;
    }
    if (!still_id) return true;
    if (!token || !w || !h) return false;
    unsigned idx = (unsigned)((still_id & 0xffu) - 1u);
    if (idx >= STILL_POOL_SLOTS) return false;
    ID3D11Texture2D *tex = NULL;
    uint32_t sw = 0, sh = 0;
    AcquireSRWLockShared(&still_lock);
    if (still_pool[idx].id == still_id && still_pool[idx].tex) {
        tex = still_pool[idx].tex;
        ID3D11Texture2D_AddRef(tex);
        sw = still_pool[idx].w;
        sh = still_pool[idx].h;
    }
    ReleaseSRWLockShared(&still_lock);
    if (!tex) return false;
    int32_t rc = blood_dxgi_bind_external(token, tex);
    ID3D11Texture2D_Release(tex);
    if (rc != 0) return false;
    still_bound[slot] = token;
    *w = sw;
    *h = sh;
    return true;
}

void iso_still_drop(uint64_t still_id) {
    if (!still_id) return;
    unsigned idx = (unsigned)((still_id & 0xffu) - 1u);
    if (idx >= STILL_POOL_SLOTS) return;
    ID3D11Texture2D *tex = NULL;
    AcquireSRWLockExclusive(&still_lock);
    if (still_pool[idx].id == still_id) {
        tex = still_pool[idx].tex;
        still_pool[idx] = (StillSlot){0};
    }
    ReleaseSRWLockExclusive(&still_lock);
    if (tex) ID3D11Texture2D_Release(tex);
}

// --- Out-of-process `--svg-render` child runner (Windows) ---
// Job Object memory cap (768 MiB) + KILL_ON_JOB_CLOSE, explicit PROC_THREAD_ATTRIBUTE_HANDLE_LIST,
// 1 MiB overlapped named reply pipe (wakes immediately on data; zero 10 ms sleeps per chunk),
// SystemRoot passed in minimal environment, 5 s wall-clock timeout, instant TerminateJobObject on Stop.

enum {
    SVG_PROC_SLOTS = 8,
    SVG_MAX_INPUT = 16u * 1024u * 1024u,
    SVG_WALL_MS = 5000ULL,
    SVG_MAX_MEM = 768ULL * 1024ULL * 1024ULL,
    SVG_REPLY_PIPE_BUF = 1024u * 1024u,
};

static volatile LONG svg_pipe_seq = 0;

typedef struct {
    HANDLE wr;
    uint8_t *buf;
    size_t len;
} SvgFeedArgs;

static DWORD WINAPI svg_feed_thread(LPVOID param) {
    SvgFeedArgs *a = (SvgFeedArgs *)param;
    size_t off = 0;
    while (off < a->len) {
        DWORD chunk = (DWORD)((a->len - off) > 65536u ? 65536u : (a->len - off));
        DWORD written = 0;
        if (!WriteFile(a->wr, a->buf + off, chunk, &written, NULL) || written == 0) break;
        off += (size_t)written;
    }
    CloseHandle(a->wr);
    free(a->buf);
    free(a);
    return 0;
}

typedef struct {
    bool in_use;
    HANDLE job;
    HANDLE proc;
    HANDLE out_rd;
    HANDLE ev;
    HANDLE feeder;
    OVERLAPPED ov;
    bool read_pending;
    uint8_t read_buf[65536];
    size_t buf_off;
    size_t buf_len;
    ULONGLONG deadline_ms;
} SvgProcSlot;

static SRWLOCK svg_proc_lock = SRWLOCK_INIT;
static SvgProcSlot svg_procs[SVG_PROC_SLOTS];

static void svg_slot_kill_reap(SvgProcSlot *s) {
    if (s->job) {
        TerminateJobObject(s->job, 1);
    } else if (s->proc) {
        TerminateProcess(s->proc, 1);
    }
    if (s->read_pending && s->out_rd) {
        CancelIoEx(s->out_rd, &s->ov);
        DWORD dummy = 0;
        (void)GetOverlappedResult(s->out_rd, &s->ov, &dummy, TRUE);
        s->read_pending = false;
    }
    if (s->out_rd) { CloseHandle(s->out_rd); s->out_rd = NULL; }
    if (s->ev) { CloseHandle(s->ev); s->ev = NULL; }
    if (s->proc) {
        WaitForSingleObject(s->proc, 5000);
        CloseHandle(s->proc);
        s->proc = NULL;
    }
    if (s->feeder) {
        WaitForSingleObject(s->feeder, 5000);
        CloseHandle(s->feeder);
        s->feeder = NULL;
    }
    if (s->job) { CloseHandle(s->job); s->job = NULL; }
    s->buf_off = 0;
    s->buf_len = 0;
}

static bool svg_create_reply_pipe(HANDLE *out_rd, HANDLE *out_wr, HANDLE *ev_out) {
    *out_rd = NULL;
    *out_wr = NULL;
    *ev_out = NULL;
    WCHAR pipe_name[96];
    LONG seq = InterlockedIncrement(&svg_pipe_seq);
    uint64_t nonce[2] = {0, 0};
    iso_random((uint8_t *)nonce, sizeof nonce);
    swprintf(pipe_name, 96, L"\\\\.\\pipe\\isocast-svg-%lu-%ld-%016llx%016llx",
             (unsigned long)GetCurrentProcessId(), (long)seq,
             (unsigned long long)nonce[0], (unsigned long long)nonce[1]);
    HANDLE rd = CreateNamedPipeW(
        pipe_name,
        PIPE_ACCESS_INBOUND | FILE_FLAG_OVERLAPPED | FILE_FLAG_FIRST_PIPE_INSTANCE,
        PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT | PIPE_REJECT_REMOTE_CLIENTS,
        1, SVG_REPLY_PIPE_BUF, SVG_REPLY_PIPE_BUF, 0, NULL);
    if (rd == INVALID_HANDLE_VALUE) return false;
    HANDLE ev = CreateEventW(NULL, TRUE, FALSE, NULL);
    if (!ev) { CloseHandle(rd); return false; }
    OVERLAPPED conn_ov;
    memset(&conn_ov, 0, sizeof conn_ov);
    conn_ov.hEvent = ev;
    BOOL c_ok = ConnectNamedPipe(rd, &conn_ov);
    DWORD c_err = c_ok ? ERROR_SUCCESS : GetLastError();
    if (!c_ok && c_err != ERROR_IO_PENDING && c_err != ERROR_PIPE_CONNECTED) {
        CloseHandle(ev); CloseHandle(rd); return false;
    }
    SECURITY_ATTRIBUTES wr_sa = { sizeof wr_sa, NULL, TRUE };
    HANDLE wr = CreateFileW(pipe_name, GENERIC_WRITE, 0, &wr_sa, OPEN_EXISTING, FILE_ATTRIBUTE_NORMAL, NULL);
    if (wr == INVALID_HANDLE_VALUE) {
        if (c_err == ERROR_IO_PENDING) {
            CancelIoEx(rd, &conn_ov);
            DWORD dummy = 0;
            (void)GetOverlappedResult(rd, &conn_ov, &dummy, TRUE);
        }
        CloseHandle(ev); CloseHandle(rd); return false;
    }
    if (c_err == ERROR_IO_PENDING) {
        DWORD dummy = 0;
        if (!GetOverlappedResult(rd, &conn_ov, &dummy, TRUE)) {
            CloseHandle(wr); CloseHandle(ev); CloseHandle(rd); return false;
        }
    }
    ResetEvent(ev);
    *out_rd = rd;
    *out_wr = wr;
    *ev_out = ev;
    return true;
}

int64_t iso_svg_spawn(const uint8_t *exe, size_t exe_len, uint32_t req_w, uint32_t req_h,
                      const uint8_t *data, size_t data_len) {
    if (!exe || exe_len == 0 || exe_len > 32000 || !data || data_len == 0 || data_len > SVG_MAX_INPUT) {
        return -1;
    }
    if (memchr(exe, '\0', exe_len) != NULL) return -1;
    int wlen = MultiByteToWideChar(CP_UTF8, MB_ERR_INVALID_CHARS, (const char *)exe, (int)exe_len, NULL, 0);
    if (wlen <= 0 || wlen >= 32000) return -1;
    WCHAR *wexe = (WCHAR *)malloc(((size_t)wlen + 1u) * sizeof(WCHAR));
    WCHAR *cmdline = (WCHAR *)malloc(((size_t)wlen + 32u) * sizeof(WCHAR));
    if (!wexe || !cmdline) { free(wexe); free(cmdline); return -1; }
    MultiByteToWideChar(CP_UTF8, MB_ERR_INVALID_CHARS, (const char *)exe, (int)exe_len, wexe, wlen);
    wexe[wlen] = 0;
    cmdline[0] = L'"';
    memcpy(cmdline + 1, wexe, (size_t)wlen * sizeof(WCHAR));
    static const WCHAR suffix[] = L"\" --svg-render";
    memcpy(cmdline + 1 + wlen, suffix, sizeof suffix);

    HANDLE job = CreateJobObjectW(NULL, NULL);
    if (!job) { free(wexe); free(cmdline); return -1; }
    JOBOBJECT_EXTENDED_LIMIT_INFORMATION jli;
    memset(&jli, 0, sizeof jli);
    jli.BasicLimitInformation.LimitFlags =
        JOB_OBJECT_LIMIT_PROCESS_MEMORY | JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
    jli.ProcessMemoryLimit = (SIZE_T)SVG_MAX_MEM;
    if (!SetInformationJobObject(job, JobObjectExtendedLimitInformation, &jli, sizeof jli)) {
        CloseHandle(job); free(wexe); free(cmdline); return -1;
    }

    HANDLE in_rd = NULL, in_wr = NULL, out_rd = NULL, out_wr = NULL, ev = NULL, nul_err = INVALID_HANDLE_VALUE;
    SECURITY_ATTRIBUTES sa = { sizeof sa, NULL, FALSE };
    if (!CreatePipe(&in_rd, &in_wr, &sa, 65536) || !svg_create_reply_pipe(&out_rd, &out_wr, &ev)) {
        if (in_rd) CloseHandle(in_rd);
        if (in_wr) CloseHandle(in_wr);
        if (out_rd) CloseHandle(out_rd);
        if (out_wr) CloseHandle(out_wr);
        if (ev) CloseHandle(ev);
        CloseHandle(job); free(wexe); free(cmdline); return -1;
    }
    SECURITY_ATTRIBUTES nul_sa = { sizeof nul_sa, NULL, TRUE };
    nul_err = CreateFileW(L"NUL", GENERIC_WRITE, FILE_SHARE_READ | FILE_SHARE_WRITE,
                          &nul_sa, OPEN_EXISTING, FILE_ATTRIBUTE_NORMAL, NULL);
    if (nul_err == INVALID_HANDLE_VALUE ||
        !SetHandleInformation(in_rd, HANDLE_FLAG_INHERIT, HANDLE_FLAG_INHERIT) ||
        !SetHandleInformation(out_wr, HANDLE_FLAG_INHERIT, HANDLE_FLAG_INHERIT)) {
        if (nul_err != INVALID_HANDLE_VALUE) CloseHandle(nul_err);
        CloseHandle(in_rd); CloseHandle(in_wr); CloseHandle(out_rd); CloseHandle(out_wr); CloseHandle(ev);
        CloseHandle(job); free(wexe); free(cmdline); return -1;
    }

    // Minimal environment: forward only SystemRoot so Windows system DLLs load reliably without leaking secrets.
    WCHAR min_env[4128];
    WCHAR sysroot[4096];
    DWORD sr_len = GetEnvironmentVariableW(L"SystemRoot", sysroot, 4096);
    if (sr_len > 0 && sr_len < 4096) {
        static const WCHAR sr_key[] = L"SystemRoot=";
        size_t klen = 11;
        memcpy(min_env, sr_key, klen * sizeof(WCHAR));
        memcpy(min_env + klen, sysroot, (size_t)sr_len * sizeof(WCHAR));
        min_env[klen + sr_len] = 0;
        min_env[klen + sr_len + 1] = 0;
    } else {
        min_env[0] = 0;
        min_env[1] = 0;
    }

    HANDLE inherit_list[3] = { in_rd, out_wr, nul_err };
    SIZE_T attr_size = 0;
    InitializeProcThreadAttributeList(NULL, 1, 0, &attr_size);
    LPPROC_THREAD_ATTRIBUTE_LIST attr_list = (LPPROC_THREAD_ATTRIBUTE_LIST)malloc(attr_size);
    STARTUPINFOEXW si;
    memset(&si, 0, sizeof si);
    si.StartupInfo.cb = sizeof si;
    si.StartupInfo.dwFlags = STARTF_USESTDHANDLES;
    si.StartupInfo.hStdInput = in_rd;
    si.StartupInfo.hStdOutput = out_wr;
    si.StartupInfo.hStdError = nul_err;
    PROCESS_INFORMATION pi;
    memset(&pi, 0, sizeof pi);

    bool spawned = false;
    if (attr_list && InitializeProcThreadAttributeList(attr_list, 1, 0, &attr_size)) {
        if (UpdateProcThreadAttribute(attr_list, 0, PROC_THREAD_ATTRIBUTE_HANDLE_LIST,
                                      inherit_list, sizeof inherit_list, NULL, NULL)) {
            si.lpAttributeList = attr_list;
            if (CreateProcessW(wexe, cmdline, NULL, NULL, TRUE,
                               CREATE_SUSPENDED | CREATE_NO_WINDOW | CREATE_UNICODE_ENVIRONMENT | EXTENDED_STARTUPINFO_PRESENT,
                               min_env, NULL, &si.StartupInfo, &pi)) {
                spawned = true;
            }
        }
        DeleteProcThreadAttributeList(attr_list);
    }
    free(attr_list);
    free(wexe);
    free(cmdline);
    CloseHandle(in_rd);
    CloseHandle(out_wr);
    CloseHandle(nul_err);
    if (!spawned) {
        CloseHandle(in_wr); CloseHandle(out_rd); CloseHandle(ev); CloseHandle(job);
        return -1;
    }
    if (!AssignProcessToJobObject(job, pi.hProcess)) {
        TerminateProcess(pi.hProcess, 1);
        CloseHandle(pi.hThread); CloseHandle(pi.hProcess);
        CloseHandle(in_wr); CloseHandle(out_rd); CloseHandle(ev); CloseHandle(job);
        return -1;
    }
    ResumeThread(pi.hThread);
    CloseHandle(pi.hThread);

    uint8_t *buf = (uint8_t *)malloc(16 + data_len);
    SvgFeedArgs *fa = (SvgFeedArgs *)malloc(sizeof *fa);
    if (!buf || !fa) {
        free(buf); free(fa);
        TerminateJobObject(job, 1);
        WaitForSingleObject(pi.hProcess, 5000);
        CloseHandle(pi.hProcess); CloseHandle(in_wr); CloseHandle(out_rd); CloseHandle(ev); CloseHandle(job);
        return -1;
    }
    buf[0] = 'I'; buf[1] = 'S'; buf[2] = 'V'; buf[3] = 'G';
    buf[4] = (uint8_t)(req_w & 0xffu);
    buf[5] = (uint8_t)((req_w >> 8) & 0xffu);
    buf[6] = (uint8_t)((req_w >> 16) & 0xffu);
    buf[7] = (uint8_t)((req_w >> 24) & 0xffu);
    buf[8] = (uint8_t)(req_h & 0xffu);
    buf[9] = (uint8_t)((req_h >> 8) & 0xffu);
    buf[10] = (uint8_t)((req_h >> 16) & 0xffu);
    buf[11] = (uint8_t)((req_h >> 24) & 0xffu);
    uint32_t dlen = (uint32_t)data_len;
    buf[12] = (uint8_t)(dlen & 0xffu);
    buf[13] = (uint8_t)((dlen >> 8) & 0xffu);
    buf[14] = (uint8_t)((dlen >> 16) & 0xffu);
    buf[15] = (uint8_t)((dlen >> 24) & 0xffu);
    memcpy(buf + 16, data, data_len);
    fa->wr = in_wr;
    fa->buf = buf;
    fa->len = 16 + data_len;
    HANDLE feeder = CreateThread(NULL, 0, svg_feed_thread, fa, 0, NULL);
    if (!feeder) {
        free(buf); free(fa);
        TerminateJobObject(job, 1);
        WaitForSingleObject(pi.hProcess, 5000);
        CloseHandle(pi.hProcess); CloseHandle(in_wr); CloseHandle(out_rd); CloseHandle(ev); CloseHandle(job);
        return -1;
    }

    int64_t slot_id = -1;
    AcquireSRWLockExclusive(&svg_proc_lock);
    for (int i = 0; i < SVG_PROC_SLOTS; ++i) {
        if (!svg_procs[i].in_use) {
            memset(&svg_procs[i], 0, sizeof svg_procs[i]);
            svg_procs[i].in_use = true;
            svg_procs[i].job = job;
            svg_procs[i].proc = pi.hProcess;
            svg_procs[i].out_rd = out_rd;
            svg_procs[i].ev = ev;
            svg_procs[i].feeder = feeder;
            svg_procs[i].deadline_ms = GetTickCount64() + SVG_WALL_MS;
            slot_id = i;
            break;
        }
    }
    ReleaseSRWLockExclusive(&svg_proc_lock);
    if (slot_id < 0) {
        SvgProcSlot tmp;
        memset(&tmp, 0, sizeof tmp);
        tmp.in_use = true; tmp.job = job; tmp.proc = pi.hProcess;
        tmp.out_rd = out_rd; tmp.ev = ev; tmp.feeder = feeder;
        svg_slot_kill_reap(&tmp);
    }
    return slot_id;
}

static int64_t svg_finish_eof(SvgProcSlot *s) {
    if (s->out_rd) { CloseHandle(s->out_rd); s->out_rd = NULL; }
    if (s->ev) { CloseHandle(s->ev); s->ev = NULL; }
    DWORD code = 1;
    if (s->proc) {
        if (WaitForSingleObject(s->proc, 50) != WAIT_OBJECT_0) {
            if (s->job) TerminateJobObject(s->job, 1);
            WaitForSingleObject(s->proc, 5000);
        }
        GetExitCodeProcess(s->proc, &code);
        CloseHandle(s->proc); s->proc = NULL;
    }
    if (s->feeder) { WaitForSingleObject(s->feeder, 5000); CloseHandle(s->feeder); s->feeder = NULL; }
    if (s->job) { CloseHandle(s->job); s->job = NULL; }
    return (code == 0) ? -1 : -2;
}

int64_t iso_svg_poll(int64_t handle, uint8_t *dst, size_t cap) {
    if (handle < 0 || handle >= SVG_PROC_SLOTS || !dst || cap == 0) return -2;
    SvgProcSlot *s = &svg_procs[handle];
    if (!s->in_use) return -2;
    if (s->buf_off < s->buf_len) {
        size_t avail = s->buf_len - s->buf_off;
        size_t take = avail < cap ? avail : cap;
        memcpy(dst, s->read_buf + s->buf_off, take);
        s->buf_off += take;
        if (s->buf_off >= s->buf_len) { s->buf_off = 0; s->buf_len = 0; }
        return (int64_t)take;
    }
    if (!s->out_rd) return -2;
    if (GetTickCount64() >= s->deadline_ms) {
        svg_slot_kill_reap(s);
        return -2;
    }
    if (!s->read_pending) {
        memset(&s->ov, 0, sizeof s->ov);
        s->ov.hEvent = s->ev;
        ResetEvent(s->ev);
        DWORD want = (DWORD)(cap < sizeof s->read_buf ? cap : sizeof s->read_buf);
        DWORD got = 0;
        if (ReadFile(s->out_rd, s->read_buf, want, &got, &s->ov)) {
            if (got == 0) return svg_finish_eof(s);
            size_t take = (size_t)got < cap ? (size_t)got : cap;
            memcpy(dst, s->read_buf, take);
            if (take < (size_t)got) { s->buf_off = take; s->buf_len = (size_t)got; }
            return (int64_t)take;
        }
        DWORD err = GetLastError();
        if (err == ERROR_IO_PENDING) {
            s->read_pending = true;
        } else if (err == ERROR_BROKEN_PIPE || err == ERROR_HANDLE_EOF || err == ERROR_PIPE_NOT_CONNECTED) {
            return svg_finish_eof(s);
        } else {
            svg_slot_kill_reap(s);
            return -2;
        }
    }
    DWORD w = WaitForSingleObject(s->ev, 10);
    if (w == WAIT_TIMEOUT) return 0;
    if (w != WAIT_OBJECT_0) {
        svg_slot_kill_reap(s);
        return -2;
    }
    DWORD got = 0;
    if (!GetOverlappedResult(s->out_rd, &s->ov, &got, FALSE)) {
        DWORD err = GetLastError();
        if (err == ERROR_IO_INCOMPLETE) return 0;
        s->read_pending = false;
        if (err == ERROR_BROKEN_PIPE || err == ERROR_HANDLE_EOF || err == ERROR_PIPE_NOT_CONNECTED) {
            return svg_finish_eof(s);
        }
        svg_slot_kill_reap(s);
        return -2;
    }
    s->read_pending = false;
    if (got == 0) return svg_finish_eof(s);
    size_t take = (size_t)got < cap ? (size_t)got : cap;
    memcpy(dst, s->read_buf, take);
    if (take < (size_t)got) { s->buf_off = take; s->buf_len = (size_t)got; }
    return (int64_t)take;
}

void iso_svg_close(int64_t handle) {
    if (handle < 0 || handle >= SVG_PROC_SLOTS) return;
    AcquireSRWLockExclusive(&svg_proc_lock);
    if (svg_procs[handle].in_use) {
        svg_slot_kill_reap(&svg_procs[handle]);
        svg_procs[handle].in_use = false;
    }
    ReleaseSRWLockExclusive(&svg_proc_lock);
}
