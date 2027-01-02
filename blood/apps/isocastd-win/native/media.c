// Local clips are pulled by the media worker. Blocking Media Foundation opens
// and loop restarts run on detached MTA worker threads with event cancellation
// so neither the recording loop nor Stop waits on decoder preroll.
#define WIN32_LEAN_AND_MEAN
#define COBJMACROS
#include <windows.h>
#include <objidl.h>
#include <mfapi.h>
#include <mfidl.h>
#include <mfreadwrite.h>
#include <mferror.h>
#include <mftransform.h>
#include <stdbool.h>
#include <stdio.h>
#include <string.h>
#include <wchar.h>
#include <stdlib.h>
#include <stdint.h>
#include <math.h>
#include <d3d11_4.h>
#include "../../../pkg/frame/dxgi/include/blood_dxgi.h"

extern void iso_random(uint8_t *, size_t);

#ifndef CREATE_WAITABLE_TIMER_HIGH_RESOLUTION
#define CREATE_WAITABLE_TIMER_HIGH_RESOLUTION 0x00000002
#endif

enum {
    LIMIT = 72,
    // Keep a power-of-two ring larger than the trailing-reader history window
    // so packet overshoot never evicts samples needed by lagging mixers.
    HISTORY = 65536,
    CACHE = 131072,
    CLIP_VIDEO_MIN_STEP = 200,
    CLIP_VIDEO_EXCESS_STEPS = 16,
    CLIP_VIDEO_EXCESS_BYTES = 32 * 1024 * 1024,
    CLIP_VIDEO_EXCESS_US = 8000,
    CLIP_AUDIO_WIN_US = 30000,
    CLIP_AUDIO_NORMAL_WAIT_US = 12000,
    CLIP_AUDIO_OBS_STEPS = 16,
    CLIP_AUDIO_MIN_AVG_FRAMES = 15,
    CLIP_AUDIO_OBS_BAD_BYTES = 4 * 1024 * 1024,
    CLIP_AUDIO_SLOW_WIN_US = 20000,
    CLIP_AUDIO_HEAVY_PCT = 15,
    CLIP_AUDIO_TOTAL_PCT = 70,
    CLIP_AUDIO_LOAD_TTL_US = 100000,
    CLIP_AUDIO_UNMARK_STEPS = 4,
    CLIP_AUDIO_UNMARK_FRAMES = 480,
    CLIP_AUDIO_TH_CLIP_STEPS = 16,
    CLIP_AUDIO_TH_CLIP_US = 1500,
    CLIP_AUDIO_TH_CLIP_BYTES = 2 * 1024 * 1024,
    CLIP_AUDIO_TH_SHARED_STEPS = 48,
    CLIP_AUDIO_TH_SHARED_US = 4000,
    CLIP_AUDIO_TH_SHARED_BYTES = 8 * 1024 * 1024,
    CLIP_AUDIO_DISC_MAX_STEPS = 512,
    CLIP_AUDIO_DISC_MAX_US = 12000,
    CLIP_AUDIO_DISC_MAX_BYTES = 4 * 1024 * 1024,
    CLIP_AUDIO_MAX_SAMPLE_BYTES = 16 * 1024 * 1024,
    CLIP_AUDIO_STALL_US = 5000000,
    CLIP_AUDIO_MAX_ASYNC_CLOSES = 32,
    CLIP_AUDIO_LOOP_MAX = 96000,
    CLIP_VLOOP_MAX_SAMPLES = 96000,
    CLIP_VLOOP_MAX_FRAMES = 32,
    CLIP_VLOOP_MAX_BYTES = 8 * 1024 * 1024,
    CLIP_PREFETCH_LEAD_SAMPLES = 24000,
    CLIP_BG_WORKERS = 8,
    CLIP_BG_QUEUE_CAP = 48,
    CLIP_BG_MAX_RESTARTS = 2,
    CLIP_SLOW_RESTART_US = 150000,
    CLIP_MAX_COOLDOWN_US = 4000000,
    CLIP_OPEN_WAIT_US = 5000000,
    CLIP_HARD_WAIT_US = 1000000,
    MP4_MAX_TOP_BOXES = 1024,
    MP4_MAX_CHILD_BOXES = 4096,
    MP4_MAX_LEAF_BOX = 65536,
    MP4_ALIGNMENT_HNS = 50000,
    AUDIO_ALIGNMENT_SAMPLES = 240,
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
    volatile LONG refs;
    volatile LONG cancelled;
    int64_t size;
    const WCHAR *name, *mime;
} ClipFile;

static void release_file(ClipFile *file) {
    if (!file || InterlockedDecrement(&file->refs)) return;
    CloseHandle(file->handle);
    free(file);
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
    *file = (ClipFile){h, 1, 0, size, name, mime};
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
    if (InterlockedCompareExchange(&s->file->cancelled, 0, 0) != 0) return E_ABORT;
    if (!len) return S_OK;
    if (!buf) return STG_E_INVALIDPOINTER;
    AcquireSRWLockExclusive(&s->lock);
    DWORD got = 0;
    HRESULT hr = S_FALSE;
    if (s->pos < s->file->size) {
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

static IStreamVtbl stream_vtbl = {
    stream_query, stream_add, stream_release, stream_read, stream_write, stream_seek,
    stream_resize, stream_copy, stream_commit, stream_revert, stream_region, stream_region,
    stream_stat, stream_clone
};

static IStream *new_stream(ClipFile *file, int64_t pos) {
    ClipStream *s = calloc(1, sizeof(*s));
    if (!s) return NULL;
    s->iface.lpVtbl = &stream_vtbl;
    s->refs = 1;
    s->file = file;
    s->pos = pos;
    InterlockedIncrement(&file->refs);
    InitializeSRWLock(&s->lock);
    return &s->iface;
}

static bool open_reader(ClipFile *file, IMFAttributes *attrs, IMFSourceReader **reader, HRESULT *hr_out) {
    if (hr_out) *hr_out = E_OUTOFMEMORY;
    IStream *stream = new_stream(file, 0);
    if (!stream) return false;
    IMFByteStream *bytes = NULL;
    IMFAttributes *meta = NULL;
    HRESULT hr = MFCreateMFByteStreamOnStream(stream, &bytes);
    if (SUCCEEDED(hr)) hr = IMFByteStream_QueryInterface(bytes, &IID_IMFAttributes, (void **)&meta);
    if (SUCCEEDED(hr)) hr = IMFAttributes_SetString(meta, &MF_BYTESTREAM_ORIGIN_NAME, file->name);
    if (SUCCEEDED(hr)) hr = IMFAttributes_SetString(meta, &MF_BYTESTREAM_CONTENT_TYPE, file->mime);
    if (SUCCEEDED(hr)) hr = MFCreateSourceReaderFromByteStream(bytes, attrs, reader);
    if (hr_out) *hr_out = hr;
    if (meta) IMFAttributes_Release(meta);
    if (bytes) IMFByteStream_Release(bytes);
    IStream_Release(stream);
    return SUCCEEDED(hr);
}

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
    Completion *c = (Completion *)self;
    ULONG n = (ULONG)InterlockedDecrement(&c->refs);
    if (!n) {
        if (c->sample) IMFSample_Release(c->sample);
        if (c->ready) CloseHandle(c->ready);
        free(c);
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
    Completion *c = (Completion *)self;
    (void)stream;
    c->status = hr;
    c->flags = flags;
    c->pts = pts;
    if (c->sample) IMFSample_Release(c->sample);
    c->sample = sample;
    if (sample) IMFSample_AddRef(sample);
    SetEvent(c->ready);
    return S_OK;
}

static HRESULT STDMETHODCALLTYPE flushed(IMFSourceReaderCallback *self, DWORD stream) {
    (void)self; (void)stream;
    return S_OK;
}

static HRESULT STDMETHODCALLTYPE event(IMFSourceReaderCallback *self, DWORD stream, IMFMediaEvent *e) {
    (void)self; (void)stream; (void)e;
    return S_OK;
}

static IMFSourceReaderCallbackVtbl callbacks = {query, retain, drop, complete, flushed, event};

typedef struct {
    int64_t delay_hns;
    int64_t skip_hns;
} Mp4Edit;

typedef struct {
    Mp4Edit video;
    Mp4Edit audio;
} Mp4Edits;

typedef struct {
    IMFSourceReader *reader;
    Completion *read;
    IMFSample *next;
    int64_t at, last;
    bool eof;
    bool pending;
    uint64_t wait_since_us;
    bool has_edit;
    Mp4Edit edit;
    bool has_rebase;
    int64_t rebase_hns;
    bool has_audio_end;
    int64_t audio_end;
    bool gpu;
    bool dxgi_pinned;
} Track;

typedef struct {
    UINT w, h, x, y, rows;
    LONG stride;
} Layout;

typedef struct {
    int64_t pts;
    ID3D11Texture2D *tex;
    UINT w, h;
    size_t bytes;
} VLoopFrame;

typedef struct ClipJob {
    SRWLOCK lock;
    volatile LONG refs;
    HANDLE cancel_event;
    ClipFile *file;
    bool is_open;
    bool restart_audio;
    bool want_audio;
    bool wav;
    bool mp4;
    bool force_sw;
    bool has_rebase;
    int64_t rebase_hns;
    int64_t seek_pos;
    bool counted_restart;
    bool cancelled;
    bool done;
    bool ok;
    bool oom;
    // Edit list input for restarts, or output for opens
    bool has_edits;
    Mp4Edits edits;
    // Output fields transferred to Clip on media thread once done && ok && !cancelled
    int64_t length;
    size_t video_bytes;
    bool file_has_audio;
    Layout layout;
    Track video, audio;
    uint64_t elapsed_us;
    char err[128];
} ClipJob;

typedef struct {
    bool open, opening, open_failed, open_busy, open_oom, want_audio, wav, mp4, has_edits, file_has_audio;
    size_t video_bytes;
    Mp4Edits edits;
    ClipFile *file;
    Track video, audio;
    ClipJob *open_job, *v_job, *a_job;
    int64_t length, from, until;
    double speed;
    bool loop, com, mf;
    UINT w, h;
    Layout layout;
    uint64_t token;
    ID3D11Texture2D *image;
    ID3D11Texture2D *gpu_pool[4];
    bool force_sw, v_sw_pending, v_sw_failed, v_sw_has_rebase;
    int64_t v_sw_seek_pos, v_sw_rebase_hns;
    uint32_t gpu_frames;
    float *pcm;
    int64_t audio_epoch, audio_max;
    bool a_epoch_done, a_throttled, a_pending_slow, a_discarding, has_a_max_end;
    int64_t a_max_end;
    unsigned a_obs_steps;
    uint64_t a_obs_frames, a_obs_us, a_obs_out_us;
    size_t a_obs_bad_bytes;
    uint64_t a_slow_us, a_slow_out_us, a_load_at_us;
    unsigned a_load_pct, a_heavy_streak;
    uint64_t audio_win_start;
    unsigned a_th_steps, a_disc_steps;
    uint64_t a_th_us, a_disc_us;
    size_t a_th_bytes, a_disc_bytes;
    bool v_single_frame, v_pass_from_zero, v_pass_incomplete, v_wrap_waiting, has_last_raw_pos;
    int64_t last_raw_pos;
    uint64_t last_slot;
    uint32_t v_pass_frames;
    bool vloop_ok, vloop_ready;
    VLoopFrame *vloop_frames;
    size_t vloop_count, vloop_cap, vloop_bytes;
    int vloop_cur_idx;
    uint64_t v_restart_not_before_us;
    float *loop_pcm;
    int64_t loop_filled;
    bool loop_ready, loop_dirty, audio_started, audio_failed;
    bool a_reset_pending;
    int64_t a_reset_pos, a_reset_epoch;
    uint64_t a_restart_not_before_us;
    char err[128];
} Clip;

typedef struct {
    uint64_t win_start_us;
    unsigned steps;
    uint64_t us;
    size_t bytes;
} AudioThrottle;

static _Thread_local Clip clips[LIMIT];
static _Thread_local AudioThrottle g_audio_throttle;
static _Thread_local HANDLE g_audio_timer = NULL;
static volatile LONG g_async_closes = 0;
static const size_t CLIP_GLOBAL_VIDEO_MAX_BYTES = 512u * 1024u * 1024u;
static const size_t CLIP_GLOBAL_VLOOP_MAX_BYTES = 64u * 1024u * 1024u;
static SRWLOCK g_bg_lock = SRWLOCK_INIT;
static CONDITION_VARIABLE g_bg_cond = CONDITION_VARIABLE_INIT;
static INIT_ONCE g_bg_once = INIT_ONCE_STATIC_INIT;
static ClipJob *g_bg_queue[CLIP_BG_QUEUE_CAP];
static size_t g_bg_q_head = 0;
static size_t g_bg_q_len = 0;
static bool g_bg_pool_ok = false;
static int g_bg_restarts = 0;
static size_t g_video_bytes = 0;
static size_t g_vloop_bytes = 0;

static bool win_video_reserve(size_t bytes) {
    if (bytes == 0) return true;
    AcquireSRWLockExclusive(&g_bg_lock);
    bool ok = bytes <= CLIP_GLOBAL_VIDEO_MAX_BYTES &&
              g_video_bytes <= CLIP_GLOBAL_VIDEO_MAX_BYTES - bytes;
    if (ok) g_video_bytes += bytes;
    ReleaseSRWLockExclusive(&g_bg_lock);
    return ok;
}

static void win_video_release(size_t bytes) {
    if (bytes == 0) return;
    AcquireSRWLockExclusive(&g_bg_lock);
    g_video_bytes = (g_video_bytes >= bytes) ? (g_video_bytes - bytes) : 0u;
    ReleaseSRWLockExclusive(&g_bg_lock);
}

static bool win_vloop_reserve(size_t bytes) {
    if (bytes == 0) return true;
    AcquireSRWLockExclusive(&g_bg_lock);
    bool ok = bytes <= CLIP_GLOBAL_VLOOP_MAX_BYTES &&
              g_vloop_bytes <= CLIP_GLOBAL_VLOOP_MAX_BYTES - bytes &&
              bytes <= CLIP_GLOBAL_VIDEO_MAX_BYTES &&
              g_video_bytes <= CLIP_GLOBAL_VIDEO_MAX_BYTES - bytes;
    if (ok) {
        g_vloop_bytes += bytes;
        g_video_bytes += bytes;
    }
    ReleaseSRWLockExclusive(&g_bg_lock);
    return ok;
}

static void win_vloop_release(size_t bytes) {
    if (bytes == 0) return;
    AcquireSRWLockExclusive(&g_bg_lock);
    g_vloop_bytes = (g_vloop_bytes >= bytes) ? (g_vloop_bytes - bytes) : 0u;
    g_video_bytes = (g_video_bytes >= bytes) ? (g_video_bytes - bytes) : 0u;
    ReleaseSRWLockExclusive(&g_bg_lock);
}

static void close_track(Track *t) {
    if (t->next) IMFSample_Release(t->next);
    if (t->reader) IMFSourceReader_Release(t->reader);
    if (t->read) drop(&t->read->iface);
    if (t->dxgi_pinned) blood_dxgi_release();
    *t = (Track){0};
}

static void gpu_pool_free(Clip *c) {
    for (unsigned k = 0; k < 4u; k++) {
        if (c->gpu_pool[k]) {
            ID3D11Texture2D_Release(c->gpu_pool[k]);
            c->gpu_pool[k] = NULL;
        }
    }
}

// ISOCAST_MEDIA_DECODE=software (also sw/cpu) forces CPU Media Foundation
// decoding without attaching MF_SOURCE_READER_D3D_MANAGER or hardware MFTs.
static bool media_force_sw_env(void) {
    WCHAR buf[32];
    DWORD n = GetEnvironmentVariableW(L"ISOCAST_MEDIA_DECODE", buf, ARRAYSIZE(buf));
    if (n == 0 || n >= ARRAYSIZE(buf)) return false;
    return !_wcsicmp(buf, L"software") || !_wcsicmp(buf, L"sw") || !_wcsicmp(buf, L"cpu");
}

// Isolated test hook (gated on non-empty ISOCAST_SOCKET, matching main.blood):
// ISOCAST_TEST_MEDIA_GPU_FAIL=<N> injects a GPU decode failure on the Nth
// decoded frame of a GPU-backed clip to exercise mid-stream software fallback.
static uint32_t media_test_gpu_fail_frame(void) {
    if (GetEnvironmentVariableW(L"ISOCAST_SOCKET", NULL, 0) <= 1u) return 0u;
    WCHAR buf[16];
    DWORD n = GetEnvironmentVariableW(L"ISOCAST_TEST_MEDIA_GPU_FAIL", buf, ARRAYSIZE(buf));
    if (n == 0 || n >= ARRAYSIZE(buf)) return 0u;
    uint32_t v = 0u;
    for (DWORD k = 0; k < n; k++) {
        if (buf[k] < L'0' || buf[k] > L'9') return 0u;
        v = v * 10u + (uint32_t)(buf[k] - L'0');
        if (v > 100000u) return 0u;
    }
    return v;
}

typedef struct {
    Track track;
    bool mf_ref;
} AsyncTrackClose;

static DWORD WINAPI track_close_thread(LPVOID param) {
    AsyncTrackClose *ac = (AsyncTrackClose *)param;
    HRESULT hr = CoInitializeEx(NULL, COINIT_MULTITHREADED);
    bool com = SUCCEEDED(hr);
    close_track(&ac->track);
    if (ac->mf_ref) MFShutdown();
    if (com) CoUninitialize();
    free(ac);
    InterlockedDecrement(&g_async_closes);
    return 0;
}

// Release an audio track off the media thread when an async MF read is still
// in flight, bounded to a fixed number of concurrent detached releases.
static void close_audio_track(Track *t) {
    if (t->pending && t->read && WaitForSingleObject(t->read->ready, 0) == WAIT_OBJECT_0) {
        t->pending = false;
    }
    if (!t->pending) {
        close_track(t);
        return;
    }
    if (InterlockedIncrement(&g_async_closes) > CLIP_AUDIO_MAX_ASYNC_CLOSES) {
        InterlockedDecrement(&g_async_closes);
        close_track(t);
        return;
    }
    AsyncTrackClose *ac = calloc(1, sizeof(*ac));
    if (!ac) {
        InterlockedDecrement(&g_async_closes);
        close_track(t);
        return;
    }
    ac->track = *t;
    *t = (Track){0};
    ac->mf_ref = SUCCEEDED(MFStartup(MF_VERSION, MFSTARTUP_FULL));
    HANDLE th = CreateThread(NULL, 0, track_close_thread, ac, 0, NULL);
    if (th) {
        CloseHandle(th);
        return;
    }
    close_track(&ac->track);
    if (ac->mf_ref) MFShutdown();
    free(ac);
    InterlockedDecrement(&g_async_closes);
}

static void job_destroy(ClipJob *j) {
    close_track(&j->audio);
    close_track(&j->video);
    if (j->video_bytes) win_video_release(j->video_bytes);
    if (j->file) release_file(j->file);
    if (j->cancel_event) CloseHandle(j->cancel_event);
    free(j);
}

static void job_release(ClipJob *j) {
    if (!j) return;
    if (InterlockedDecrement(&j->refs) == 0) job_destroy(j);
}

static void job_cancel_and_release(ClipJob **slot) {
    ClipJob *j = *slot;
    if (!j) return;
    *slot = NULL;
    AcquireSRWLockExclusive(&j->lock);
    j->cancelled = true;
    ReleaseSRWLockExclusive(&j->lock);
    if (j->cancel_event) SetEvent(j->cancel_event);
    job_release(j);
}

static void vloop_free(Clip *c) {
    for (size_t k = 0; k < c->vloop_count; k++) {
        if (c->vloop_frames[k].tex) ID3D11Texture2D_Release(c->vloop_frames[k].tex);
    }
    free(c->vloop_frames);
    c->vloop_frames = NULL;
    if (c->vloop_bytes) win_vloop_release(c->vloop_bytes);
    c->vloop_count = 0;
    c->vloop_cap = 0;
    c->vloop_bytes = 0;
    c->vloop_cur_idx = -1;
    c->vloop_ready = false;
    c->vloop_ok = false;
}

static void close_clip(Clip *c) {
    if (c->file) InterlockedExchange(&c->file->cancelled, 1);
    job_cancel_and_release(&c->open_job);
    job_cancel_and_release(&c->v_job);
    job_cancel_and_release(&c->a_job);
    vloop_free(c);
    if (c->video_bytes) { win_video_release(c->video_bytes); c->video_bytes = 0; }
    if (c->token) blood_dxgi_unbind(c->token);
    if (c->image) ID3D11Texture2D_Release(c->image);
    gpu_pool_free(c);
    close_audio_track(&c->audio);
    close_track(&c->video);
    if (c->file) release_file(c->file);
    free(c->pcm);
    free(c->loop_pcm);
    if (c->mf) MFShutdown();
    if (c->com) CoUninitialize();
    *c = (Clip){0};
    c->vloop_cur_idx = -1;
}

void iso_clips_close(void) {
    for (unsigned i = 0; i < LIMIT; i++) close_clip(&clips[i]);
    if (g_audio_timer) {
        CloseHandle(g_audio_timer);
        g_audio_timer = NULL;
    }
    blood_dxgi_free_bank(19000);
    blood_dxgi_free_bank(19160);
}

static bool checked_format_track(Track *t, bool video, Layout *layout_out) {
    IMFMediaType *actual = NULL;
    DWORD stream = video ? MF_SOURCE_READER_FIRST_VIDEO_STREAM : MF_SOURCE_READER_FIRST_AUDIO_STREAM;
    if (FAILED(IMFSourceReader_GetCurrentMediaType(t->reader, stream, &actual))) return false;
    bool ok = false;
    GUID sub;
    if (FAILED(IMFMediaType_GetGUID(actual, &MF_MT_SUBTYPE, &sub))) goto done;
    if (video) {
        UINT64 size;
        UINT32 pitch;
        const GUID *want_sub = t->gpu ? &MFVideoFormat_ARGB32 : &MFVideoFormat_RGB32;
        if (!IsEqualGUID(&sub, want_sub) || FAILED(IMFMediaType_GetUINT64(actual, &MF_MT_FRAME_SIZE, &size))) goto done;
        // The first decode can report a padded coded size (e.g. 180 to 192 or
        // 1080 to 1088 lines). Honor the visible aperture on the current type,
        // else fall back to the native stream's aperture or unpadded frame size
        // (matching crates/isocast-platform-windows/src/media.rs:layout).
        UINT w = (UINT)(size >> 32), h = (UINT)size;
        if (!w || !h || w > 8192 || h > 8192 || (uint64_t)w * h > 16777216) goto done;
        Layout layout = {w, h, 0, 0, h, -(LONG)(4 * w)};
        if (SUCCEEDED(IMFMediaType_GetUINT32(actual, &MF_MT_DEFAULT_STRIDE, &pitch))) layout.stride = (LONG)pitch;
        MFVideoArea area;
        UINT32 bytes = 0;
        if (SUCCEEDED(IMFMediaType_GetBlob(actual, &MF_MT_MINIMUM_DISPLAY_APERTURE, (BYTE *)&area, sizeof area, &bytes)) ||
            SUCCEEDED(IMFMediaType_GetBlob(actual, &MF_MT_GEOMETRIC_APERTURE, (BYTE *)&area, sizeof area, &bytes))) {
            if (bytes != sizeof area || area.OffsetX.value < 0 || area.OffsetY.value < 0 ||
                area.Area.cx < 1 || area.Area.cy < 1) goto done;
            layout.x = (UINT)area.OffsetX.value;
            layout.y = (UINT)area.OffsetY.value;
            layout.w = (UINT)area.Area.cx;
            layout.h = (UINT)area.Area.cy;
            if (layout.x > w || layout.w > w - layout.x ||
                layout.y > h || layout.h > h - layout.y) goto done;
        } else {
            IMFMediaType *native = NULL;
            if (FAILED(IMFSourceReader_GetNativeMediaType(t->reader, stream, MF_SOURCE_READER_CURRENT_TYPE_INDEX, &native))) {
                (void)IMFSourceReader_GetNativeMediaType(t->reader, stream, 0, &native);
            }
            if (native) {
                UINT32 rot = 0;
                bool rot_swap = SUCCEEDED(IMFMediaType_GetUINT32(native, &MF_MT_VIDEO_ROTATION, &rot)) &&
                                (rot == 90u || rot == 270u);
                UINT64 nsize = 0;
                bool has_nsize = SUCCEEDED(IMFMediaType_GetUINT64(native, &MF_MT_FRAME_SIZE, &nsize));
                UINT nw = has_nsize ? (UINT)(nsize >> 32) : 0u;
                UINT nh = has_nsize ? (UINT)nsize : 0u;
                // Only apply native aperture/size when unrotated and native fits
                // inside the coded frame, so a 90/270-rotated output is never
                // cropped to a square or given an unrotated aperture.
                bool same_orient = !rot_swap && (!has_nsize || (nw > 0 && nh > 0 && nw <= w && nh <= h));
                if (same_orient &&
                    (SUCCEEDED(IMFMediaType_GetBlob(native, &MF_MT_MINIMUM_DISPLAY_APERTURE, (BYTE *)&area, sizeof area, &bytes)) ||
                     SUCCEEDED(IMFMediaType_GetBlob(native, &MF_MT_GEOMETRIC_APERTURE, (BYTE *)&area, sizeof area, &bytes))) &&
                    bytes == sizeof area && area.OffsetX.value >= 0 && area.OffsetY.value >= 0 &&
                    area.Area.cx >= 1 && area.Area.cy >= 1 &&
                    (UINT)area.OffsetX.value <= w && (UINT)area.Area.cx <= w - (UINT)area.OffsetX.value &&
                    (UINT)area.OffsetY.value <= h && (UINT)area.Area.cy <= h - (UINT)area.OffsetY.value) {
                    layout.x = (UINT)area.OffsetX.value;
                    layout.y = (UINT)area.OffsetY.value;
                    layout.w = (UINT)area.Area.cx;
                    layout.h = (UINT)area.Area.cy;
                } else if (same_orient && has_nsize) {
                    layout.w = nw;
                    layout.h = nh;
                }
                IMFMediaType_Release(native);
            }
        }
        if (layout_out) *layout_out = layout;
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

// Bounded MP4/QuickTime edit-list reader matching crates/isocast-protocol/src/mp4_edits.rs.
// Reads only mvhd/mdhd/hdlr/elst headers from the pinned regular file handle,
// seeking past minf/stbl and capping top-level and child box counts.
static uint32_t mp4_be32(const uint8_t *p) {
    return ((uint32_t)p[0] << 24) | ((uint32_t)p[1] << 16) | ((uint32_t)p[2] << 8) | (uint32_t)p[3];
}

static uint64_t mp4_be64(const uint8_t *p) {
    return ((uint64_t)mp4_be32(p) << 32) | (uint64_t)mp4_be32(p + 4);
}

static bool mp4_read_exact(ClipFile *file, uint64_t off, uint8_t *dst, size_t n) {
    if (!file || file->size <= 0 || off > (uint64_t)file->size || n > (uint64_t)file->size - off) return false;
    size_t pos = 0;
    while (pos < n) {
        if (InterlockedCompareExchange(&file->cancelled, 0, 0) != 0) return false;
        OVERLAPPED at = {0};
        uint64_t cur = off + pos;
        at.Offset = (DWORD)cur;
        at.OffsetHigh = (DWORD)(cur >> 32);
        DWORD want = (DWORD)min((size_t)65536u, n - pos);
        DWORD got = 0;
        if (!ReadFile(file->handle, dst + pos, want, &got, &at) || got == 0) return false;
        pos += got;
    }
    return true;
}

static bool mp4_read_box_hdr(ClipFile *file, uint64_t at, uint64_t end,
                             uint8_t kind[4], uint64_t *body_start, uint64_t *box_end) {
    if (at > end || end - at < 8u) return false;
    uint8_t hdr[16];
    if (!mp4_read_exact(file, at, hdr, 8u)) return false;
    memcpy(kind, hdr + 4, 4);
    uint32_t sz32 = mp4_be32(hdr);
    uint64_t size = 0;
    uint64_t hlen = 8u;
    if (sz32 == 0u) {
        size = end - at;
    } else if (sz32 == 1u) {
        if (end - at < 16u || !mp4_read_exact(file, at + 8u, hdr + 8, 8u)) return false;
        size = mp4_be64(hdr + 8);
        hlen = 16u;
    } else {
        size = sz32;
    }
    if (size < hlen || size > end - at) return false;
    *body_start = at + hlen;
    *box_end = at + size;
    return true;
}

static bool mp4_find_moov(ClipFile *file, uint64_t *moov_start, uint64_t *moov_end) {
    if (!file || file->size < 8) return false;
    uint64_t len = (uint64_t)file->size;
    uint64_t at = 0;
    for (unsigned idx = 0; idx < MP4_MAX_TOP_BOXES && at < len; idx++) {
        uint8_t kind[4];
        uint64_t bs = 0, be = 0;
        if (!mp4_read_box_hdr(file, at, len, kind, &bs, &be)) return false;
        if (idx == 0 &&
            memcmp(kind, "ftyp", 4) != 0 && memcmp(kind, "moov", 4) != 0 &&
            memcmp(kind, "mdat", 4) != 0 && memcmp(kind, "free", 4) != 0 &&
            memcmp(kind, "skip", 4) != 0 && memcmp(kind, "wide", 4) != 0 &&
            memcmp(kind, "pnot", 4) != 0) {
            return false;
        }
        if (memcmp(kind, "moov", 4) == 0) {
            *moov_start = bs;
            *moov_end = be;
            return true;
        }
        at = be;
    }
    return false;
}

// Returns 1 if found, 0 if missing, -1 on invalid box or budget exhaustion.
static int mp4_find_child(ClipFile *file, uint64_t at, uint64_t end, const char target[4],
                          unsigned *budget, uint64_t *out_start, uint64_t *out_end) {
    while (at < end) {
        if (*budget == 0) return -1;
        (*budget)--;
        uint8_t kind[4];
        uint64_t bs = 0, be = 0;
        if (!mp4_read_box_hdr(file, at, end, kind, &bs, &be)) return -1;
        if (memcmp(kind, target, 4) == 0) {
            *out_start = bs;
            *out_end = be;
            return 1;
        }
        at = be;
    }
    return 0;
}

static bool mp4_timescale(const uint8_t *buf, size_t len, uint32_t *out) {
    if (len < 16u) return false;
    uint32_t scale = 0;
    if (buf[0] == 0u) {
        scale = mp4_be32(buf + 12);
    } else if (buf[0] == 1u) {
        if (len < 24u) return false;
        scale = mp4_be32(buf + 20);
    } else {
        return false;
    }
    if (scale == 0u) return false;
    *out = scale;
    return true;
}

static bool mp4_ticks_to_hns(uint64_t ticks, uint32_t scale, int64_t *out) {
    if (scale == 0u) return false;
    uint64_t q = ticks / (uint64_t)scale;
    uint64_t r = ticks % (uint64_t)scale;
    if (q > (uint64_t)(INT64_MAX / 2) / 10000000ULL) return false;
    uint64_t hns = q * 10000000ULL + (r * 10000000ULL) / (uint64_t)scale;
    if (hns > (uint64_t)(INT64_MAX / 2)) return false;
    *out = (int64_t)hns;
    return true;
}

static bool mp4_parse_elst(const uint8_t *buf, size_t len, uint32_t movie_scale,
                           uint32_t media_scale, Mp4Edit *out) {
    if (len < 8u) return false;
    uint8_t ver = buf[0];
    size_t entry_sz = ver == 0u ? 12u : ver == 1u ? 20u : 0u;
    if (!entry_sz) return false;
    uint32_t count = mp4_be32(buf + 4);
    if (count > 64u) count = 64u;
    Mp4Edit res = {0, 0};
    for (uint32_t idx = 0; idx < count; idx++) {
        size_t at = 8u + (size_t)idx * entry_sz;
        if (at + entry_sz > len) return false;
        uint64_t dur = 0;
        int64_t media_time = 0;
        if (ver == 0u) {
            dur = (uint64_t)mp4_be32(buf + at);
            media_time = (int64_t)(int32_t)mp4_be32(buf + at + 4);
        } else {
            dur = mp4_be64(buf + at);
            media_time = (int64_t)mp4_be64(buf + at + 8);
        }
        if (media_time == -1) {
            int64_t add_hns = 0;
            if (!mp4_ticks_to_hns(dur, movie_scale, &add_hns)) return false;
            if (res.delay_hns > (INT64_MAX / 2) - add_hns) return false;
            res.delay_hns += add_hns;
            continue;
        }
        if (media_time < 0) return false;
        if (!mp4_ticks_to_hns((uint64_t)media_time, media_scale, &res.skip_hns)) return false;
        break;
    }
    *out = res;
    return true;
}

static bool mp4_read_edits(ClipFile *file, Mp4Edits *out) {
    uint64_t moov_s = 0, moov_e = 0;
    if (!mp4_find_moov(file, &moov_s, &moov_e)) return false;
    unsigned budget = MP4_MAX_CHILD_BOXES;
    uint64_t mvhd_s = 0, mvhd_e = 0;
    if (mp4_find_child(file, moov_s, moov_e, "mvhd", &budget, &mvhd_s, &mvhd_e) != 1) return false;
    uint8_t mvhd_buf[32];
    size_t mvhd_len = (size_t)min((uint64_t)sizeof(mvhd_buf), mvhd_e - mvhd_s);
    uint32_t movie_scale = 0;
    if (!mp4_read_exact(file, mvhd_s, mvhd_buf, mvhd_len) ||
        !mp4_timescale(mvhd_buf, mvhd_len, &movie_scale)) return false;

    Mp4Edits res = {{0, 0}, {0, 0}};
    bool has_v = false, has_a = false;
    uint64_t at = moov_s;
    while (at < moov_e) {
        if (budget == 0) return false;
        budget--;
        uint8_t kind[4];
        uint64_t bs = 0, be = 0;
        if (!mp4_read_box_hdr(file, at, moov_e, kind, &bs, &be)) return false;
        at = be;
        if (memcmp(kind, "trak", 4) != 0) continue;

        uint64_t mdia_s = 0, mdia_e = 0;
        if (mp4_find_child(file, bs, be, "mdia", &budget, &mdia_s, &mdia_e) != 1) return false;
        uint64_t hdlr_s = 0, hdlr_e = 0;
        if (mp4_find_child(file, mdia_s, mdia_e, "hdlr", &budget, &hdlr_s, &hdlr_e) != 1) return false;
        if (hdlr_e - hdlr_s < 12u) return false;
        uint8_t hdlr_buf[12];
        if (!mp4_read_exact(file, hdlr_s, hdlr_buf, 12u)) return false;
        Mp4Edit *slot = NULL;
        bool *seen = NULL;
        if (memcmp(hdlr_buf + 8, "vide", 4) == 0 && !has_v) { slot = &res.video; seen = &has_v; }
        else if (memcmp(hdlr_buf + 8, "soun", 4) == 0 && !has_a) { slot = &res.audio; seen = &has_a; }
        else continue;

        uint64_t mdhd_s = 0, mdhd_e = 0;
        if (mp4_find_child(file, mdia_s, mdia_e, "mdhd", &budget, &mdhd_s, &mdhd_e) != 1) return false;
        uint8_t mdhd_buf[24];
        size_t mdhd_len = (size_t)min((uint64_t)sizeof(mdhd_buf), mdhd_e - mdhd_s);
        uint32_t media_scale = 0;
        if (!mp4_read_exact(file, mdhd_s, mdhd_buf, mdhd_len) ||
            !mp4_timescale(mdhd_buf, mdhd_len, &media_scale)) return false;

        uint64_t edts_s = 0, edts_e = 0;
        int ef = mp4_find_child(file, bs, be, "edts", &budget, &edts_s, &edts_e);
        if (ef < 0) return false;
        Mp4Edit te = {0, 0};
        if (ef == 1) {
            uint64_t elst_s = 0, elst_e = 0;
            if (mp4_find_child(file, edts_s, edts_e, "elst", &budget, &elst_s, &elst_e) != 1) return false;
            size_t elst_len = (size_t)min((uint64_t)MP4_MAX_LEAF_BOX, elst_e - elst_s);
            uint8_t *elst_buf = malloc(elst_len ? elst_len : 1u);
            if (!elst_buf) return false;
            bool ok = elst_len >= 8u && mp4_read_exact(file, elst_s, elst_buf, elst_len) &&
                      mp4_parse_elst(elst_buf, elst_len, movie_scale, media_scale, &te);
            free(elst_buf);
            if (!ok) return false;
        }
        *slot = te;
        *seen = true;
    }
    *out = res;
    return true;
}

static int64_t hns_to_samples(int64_t hns) {
    return hns >= 0 ? (hns * 48000 + 5000000) / 10000000
                    : (hns * 48000 - 5000000) / 10000000;
}

// Rebase raw Media Foundation timestamps using the MP4 edit list when MF
// ignored it (Windows 10 / Server 2022), matching crates/isocast-platform-windows/src/media.rs.
static int64_t track_presentation_hns(Track *t, bool video, int64_t raw_hns) {
    if (!t->has_edit) return raw_hns;
    if (!t->has_rebase) {
        int64_t delay = t->edit.delay_hns;
        int64_t skip = t->edit.skip_hns;
        bool applied = false;
        int64_t eff_skip = 0;
        if (video) {
            int64_t diff = raw_hns >= delay ? (raw_hns - delay) : (delay - raw_hns);
            applied = (diff <= MP4_ALIGNMENT_HNS);
            eff_skip = 0;
        } else {
            int64_t lo = delay - skip - MP4_ALIGNMENT_HNS;
            int64_t hi = delay + MP4_ALIGNMENT_HNS;
            applied = (raw_hns >= lo && raw_hns <= hi);
            eff_skip = skip;
        }
        t->rebase_hns = applied ? 0 : (raw_hns + eff_skip - delay);
        t->has_rebase = true;
    }
    return raw_hns - t->rebase_hns;
}

// Snap contiguous decoded audio chunks whose timestamp is within 5 ms (240
// samples at 48 kHz) of the previous chunk's end, matching
// crates/isocast-platform-windows/src/media.rs:read_audio. Matroska uses 1 ms
// timestamp ticks, so 1024-sample (21.333 ms) AAC packets otherwise jitter by
// +-16 samples and introduce overlaps and zero-filled gaps.
static void audio_snap_at(Track *t, int64_t frames) {
    if (frames <= 0) return;
    if (t->has_audio_end) {
        uint64_t diff = t->at >= t->audio_end
            ? (uint64_t)t->at - (uint64_t)t->audio_end
            : (uint64_t)t->audio_end - (uint64_t)t->at;
        if (diff <= (uint64_t)AUDIO_ALIGNMENT_SAMPLES) t->at = t->audio_end;
    }
    if (t->at <= INT64_MAX - frames) {
        t->audio_end = t->at + frames;
        t->has_audio_end = true;
    } else {
        t->has_audio_end = false;
    }
}

static bool pull_cancel(Track *t, bool video, Layout *layout_out, uint64_t deadline_us, HANDLE cancel_ev) {
    DWORD stream = video ? MF_SOURCE_READER_FIRST_VIDEO_STREAM : MF_SOURCE_READER_FIRST_AUDIO_STREAM;
    for (int k = 0; k < 16 && !t->eof && !t->next; k++) {
        if (cancel_ev && WaitForSingleObject(cancel_ev, 0) == WAIT_OBJECT_0) return false;
        if (t->gpu && blood_dxgi_removed_reason() != 0) return false;
        uint64_t now = clip_now_us();
        if (now >= deadline_us) return false;
        Completion *r = t->read;
        if (FAILED(IMFSourceReader_ReadSample(t->reader, stream, 0, NULL, NULL, NULL, NULL))) return false;
        for (;;) {
            now = clip_now_us();
            if (now >= deadline_us) return false;
            uint64_t rem_ms = (deadline_us - now + 999u) / 1000u;
            uint64_t cap_ms = t->gpu ? 50u : (cancel_ev ? (uint64_t)(INFINITE - 1u) : 1000u);
            DWORD wait_ms = rem_ms > cap_ms ? (DWORD)cap_ms : (DWORD)rem_ms;
            DWORD wr;
            if (cancel_ev) {
                HANDLE hs[2] = { r->ready, cancel_ev };
                wr = WaitForMultipleObjects(2, hs, FALSE, wait_ms);
            } else {
                wr = WaitForSingleObject(r->ready, wait_ms);
            }
            if (wr == WAIT_OBJECT_0) break;
            if (wr != WAIT_TIMEOUT || !t->gpu) return false;
            if (blood_dxgi_removed_reason() != 0) return false;
        }
        if (FAILED(r->status)) return false;
        DWORD flags = r->flags;
        LONGLONG pts = r->pts;
        t->next = r->sample;
        r->sample = NULL;
        if ((flags & MF_SOURCE_READERF_ERROR) ||
            ((flags & MF_SOURCE_READERF_CURRENTMEDIATYPECHANGED) && !checked_format_track(t, video, layout_out)) ||
            pts < -100000000 || pts > (INT64_MAX - 5000000) / 48000) return false;
        t->eof = (flags & MF_SOURCE_READERF_ENDOFSTREAM) != 0;
        int64_t pres_hns = track_presentation_hns(t, video, (int64_t)pts);
        t->at = hns_to_samples(pres_hns);
        if (!video && t->next) {
            DWORD total = 0;
            if (SUCCEEDED(IMFSample_GetTotalLength(t->next, &total)) &&
                total > 0 && (total % 8u) == 0 && total <= CLIP_AUDIO_MAX_SAMPLE_BYTES) {
                audio_snap_at(t, (int64_t)(total / 8u));
            }
        }
    }
    return t->next || t->eof;
}

#ifndef MFT_ENUM_FLAG_UNTRUSTED_STOREMFT
#define MFT_ENUM_FLAG_UNTRUSTED_STOREMFT 0x00000080
#endif

// Keep every decoded picture at its own timestamp when MF inserts a video
// processor (matches crates/isocast-platform-windows/src/media.rs:keep_frame_rate).
static void keep_frame_rate(IMFSourceReader *reader) {
    IMFSourceReaderEx *ex = NULL;
    if (FAILED(IMFSourceReader_QueryInterface(reader, &IID_IMFSourceReaderEx, (void **)&ex)) || !ex) return;
    for (DWORD idx = 0; idx < 8; idx++) {
        GUID cat = {0};
        IMFTransform *mft = NULL;
        if (FAILED(IMFSourceReaderEx_GetTransformForStream(
                ex, MF_SOURCE_READER_FIRST_VIDEO_STREAM, idx, &cat, &mft))) break;
        if (mft) {
            if (IsEqualGUID(&cat, &MFT_CATEGORY_VIDEO_PROCESSOR)) {
                IMFAttributes *mattrs = NULL;
                if (SUCCEEDED(IMFTransform_GetAttributes(mft, &mattrs)) && mattrs) {
                    (void)IMFAttributes_SetUINT32(mattrs, &MF_XVP_DISABLE_FRC, 1);
                    IMFAttributes_Release(mattrs);
                }
            }
            IMFTransform_Release(mft);
        }
    }
    IMFSourceReaderEx_Release(ex);
}

static bool decoder_installed(bool video, const GUID *subtype) {
    GUID cat = video ? MFT_CATEGORY_VIDEO_DECODER : MFT_CATEGORY_AUDIO_DECODER;
    MFT_REGISTER_TYPE_INFO input = {
        .guidMajorType = video ? MFMediaType_Video : MFMediaType_Audio,
        .guidSubtype = *subtype,
    };
    IMFActivate **list = NULL;
    UINT32 count = 0;
    HRESULT hr = MFTEnumEx(cat, MFT_ENUM_FLAG_ALL | MFT_ENUM_FLAG_UNTRUSTED_STOREMFT,
                           &input, NULL, &list, &count);
    if (list) {
        for (UINT32 k = 0; k < count; k++) {
            if (list[k]) IMFActivate_Release(list[k]);
        }
        CoTaskMemFree(list);
    }
    return SUCCEEDED(hr) && count > 0;
}

static void format_codec_tag(const GUID *sub, char *buf, size_t cap) {
    static const struct { const GUID *guid; const char *tag; } known[] = {
        { &MFVideoFormat_H264, "h264" },
        { &MFVideoFormat_HEVC, "hevc" },
        { &MFVideoFormat_VP90, "vp9" },
        { &MFVideoFormat_VP80, "vp8" },
        { &MFVideoFormat_AV1, "av1" },
        { &MFVideoFormat_MPEG2, "mpeg2" },
        { &MFVideoFormat_MP4V, "mp4v" },
        { &MFVideoFormat_MJPG, "mjpg" },
        { &MFVideoFormat_WMV3, "wmv3" },
        { &MFAudioFormat_AAC, "aac" },
        { &MFAudioFormat_MP3, "mp3" },
        { &MFAudioFormat_FLAC, "flac" },
        { &MFAudioFormat_ALAC, "alac" },
        { &MFAudioFormat_Dolby_AC3, "ac3" },
        { &MFAudioFormat_Opus, "opus" },
        { &MFAudioFormat_Vorbis, "vorbis" },
        { &MFAudioFormat_PCM, "pcm" },
        { &MFAudioFormat_Float, "float" },
    };
    for (size_t i = 0; i < ARRAYSIZE(known); i++) {
        if (IsEqualGUID(sub, known[i].guid)) {
            snprintf(buf, cap, "%s", known[i].tag);
            return;
        }
    }
    static const uint8_t base4[8] = { 0x80, 0x00, 0x00, 0xaa, 0x00, 0x38, 0x9b, 0x71 };
    if (sub->Data2 == 0x0000 && sub->Data3 == 0x0010 && memcmp(sub->Data4, base4, 8) == 0) {
        uint8_t fcc[4] = {
            (uint8_t)(sub->Data1 & 0xffu),
            (uint8_t)((sub->Data1 >> 8) & 0xffu),
            (uint8_t)((sub->Data1 >> 16) & 0xffu),
            (uint8_t)((sub->Data1 >> 24) & 0xffu),
        };
        bool ok = true;
        for (int i = 0; i < 4; i++) {
            uint8_t c = fcc[i];
            if (!((c >= '0' && c <= '9') || (c >= 'A' && c <= 'Z') ||
                  (c >= 'a' && c <= 'z') || c == '_' || c == '-' || c == ' ')) {
                ok = false;
            }
        }
        if (ok) {
            int s = 0, e = 4;
            while (s < e && fcc[s] == ' ') s++;
            while (e > s && fcc[e - 1] == ' ') e--;
            if (e > s) {
                snprintf(buf, cap, "fcc:%.*s", e - s, (const char *)(fcc + s));
                return;
            }
        }
    }
    snprintf(buf, cap, "guid:%08lx-%04x-%04x-%02x%02x-%02x%02x%02x%02x%02x%02x",
             (unsigned long)sub->Data1, (unsigned)sub->Data2, (unsigned)sub->Data3,
             sub->Data4[0], sub->Data4[1], sub->Data4[2], sub->Data4[3],
             sub->Data4[4], sub->Data4[5], sub->Data4[6], sub->Data4[7]);
}

static void record_codec_error(char *err, size_t cap, bool video, IMFSourceReader *reader,
                               DWORD stream, HRESULT hr) {
    if (!err || cap == 0 || err[0]) return;
    const char *part = video ? "video" : "audio";
    IMFMediaType *native = NULL;
    GUID sub = {0};
    bool got = SUCCEEDED(IMFSourceReader_GetNativeMediaType(reader, stream, 0, &native)) &&
               native && SUCCEEDED(IMFMediaType_GetGUID(native, &MF_MT_SUBTYPE, &sub));
    if (native) IMFMediaType_Release(native);
    if (!got) {
        snprintf(err, cap, "w\tdecode\t%s\t-\t0x%08lx", part, (unsigned long)(uint32_t)hr);
        return;
    }
    char tag[64];
    format_codec_tag(&sub, tag, sizeof(tag));
    bool uncompressed = IsEqualGUID(&sub, &MFAudioFormat_PCM) || IsEqualGUID(&sub, &MFAudioFormat_Float);
    const char *kind = (!uncompressed && !decoder_installed(video, &sub)) ? "nodec" : "decode";
    snprintf(err, cap, "w\t%s\t%s\t%s\t0x%08lx", kind, part, tag, (unsigned long)(uint32_t)hr);
}

// Forward declaration for background seek on mid-stream software fallback.
static bool seek(Track *t, int64_t pos);

// Attach the shared hardware D3D11 device to a video IMFSourceReader so Media
// Foundation uses DXVA/NVDEC and the GPU video processor (matching
// crates/isocast-platform-windows/src/media.rs). Skipped when forced to
// software, on WARP, or on a removed/retiring device; the DXGI pin lives in
// Track and is released by close_track (or immediately here on failure).
static bool bind_reader_d3d(Track *t, IMFAttributes *attrs) {
    static const GUID multithread_iid = {0x9b7e4e00,0x342c,0x4106,{0xa1,0x9f,0x4f,0x27,0x04,0xf6,0x89,0xf0}};
    if (media_force_sw_env()) return false;
    ID3D11Device *dev = NULL;
    ID3D11DeviceContext *ctx = NULL;
    if (blood_dxgi_acquire(0, &dev, &ctx) != 0) return false;
    bool ok = false;
    int32_t warp = 0, opened = 0;
    if (!blood_dxgi_adapter_info(NULL, NULL, 0, &warp, &opened) || warp ||
        blood_dxgi_device_removed(dev) != 0) goto done;
    ID3D11Multithread *mt = NULL;
    if (FAILED(ID3D11DeviceContext_QueryInterface(ctx, &multithread_iid, (void **)&mt))) goto done;
    blood_dxgi_lock_context();
    ID3D11Multithread_SetMultithreadProtected(mt, TRUE);
    blood_dxgi_unlock_context();
    ID3D11Multithread_Release(mt);
    UINT reset = 0;
    IMFDXGIDeviceManager *mgr = NULL;
    if (FAILED(MFCreateDXGIDeviceManager(&reset, &mgr))) goto done;
    ok = SUCCEEDED(IMFDXGIDeviceManager_ResetDevice(mgr, (IUnknown *)dev, reset)) &&
         SUCCEEDED(IMFAttributes_SetUnknown(attrs, &MF_SOURCE_READER_D3D_MANAGER, (IUnknown *)mgr));
    IMFDXGIDeviceManager_Release(mgr);
done:
    if (ok) t->dxgi_pinned = true;
    else blood_dxgi_release();
    return ok;
}

static bool open_track_into_mode(ClipFile *file, Track *t, bool video, bool gpu, bool advanced_vp,
                                 int64_t *length_out, Layout *layout_out, HANDLE cancel_ev,
                                 bool *missing_out, char *err_out, size_t err_cap) {
    DWORD stream = video ? MF_SOURCE_READER_FIRST_VIDEO_STREAM : MF_SOURCE_READER_FIRST_AUDIO_STREAM;
    IMFAttributes *attrs = NULL;
    IMFMediaType *type = NULL;
    PROPVARIANT length = {0};
    bool ok = false;
    if (missing_out) *missing_out = false;
    *t = (Track){0};
    t->last = -1;
    t->gpu = video && gpu;
    if (cancel_ev && WaitForSingleObject(cancel_ev, 0) == WAIT_OBJECT_0) return false;
    t->read = calloc(1, sizeof(*t->read));
    if (!t->read) return false;
    t->read->iface.lpVtbl = &callbacks;
    t->read->refs = 1;
    t->read->ready = CreateEventW(NULL, FALSE, FALSE, NULL);
    if (!t->read->ready || FAILED(MFCreateAttributes(&attrs, t->gpu ? 4 : 3)) ||
        FAILED(IMFAttributes_SetUnknown(attrs, &MF_SOURCE_READER_ASYNC_CALLBACK, (IUnknown *)&t->read->iface))) goto done;
    if (video) {
        // Prefer the advanced video processor (XVP) on both GPU and CPU paths,
        // matching Rust media.rs:video_attributes, so full-range (pc) color and
        // rotation metadata match across GPU and fallback. open_video_cpu
        // retries once with legacy ENABLE_VIDEO_PROCESSING if CPU XVP rejects
        // a clip.
        const GUID *vp = (t->gpu || advanced_vp)
            ? &MF_SOURCE_READER_ENABLE_ADVANCED_VIDEO_PROCESSING
            : &MF_SOURCE_READER_ENABLE_VIDEO_PROCESSING;
        if (FAILED(IMFAttributes_SetUINT32(attrs, vp, TRUE))) goto done;
        if (t->gpu) {
            if (FAILED(IMFAttributes_SetUINT32(attrs, &MF_READWRITE_ENABLE_HARDWARE_TRANSFORMS, TRUE)) ||
                !bind_reader_d3d(t, attrs)) goto done;
        }
        // Omit MF_READWRITE_ENABLE_HARDWARE_TRANSFORMS on the CPU path so a
        // broken hardware MFT cannot be picked again on fallback or SW mode.
    } else {
        if (FAILED(IMFAttributes_SetUINT32(attrs, &MF_READWRITE_ENABLE_HARDWARE_TRANSFORMS, TRUE))) goto done;
    }
    HRESULT open_hr = E_FAIL;
    if (!open_reader(file, attrs, &t->reader, &open_hr)) {
        if (err_out && err_cap > 0 && !err_out[0]) {
            if (open_hr == MF_E_UNSUPPORTED_BYTESTREAM_TYPE || open_hr == MF_E_INVALID_FILE_FORMAT) {
                bool is_webm = file->name && !_wcsicmp(file->name, L"clip.webm");
                snprintf(err_out, err_cap, "w\tcontainer\tinfo\t%s\t0x%08lx",
                         is_webm ? "webm" : "other", (unsigned long)(uint32_t)open_hr);
            } else {
                snprintf(err_out, err_cap, "w\topen\tinfo\t-\t0x%08lx", (unsigned long)(uint32_t)open_hr);
            }
        }
        goto done;
    }
    if (FAILED(IMFSourceReader_SetStreamSelection(t->reader, MF_SOURCE_READER_ALL_STREAMS, FALSE))) goto done;
    HRESULT sel_hr = IMFSourceReader_SetStreamSelection(t->reader, stream, TRUE);
    if (FAILED(sel_hr)) {
        if (missing_out && sel_hr == MF_E_INVALIDSTREAMNUMBER) *missing_out = true;
        goto done;
    }
    if (FAILED(IMFSourceReader_GetPresentationAttribute(t->reader, MF_SOURCE_READER_MEDIASOURCE, &MF_PD_DURATION, &length)) ||
        length.vt != VT_UI8 || !length.uhVal.QuadPart || length.uhVal.QuadPart > (INT64_MAX - 5000000) / 48000) {
        if (err_out && err_cap > 0 && !err_out[0]) {
            snprintf(err_out, err_cap, "w\tduration\tinfo\t-\t0x00000000");
        }
        goto done;
    }
    if (FAILED(MFCreateMediaType(&type))) goto done;
    int64_t len_samples = (int64_t)((length.uhVal.QuadPart * 48000 + 5000000) / 10000000);
    const GUID *sub = !video ? &MFAudioFormat_Float : (t->gpu ? &MFVideoFormat_ARGB32 : &MFVideoFormat_RGB32);
    if (len_samples <= 0 || len_samples > INT64_MAX / 2 ||
        FAILED(IMFMediaType_SetGUID(type, &MF_MT_MAJOR_TYPE, video ? &MFMediaType_Video : &MFMediaType_Audio)) ||
        FAILED(IMFMediaType_SetGUID(type, &MF_MT_SUBTYPE, sub))) goto done;
    if (!video) {
        if (FAILED(IMFMediaType_SetUINT32(type, &MF_MT_AUDIO_NUM_CHANNELS, 2)) ||
            FAILED(IMFMediaType_SetUINT32(type, &MF_MT_AUDIO_SAMPLES_PER_SECOND, 48000)) ||
            FAILED(IMFMediaType_SetUINT32(type, &MF_MT_AUDIO_BITS_PER_SAMPLE, 32)) ||
            FAILED(IMFMediaType_SetUINT32(type, &MF_MT_AUDIO_BLOCK_ALIGNMENT, 8)) ||
            FAILED(IMFMediaType_SetUINT32(type, &MF_MT_AUDIO_AVG_BYTES_PER_SECOND, 384000))) goto done;
    }
    HRESULT set_hr = IMFSourceReader_SetCurrentMediaType(t->reader, stream, NULL, type);
    if (FAILED(set_hr)) {
        record_codec_error(err_out, err_cap, video, t->reader, stream, set_hr);
        goto done;
    }
    if (video) keep_frame_rate(t->reader);
    if (!checked_format_track(t, video, layout_out)) goto done;
    if (length_out) *length_out = len_samples;
    ok = true;
done:
    PropVariantClear(&length);
    if (attrs) IMFAttributes_Release(attrs);
    if (type) IMFMediaType_Release(type);
    if (!ok) close_track(t);
    return ok;
}

// Open a CPU video reader with XVP first, retrying once with legacy
// MF_SOURCE_READER_ENABLE_VIDEO_PROCESSING so clips accepted only by the
// older Color Converter DSP still play.
static bool open_video_cpu(ClipFile *file, Track *t, int64_t *length_out,
                           Layout *layout_out, HANDLE cancel_ev, bool *missing_out,
                           char *err_out, size_t err_cap) {
    char adv_err[128] = {0};
    bool missing = false;
    if (open_track_into_mode(file, t, true, false, true, length_out, layout_out,
                             cancel_ev, &missing, adv_err, sizeof(adv_err))) {
        return true;
    }
    if (missing) {
        if (missing_out) *missing_out = true;
        return false;
    }
    if (cancel_ev && WaitForSingleObject(cancel_ev, 0) == WAIT_OBJECT_0) return false;
    if (open_track_into_mode(file, t, true, false, false, length_out, layout_out,
                             cancel_ev, missing_out, err_out, err_cap)) {
        return true;
    }
    if (err_out && err_cap > 0 && !err_out[0] && adv_err[0]) {
        snprintf(err_out, err_cap, "%s", adv_err);
    }
    return false;
}

static bool open_track_into(ClipFile *file, Track *t, bool video, bool allow_gpu, int64_t *length_out,
                            Layout *layout_out, HANDLE cancel_ev, bool *missing_out,
                            char *err_out, size_t err_cap, bool *fell_back_out) {
    if (fell_back_out) *fell_back_out = false;
    if (!video) {
        return open_track_into_mode(file, t, false, false, false, length_out, layout_out,
                                    cancel_ev, missing_out, err_out, err_cap);
    }
    if (allow_gpu && !media_force_sw_env()) {
        char gpu_err[128] = {0};
        bool missing = false;
        if (open_track_into_mode(file, t, true, true, true, length_out, layout_out, cancel_ev,
                                 &missing, gpu_err, sizeof(gpu_err))) {
            return true;
        }
        if (missing) {
            if (missing_out) *missing_out = true;
            return false;
        }
        if (cancel_ev && WaitForSingleObject(cancel_ev, 0) == WAIT_OBJECT_0) return false;
        // On failure, report the CPU path's error (matching Rust media.rs:762)
        // so missing-decoder and container hints stay clean without GPU noise.
        if (open_video_cpu(file, t, length_out, layout_out, cancel_ev,
                           missing_out, err_out, err_cap)) {
            if (fell_back_out) *fell_back_out = true;
            return true;
        }
        if (err_out && err_cap > 0 && !err_out[0] && gpu_err[0]) {
            snprintf(err_out, err_cap, "%s", gpu_err);
        }
        return false;
    }
    return open_video_cpu(file, t, length_out, layout_out, cancel_ev,
                          missing_out, err_out, err_cap);
}

static DWORD WINAPI clip_job_thread(LPVOID param) {
    ClipJob *j = (ClipJob *)param;
    uint64_t t0 = clip_now_us();
    bool ok = false;
    HRESULT hr = CoInitializeEx(NULL, COINIT_MULTITHREADED);
    bool com = SUCCEEDED(hr);
    bool mf = (com || hr == RPC_E_CHANGED_MODE) && SUCCEEDED(MFStartup(MF_VERSION, MFSTARTUP_FULL));

    AcquireSRWLockShared(&j->lock);
    bool cancelled = j->cancelled;
    ReleaseSRWLockShared(&j->lock);

    if (mf && !cancelled) {
        uint64_t deadline = clip_now_us() + CLIP_OPEN_WAIT_US;
        if (j->is_open) {
            if (j->mp4) {
                j->has_edits = mp4_read_edits(j->file, &j->edits);
            }
            int64_t len = 0;
            bool has_v = false, vok = true, aok = true;
            if (!j->wav) {
                bool v_missing = false, v_fb = false;
                if (open_track_into(j->file, &j->video, true, !j->force_sw, &len, &j->layout,
                                    j->cancel_event, &v_missing, j->err, sizeof(j->err), &v_fb)) {
                    if (v_fb) j->force_sw = true;
                    size_t need = (size_t)j->layout.w * (size_t)j->layout.h * 4u * 2u;
                    if (!win_video_reserve(need)) {
                        j->oom = true;
                        vok = false;
                    } else {
                        j->video_bytes = need;
                        j->video.has_edit = j->has_edits;
                        j->video.edit = j->edits.video;
                        vok = pull_cancel(&j->video, true, &j->layout, deadline, j->cancel_event);
                        if (!vok && j->video.gpu && blood_dxgi_removed_reason() == 0 &&
                            (!j->cancel_event || WaitForSingleObject(j->cancel_event, 0) != WAIT_OBJECT_0)) {
                            close_track(&j->video);
                            j->force_sw = true;
                            j->err[0] = '\0';
                            if (open_video_cpu(j->file, &j->video, &len, &j->layout,
                                               j->cancel_event, NULL, j->err, sizeof(j->err))) {
                                j->video.has_edit = j->has_edits;
                                j->video.edit = j->edits.video;
                                uint64_t sw_deadline = clip_now_us() + CLIP_OPEN_WAIT_US;
                                vok = pull_cancel(&j->video, true, &j->layout, sw_deadline, j->cancel_event);
                            }
                        }
                        has_v = vok;
                    }
                } else if (!v_missing) {
                    vok = false;
                }
            }
            if (vok && has_v && !j->want_audio) {
                IMFMediaType *atype = NULL;
                if (SUCCEEDED(IMFSourceReader_GetNativeMediaType(j->video.reader, MF_SOURCE_READER_FIRST_AUDIO_STREAM, 0, &atype))) {
                    IMFMediaType_Release(atype);
                    j->file_has_audio = true;
                }
            }
            if (vok && (j->want_audio || !has_v)) {
                int64_t alen = 0;
                bool a_missing = false;
                if (open_track_into(j->file, &j->audio, false, false, &alen, NULL, j->cancel_event, &a_missing, j->err, sizeof(j->err), NULL)) {
                    j->file_has_audio = true;
                    if (len == 0) len = alen;
                    if (j->want_audio) {
                        j->audio.has_edit = j->has_edits;
                        j->audio.edit = j->edits.audio;
                        aok = pull_cancel(&j->audio, false, NULL, deadline, j->cancel_event);
                    } else {
                        close_track(&j->audio);
                    }
                } else if (!(a_missing && has_v)) {
                    aok = false;
                }
            }
            ok = vok && aok && (has_v || j->file_has_audio) && len > 0;
            if (ok) j->length = len;
        } else if (!j->restart_audio) {
            bool v_fb = false;
            ok = open_track_into(j->file, &j->video, true, !j->force_sw, NULL, &j->layout,
                                 j->cancel_event, NULL, NULL, 0, &v_fb);
            if (v_fb) j->force_sw = true;
            if (ok) {
                j->video.has_edit = j->has_edits;
                j->video.edit = j->edits.video;
                if (j->seek_pos > 0) {
                    j->video.has_rebase = j->has_rebase;
                    j->video.rebase_hns = j->rebase_hns;
                    ok = seek(&j->video, j->seek_pos);
                }
                if (ok) ok = pull_cancel(&j->video, true, &j->layout, deadline, j->cancel_event);
                if (!ok && j->video.gpu && blood_dxgi_removed_reason() == 0 &&
                    (!j->cancel_event || WaitForSingleObject(j->cancel_event, 0) != WAIT_OBJECT_0)) {
                    close_track(&j->video);
                    j->force_sw = true;
                    if (open_video_cpu(j->file, &j->video, NULL, &j->layout,
                                       j->cancel_event, NULL, NULL, 0)) {
                        j->video.has_edit = j->has_edits;
                        j->video.edit = j->edits.video;
                        ok = true;
                        if (j->seek_pos > 0) {
                            j->video.has_rebase = j->has_rebase;
                            j->video.rebase_hns = j->rebase_hns;
                            ok = seek(&j->video, j->seek_pos);
                        }
                        if (ok) {
                            uint64_t sw_deadline = clip_now_us() + CLIP_OPEN_WAIT_US;
                            ok = pull_cancel(&j->video, true, &j->layout, sw_deadline, j->cancel_event);
                        }
                    }
                }
            }
        } else {
            ok = open_track_into(j->file, &j->audio, false, false, NULL, NULL, j->cancel_event, NULL, NULL, 0, NULL);
            if (ok) {
                j->audio.has_edit = j->has_edits;
                j->audio.edit = j->edits.audio;
                ok = pull_cancel(&j->audio, false, NULL, deadline, j->cancel_event);
            }
        }
    }

    uint64_t t1 = clip_now_us();
    AcquireSRWLockShared(&j->lock);
    bool dead = j->cancelled || !ok;
    ReleaseSRWLockShared(&j->lock);
    if (dead) {
        ok = false;
        close_track(&j->video);
        close_track(&j->audio);
    }
    AcquireSRWLockExclusive(&j->lock);
    j->ok = ok && !j->cancelled;
    j->elapsed_us = (t1 > t0) ? (t1 - t0) : 0u;
    j->done = true;
    ReleaseSRWLockExclusive(&j->lock);

    if (j->counted_restart) {
        AcquireSRWLockExclusive(&g_bg_lock);
        if (g_bg_restarts > 0) g_bg_restarts--;
        ReleaseSRWLockExclusive(&g_bg_lock);
    }
    job_release(j);
    if (mf) MFShutdown();
    if (com) CoUninitialize();
    return 0;
}

static DWORD WINAPI win_bg_worker_main(LPVOID param) {
    (void)param;
    for (;;) {
        AcquireSRWLockExclusive(&g_bg_lock);
        while (g_bg_q_len == 0) SleepConditionVariableSRW(&g_bg_cond, &g_bg_lock, INFINITE, 0);
        ClipJob *j = g_bg_queue[g_bg_q_head];
        g_bg_queue[g_bg_q_head] = NULL;
        g_bg_q_head = (g_bg_q_head + 1u) % CLIP_BG_QUEUE_CAP;
        g_bg_q_len--;
        ReleaseSRWLockExclusive(&g_bg_lock);
        (void)clip_job_thread(j);
    }
    return 0;
}

static BOOL CALLBACK win_bg_init_once(PINIT_ONCE once, PVOID param, PVOID *ctx) {
    (void)once; (void)param; (void)ctx;
    int started = 0;
    for (int k = 0; k < CLIP_BG_WORKERS; k++) {
        HANDLE th = CreateThread(NULL, 0, win_bg_worker_main, NULL, 0, NULL);
        if (th) { CloseHandle(th); started++; }
    }
    g_bg_pool_ok = (started > 0);
    return TRUE;
}

static ClipJob *win_bg_submit_ex(const Clip *c, bool is_open, bool restart_audio, bool *busy_out) {
    if (busy_out) *busy_out = false;
    InitOnceExecuteOnce(&g_bg_once, win_bg_init_once, NULL, NULL);
    if (!g_bg_pool_ok || !c->file) {
        if (!g_bg_pool_ok && busy_out) *busy_out = true;
        return NULL;
    }
    AcquireSRWLockExclusive(&g_bg_lock);
    if (g_bg_q_len >= CLIP_BG_QUEUE_CAP || (!is_open && g_bg_restarts >= CLIP_BG_MAX_RESTARTS)) {
        ReleaseSRWLockExclusive(&g_bg_lock);
        if (busy_out) *busy_out = true;
        return NULL;
    }
    if (!is_open) g_bg_restarts++;
    ReleaseSRWLockExclusive(&g_bg_lock);

    ClipJob *j = calloc(1, sizeof(*j));
    if (!j) { if (busy_out) *busy_out = true; goto fail_count; }
    InitializeSRWLock(&j->lock);
    j->refs = 2; // 1 for media thread, 1 for worker thread
    j->cancel_event = CreateEventW(NULL, TRUE, FALSE, NULL);
    if (!j->cancel_event) { free(j); if (busy_out) *busy_out = true; goto fail_count; }
    j->file = c->file;
    InterlockedIncrement(&j->file->refs);
    j->is_open = is_open;
    j->restart_audio = restart_audio;
    j->want_audio = c->want_audio;
    j->wav = c->wav;
    j->mp4 = c->mp4;
    j->force_sw = c->force_sw;
    if (!is_open && !restart_audio && c->v_sw_pending) {
        j->seek_pos = c->v_sw_seek_pos;
        j->has_rebase = c->v_sw_has_rebase;
        j->rebase_hns = c->v_sw_rebase_hns;
    }
    j->has_edits = c->has_edits;
    j->edits = c->edits;
    j->counted_restart = !is_open;
    AcquireSRWLockExclusive(&g_bg_lock);
    if (g_bg_q_len >= CLIP_BG_QUEUE_CAP) {
        if (!is_open && g_bg_restarts > 0) g_bg_restarts--;
        ReleaseSRWLockExclusive(&g_bg_lock);
        j->refs = 0;
        job_destroy(j);
        if (busy_out) *busy_out = true;
        return NULL;
    }
    g_bg_queue[(g_bg_q_head + g_bg_q_len) % CLIP_BG_QUEUE_CAP] = j;
    g_bg_q_len++;
    ReleaseSRWLockExclusive(&g_bg_lock);
    WakeConditionVariable(&g_bg_cond);
    return j;
fail_count:
    if (!is_open) {
        AcquireSRWLockExclusive(&g_bg_lock);
        if (g_bg_restarts > 0) g_bg_restarts--;
        ReleaseSRWLockExclusive(&g_bg_lock);
    }
    return NULL;
}

static ClipJob *win_bg_submit(const Clip *c, bool is_open, bool restart_audio) {
    return win_bg_submit_ex(c, is_open, restart_audio, NULL);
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

static uint32_t clip_u32_le(const uint8_t *p) {
    return (uint32_t)p[0] | ((uint32_t)p[1] << 8) | ((uint32_t)p[2] << 16) | ((uint32_t)p[3] << 24);
}

static bool clip_ascii_prefix_ci(const uint8_t *p, size_t n, const char *lit) {
    size_t m = strlen(lit);
    if (n < m) return false;
    for (size_t i = 0; i < m; ++i) {
        unsigned char a = p[i];
        unsigned char b = (unsigned char)lit[i];
        if (a >= 'A' && a <= 'Z') a = (unsigned char)(a - 'A' + 'a');
        if (a != b) return false;
    }
    return true;
}

static bool is_still_magic(const uint8_t *p, size_t n, int64_t file_size) {
    if (n >= 3 && p[0] == 0xFF && p[1] == 0xD8 && p[2] == 0xFF) return true;
    if (n >= 8 && memcmp(p, "\x89PNG\r\n\x1a\n", 8) == 0) return true;
    if (n >= 6 && (memcmp(p, "GIF87a", 6) == 0 || memcmp(p, "GIF89a", 6) == 0)) return true;
    if (n >= 12 && memcmp(p, "RIFF", 4) == 0 && memcmp(p + 8, "WEBP", 4) == 0) return true;
    if (n >= 26 && p[0] == 'B' && p[1] == 'M' &&
        p[6] == 0 && p[7] == 0 && p[8] == 0 && p[9] == 0) {
        uint32_t dib = clip_u32_le(p + 14);
        if (dib == 12u || dib == 40u || dib == 52u || dib == 56u || dib == 108u || dib == 124u) return true;
    }
    if (n >= 4 && ((p[0] == 'I' && p[1] == 'I' && (p[2] == 42 || p[2] == 43) && p[3] == 0) ||
                   (p[0] == 'M' && p[1] == 'M' && p[2] == 0 && (p[3] == 42 || p[3] == 43)))) return true;
    if (n >= 4 && memcmp(p, "qoif", 4) == 0) return true;
    if (n >= 6 && memcmp(p, "8BPS\x00", 5) == 0 && (p[5] == 1 || p[5] == 2)) return true;
    if (n >= 4 && p[0] == 0x76 && p[1] == 0x2F && p[2] == 0x31 && p[3] == 0x01) return true;
    if ((n >= 12 && memcmp(p, "\x00\x00\x00\x0cjP  \r\n\x87\n", 12) == 0) ||
        (n >= 4 && p[0] == 0xFF && p[1] == 0x4F && p[2] == 0xFF && p[3] == 0x51)) return true;
    if ((n >= 2 && p[0] == 0xFF && p[1] == 0x0A) ||
        (n >= 12 && memcmp(p, "\x00\x00\x00\x0cJXL \r\n\x87\n", 12) == 0)) return true;
    if (n >= 3 && p[0] == 'P' && p[1] >= '1' && p[1] <= '7' &&
        (p[2] == ' ' || p[2] == '\t' || p[2] == '\r' || p[2] == '\n' || p[2] == '#')) return true;
    if (n >= 8 && memcmp(p, "DDS \x7c\x00\x00\x00", 8) == 0) return true;
    if ((n >= 10 && memcmp(p, "#?RADIANCE", 10) == 0) ||
        (n >= 6 && memcmp(p, "#?RGBE", 6) == 0)) return true;
    if (n >= 12 && memcmp(p + 4, "ftyp", 4) == 0) {
        static const char *const img_brands[] = {
            "mif1", "msf1", "heic", "heix", "heim", "heis",
            "avif", "avis", "jxl ", "jp2 ", "jpx ", "jpm ", NULL
        };
        for (size_t k = 0; img_brands[k]; ++k) {
            if (memcmp(p + 8, img_brands[k], 4) == 0) return true;
        }
    }
    if (n >= 22 && p[0] == 0 && p[1] == 0 && (p[2] == 1 || p[2] == 2) && p[3] == 0) {
        uint16_t cnt = (uint16_t)((uint16_t)p[4] | ((uint16_t)p[5] << 8));
        uint32_t img_sz = clip_u32_le(p + 14);
        uint32_t img_off = clip_u32_le(p + 18);
        if (cnt >= 1u && cnt <= 64u && p[9] == 0 && img_sz > 0 &&
            img_off >= 6u + (uint32_t)cnt * 16u &&
            (int64_t)img_off + (int64_t)img_sz <= file_size) {
            return true;
        }
    }
    if (n >= 3 && p[0] == 0x1F && p[1] == 0x8B && p[2] == 0x08) return true;
    size_t off = 0;
    if (n >= 3 && p[0] == 0xEF && p[1] == 0xBB && p[2] == 0xBF) off = 3;
    while (off < n && (p[off] == ' ' || p[off] == '\t' || p[off] == '\r' || p[off] == '\n')) ++off;
    if (clip_ascii_prefix_ci(p + off, n - off, "<svg") ||
        clip_ascii_prefix_ci(p + off, n - off, "<?xml") ||
        clip_ascii_prefix_ci(p + off, n - off, "<!doctype") ||
        clip_ascii_prefix_ci(p + off, n - off, "/* xpm */")) {
        return true;
    }
    return false;
}

static int clip_poll_open(Clip *c) {
    if (c->open) return 1;
    if (c->open_failed || !c->opening || !c->open_job) return -1;
    ClipJob *j = c->open_job;
    AcquireSRWLockShared(&j->lock);
    bool done = j->done;
    bool ok = j->ok;
    ReleaseSRWLockShared(&j->lock);
    if (!done) return 0;

    c->open_job = NULL;
    c->opening = false;
    if (!ok) {
        c->open_oom = j->oom;
        c->open_failed = true;
        memcpy(c->err, j->err, sizeof(c->err));
        c->err[sizeof(c->err) - 1u] = '\0';
        job_release(j);
        return -1;
    }
    c->has_edits = j->has_edits;
    c->edits = j->edits;
    c->length = j->length;
    c->video_bytes = j->video_bytes;
    j->video_bytes = 0;
    c->file_has_audio = j->file_has_audio;
    if (j->force_sw) c->force_sw = true;
    c->layout = j->layout;
    c->video = j->video;
    j->video = (Track){0};
    c->audio = j->audio;
    j->audio = (Track){0};
    job_release(j);

    if (c->video.reader) {
        c->v_pass_from_zero = true;
        if (c->loop && c->length <= CLIP_VLOOP_MAX_SAMPLES) c->vloop_ok = true;
    }
    if (c->audio.reader) {
        c->pcm = calloc(CACHE, 2 * sizeof(float));
        if (!c->pcm) {
            close_audio_track(&c->audio);
            close_track(&c->video);
            c->open_failed = true;
            return -1;
        }
        if (c->loop && c->length <= CLIP_AUDIO_LOOP_MAX) {
            c->loop_pcm = calloc((size_t)c->length, 2 * sizeof(float));
            if (!c->loop_pcm) {
                close_audio_track(&c->audio);
                close_track(&c->video);
                c->open_failed = true;
                return -1;
            }
        }
    }
    c->open = true;
    return 1;
}

bool iso_clip_open(uint32_t i, const char *src, size_t n, double speed, bool loop, bool audio) {
    WCHAR path[4096];
    if (i >= LIMIT) return false;
    Clip *c = &clips[i];
    c->open_busy = false;
    c->open_oom = false;
    c->err[0] = '\0';
    // Empty path explicitly closes one slot while leaving all other slots open.
    if (!src || n == 0) {
        close_clip(c);
        return false;
    }
    if (n < 4 || n > 16384 || memchr(src, 0, n) || !(speed > 0 && speed <= 8)) return false;
    int len = MultiByteToWideChar(CP_UTF8, MB_ERR_INVALID_CHARS, src, (int)n, path, ARRAYSIZE(path) - 1);
    if (len < 4 || path[1] != ':' || (path[2] != '\\' && path[2] != '/')) return false;
    path[len] = 0;
    const WCHAR *ext = wcsrchr(path, '.');
    if (!ext || wcschr(path + 2, ':') || !local_drive(path)) return false;
    bool wav = false, mp4 = false;
    const WCHAR *name, *mime;
    if (!_wcsicmp(ext, L".wav")) { wav = true; name = L"clip.wav"; mime = L"audio/wav"; }
    else if (!_wcsicmp(ext, L".m4a")) { wav = true; mp4 = true; name = L"clip.m4a"; mime = L"audio/mp4"; }
    else if (!_wcsicmp(ext, L".mp3")) { wav = true; name = L"clip.mp3"; mime = L"audio/mpeg"; }
    else if (!_wcsicmp(ext, L".mp4")) { mp4 = true; name = L"clip.mp4"; mime = L"video/mp4"; }
    else if (!_wcsicmp(ext, L".mov")) { mp4 = true; name = L"clip.mov"; mime = L"video/quicktime"; }
    else if (!_wcsicmp(ext, L".m4v")) { mp4 = true; name = L"clip.m4v"; mime = L"video/mp4"; }
    else if (!_wcsicmp(ext, L".mkv")) { name = L"clip.mkv"; mime = L"video/x-matroska"; }
    else if (!_wcsicmp(ext, L".webm")) { name = L"clip.webm"; mime = L"video/webm"; }
    else return false;

    close_clip(c);
    InitOnceExecuteOnce(&g_bg_once, win_bg_init_once, NULL, NULL);
    AcquireSRWLockShared(&g_bg_lock);
    bool qfull = !g_bg_pool_ok || g_bg_q_len >= CLIP_BG_QUEUE_CAP;
    ReleaseSRWLockShared(&g_bg_lock);
    if (qfull) {
        c->open_busy = true;
        return false;
    }
    c->file = open_file(path, name, mime);
    if (!c->file || c->file->size <= 0) {
        close_clip(c);
        return false;
    }
    uint8_t head[512];
    DWORD got = 0;
    DWORD want = (DWORD)min(c->file->size, (int64_t)sizeof(head));
    OVERLAPPED at = {0};
    if (!ReadFile(c->file->handle, head, want, &got, &at) || got == 0 ||
        is_still_magic(head, got, c->file->size)) {
        close_clip(c);
        return false;
    }
    HRESULT hr = CoInitializeEx(NULL, COINIT_MULTITHREADED);
    if (FAILED(hr) && hr != RPC_E_CHANGED_MODE) {
        close_clip(c);
        return false;
    }
    c->com = SUCCEEDED(hr);
    c->mf = SUCCEEDED(MFStartup(MF_VERSION, MFSTARTUP_FULL));
    if (!c->mf) {
        close_clip(c);
        return false;
    }
    c->speed = speed;
    c->loop = loop;
    c->want_audio = audio;
    c->wav = wav;
    c->mp4 = mp4;
    c->audio_max = -1;
    c->vloop_cur_idx = -1;
    bool busy = false;
    c->open_job = win_bg_submit_ex(c, true, false, &busy);
    if (!c->open_job) {
        close_clip(c);
        c->open_busy = busy;
        return false;
    }
    c->opening = true;
    return true;
}

int32_t iso_clip_info(uint32_t i, uint32_t *flags, uint64_t *length) {
    if (i >= LIMIT || !flags || !length) return -1;
    Clip *c = &clips[i];
    if (c->open_busy) return -2;
    int open_state = clip_poll_open(c);
    if (open_state == 0) return 0;
    if (open_state < 0) return c->open_oom ? -3 : -1;
    uint32_t fl = 0u;
    if (c->video.reader || c->v_sw_pending || c->v_sw_failed || c->v_single_frame || c->vloop_ready) fl |= 1u;
    if (c->audio.reader || c->loop_ready) fl |= 2u;
    if (c->file_has_audio || c->audio.reader || c->loop_ready) fl |= 4u;
    *flags = fl;
    *length = (c->length > 0) ? (uint64_t)c->length : 0u;
    return 1;
}

uint64_t iso_clip_error(const uint8_t *args, size_t alen, uint8_t *out, size_t cap) {
    if (!args || alen == 0 || alen > 4u || !out || cap < 16u) return 0;
    uint32_t idx = 0;
    for (size_t k = 0; k < alen; ++k) {
        if (args[k] < '0' || args[k] > '9') return 0;
        idx = idx * 10u + (uint32_t)(args[k] - '0');
    }
    if (idx >= LIMIT) return 0;
    const Clip *c = &clips[idx];
    if (!c->err[0]) return 0;
    size_t len = strlen(c->err);
    if (len >= cap) len = cap - 1u;
    memcpy(out, c->err, len);
    out[len] = '\0';
    return (uint64_t)len;
}

void iso_clip_hold(uint32_t i) {
    if (i >= LIMIT) return;
    Clip *c = &clips[i];
    if (!c->open || !c->image) return;
    if (c->file) InterlockedExchange(&c->file->cancelled, 1);
    job_cancel_and_release(&c->v_job);
    job_cancel_and_release(&c->a_job);
    vloop_free(c);
    gpu_pool_free(c);
    c->v_sw_pending = false;
    close_audio_track(&c->audio);
    close_track(&c->video);
    if (c->file) { release_file(c->file); c->file = NULL; }
    free(c->pcm);
    c->pcm = NULL;
    free(c->loop_pcm);
    c->loop_pcm = NULL;
    c->loop_ready = false;
    c->a_epoch_done = false;
    c->a_throttled = false;
    c->a_pending_slow = false;
    c->a_discarding = false;
    c->a_load_at_us = 0;
    c->a_load_pct = 0;
    c->a_heavy_streak = 0;
    if (!c->v_single_frame && c->video_bytes > 1u) {
        size_t drop = c->video_bytes / 2u;
        win_video_release(drop);
        c->video_bytes -= drop;
    }
    c->v_single_frame = true;
}

static bool seek(Track *t, int64_t pos) {
    PROPVARIANT v = {0};
    v.vt = VT_I8;
    int64_t target_hns = pos * 10000000 / 48000;
    if (t->has_rebase && pos > 0) {
        target_hns += t->rebase_hns;
        if (target_hns < 0) target_hns = 0;
    }
    v.hVal.QuadPart = target_hns;
    if (t->next) IMFSample_Release(t->next);
    t->next = NULL;
    t->eof = false;
    t->has_audio_end = false;
    t->audio_end = 0;
    return SUCCEEDED(IMFSourceReader_SetCurrentPosition(t->reader, &GUID_NULL, &v));
}

static void advance(Track *t) {
    IMFSample_Release(t->next);
    t->next = NULL;
}

// Copy a GPU-decoded ARGB32 (B8G8R8A8_UNORM) sample into a pooled D3D11
// texture and release MF's buffer immediately so its sample allocator never
// runs dry (MF_E_SAMPLEALLOCATOR_EMPTY). A pooled slot is reused only when its
// external COM refcount is 1 (no active bind_external, alias_external, vloop,
// or copy_surface holder), and CopySubresourceRegion runs on the shared D3D11
// immediate context under blood_dxgi_lock_context(), ordered after every prior
// compositor draw and encoder input copy.
static bool upload_dxgi(Clip *c, IMFSample *sample, Layout src, bool *handled) {
    static const GUID dxgi_buffer_iid = {0xe7174cfa,0x1c9e,0x48b1,{0x88,0x66,0x62,0x62,0x26,0xbf,0xc2,0x58}};
    static const GUID tex2d_iid = {0x6f15aaf2,0xd208,0x4e89,{0x9a,0xb4,0x48,0x95,0x35,0xd3,0x4f,0x9c}};
    *handled = false;
    IMFMediaBuffer *buf = NULL;
    if (FAILED(IMFSample_GetBufferByIndex(sample, 0, &buf))) return false;
    IMFDXGIBuffer *dxgi = NULL;
    if (FAILED(IMFMediaBuffer_QueryInterface(buf, &dxgi_buffer_iid, (void **)&dxgi))) {
        IMFMediaBuffer_Release(buf);
        return false;
    }
    *handled = true;
    bool ok = false;
    ID3D11Texture2D *src_tex = NULL;
    UINT sub = 0;
    if (FAILED(IMFDXGIBuffer_GetSubresourceIndex(dxgi, &sub)) ||
        FAILED(IMFDXGIBuffer_GetResource(dxgi, &tex2d_iid, (void **)&src_tex)) || !src_tex) goto done;
    D3D11_TEXTURE2D_DESC sd;
    ID3D11Texture2D_GetDesc(src_tex, &sd);
    if (sd.Format != DXGI_FORMAT_B8G8R8A8_UNORM || sd.MipLevels != 1 || sub >= sd.ArraySize ||
        sd.SampleDesc.Count != 1 || sd.SampleDesc.Quality != 0 ||
        sd.Usage != D3D11_USAGE_DEFAULT || sd.CPUAccessFlags != 0 ||
        !src.w || !src.h || src.x > sd.Width || src.w > sd.Width - src.x ||
        src.y > sd.Height || src.h > sd.Height - src.y) goto done;
    ID3D11Device *dev = NULL;
    ID3D11DeviceContext *ctx = NULL;
    if (blood_dxgi_acquire(0, &dev, &ctx) != 0) goto done;
    ID3D11Texture2D *dst = NULL;
    if (blood_dxgi_device_removed(dev) == 0) {
        ID3D11Device *owner = NULL;
        ID3D11Texture2D_GetDevice(src_tex, &owner);
        bool same = (owner == dev);
        if (owner) ID3D11Device_Release(owner);
        if (same) {
            int free_slot = -1;
            for (unsigned k = 0; k < 4u; k++) {
                ID3D11Texture2D *cand = c->gpu_pool[k];
                if (!cand) { if (free_slot < 0) free_slot = (int)k; continue; }
                if (cand == c->image) continue;
                ID3D11Texture2D_AddRef(cand);
                ULONG refs = ID3D11Texture2D_Release(cand);
                if (refs != 1u) continue;
                D3D11_TEXTURE2D_DESC cd;
                ID3D11Texture2D_GetDesc(cand, &cd);
                ID3D11Device *cowner = NULL;
                ID3D11Texture2D_GetDevice(cand, &cowner);
                bool csame = (cowner == dev);
                if (cowner) ID3D11Device_Release(cowner);
                if (csame && cd.Width == src.w && cd.Height == src.h) {
                    ID3D11Texture2D_AddRef(cand);
                    dst = cand;
                    break;
                }
                if (free_slot < 0) free_slot = (int)k;
            }
            if (!dst) {
                D3D11_TEXTURE2D_DESC dd = {src.w, src.h, 1, 1, DXGI_FORMAT_B8G8R8A8_UNORM, {1, 0},
                    D3D11_USAGE_DEFAULT, D3D11_BIND_SHADER_RESOURCE, 0, 0};
                if (SUCCEEDED(ID3D11Device_CreateTexture2D(dev, &dd, NULL, &dst)) && free_slot >= 0) {
                    if (c->gpu_pool[free_slot]) ID3D11Texture2D_Release(c->gpu_pool[free_slot]);
                    ID3D11Texture2D_AddRef(dst);
                    c->gpu_pool[free_slot] = dst;
                }
            }
            if (dst) {
                D3D11_BOX box = {src.x, src.y, 0, src.x + src.w, src.y + src.h, 1};
                blood_dxgi_lock_context();
                ID3D11DeviceContext_CopySubresourceRegion(ctx, (ID3D11Resource *)dst,
                    0, 0, 0, 0, (ID3D11Resource *)src_tex, sub, &box);
                blood_dxgi_unlock_context();
                ok = true;
            }
        }
    }
    blood_dxgi_release();
    if (ok) {
        if (c->image) ID3D11Texture2D_Release(c->image);
        c->image = dst;
        c->w = src.w;
        c->h = src.h;
    } else if (dst) {
        ID3D11Texture2D_Release(dst);
    }
done:
    if (src_tex) ID3D11Texture2D_Release(src_tex);
    IMFDXGIBuffer_Release(dxgi);
    IMFMediaBuffer_Release(buf);
    return ok;
}

// MF RGB32 is BGRX. Normalize bottom-up DIBs, padding and the undefined
// alpha byte before handing an immutable frame to the compositor.
static bool upload(Clip *c, IMFSample *sample, Layout src) {
    if (c->video.gpu) {
        bool handled = false;
        bool gok = upload_dxgi(c, sample, src, &handled);
        if (handled) return gok;
    }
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
        if (llabs((long long)stride) * src.rows > len) goto done;
        top = stride < 0 ? base - (ptrdiff_t)(src.rows - 1) * stride : base;
    }
    if (!base || !top || (uintptr_t)top < (uintptr_t)base ||
        (uintptr_t)top - (uintptr_t)base >= len || llabs((long long)stride) < 4 * (src.x + src.w) ||
        llabs((long long)stride) > 65536) goto done;
    int64_t first = (int64_t)((uintptr_t)top - (uintptr_t)base) + (int64_t)src.y * stride + src.x * 4;
    int64_t last = first + (int64_t)(src.h - 1) * stride;
    if (min(first, last) < 0 || max(first, last) + 4 * src.w > len) goto done;
    pixels = malloc((size_t)src.w * src.h * 4);
    if (!pixels) goto done;
    for (UINT y = 0; y < src.h; y++) {
        BYTE *row = pixels + (size_t)y * src.w * 4;
        memcpy(row, base + first + (ptrdiff_t)y * stride, (size_t)src.w * 4);
        for (UINT x = 0; x < src.w; x++) row[x * 4 + 3] = 255;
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

static void vloop_append(Clip *c, int64_t pts, ID3D11Texture2D *tex, UINT w, UINT h) {
    if (!c->vloop_ok || c->vloop_ready || !c->v_pass_from_zero || !tex) return;
    size_t bytes = (size_t)w * (size_t)h * 4u;
    if (c->vloop_count >= CLIP_VLOOP_MAX_FRAMES ||
        bytes > CLIP_VLOOP_MAX_BYTES ||
        c->vloop_bytes + bytes > CLIP_VLOOP_MAX_BYTES ||
        !win_vloop_reserve(bytes)) {
        vloop_free(c);
        return;
    }
    if (c->vloop_count == c->vloop_cap) {
        size_t ncap = c->vloop_cap ? c->vloop_cap * 2u : 8u;
        if (ncap > CLIP_VLOOP_MAX_FRAMES) ncap = CLIP_VLOOP_MAX_FRAMES;
        VLoopFrame *nf = realloc(c->vloop_frames, ncap * sizeof(VLoopFrame));
        if (!nf) { win_vloop_release(bytes); vloop_free(c); return; }
        c->vloop_frames = nf;
        c->vloop_cap = ncap;
    }
    ID3D11Texture2D_AddRef(tex);
    c->vloop_frames[c->vloop_count++] = (VLoopFrame){ pts, tex, w, h, bytes };
    c->vloop_bytes += bytes;
}

static void vloop_maybe_seal(Clip *c) {
    Track *t = &c->video;
    if (!c->loop || !t->eof || !c->image || !c->v_pass_from_zero || c->v_pass_incomplete) return;
    if (c->v_pass_frames == 1u) {
        c->v_single_frame = true;
        vloop_free(c);
        gpu_pool_free(c);
        job_cancel_and_release(&c->v_job);
        close_track(&c->video);
        return;
    }
    if (c->vloop_ok && c->vloop_count >= 2u) {
        c->vloop_ready = true;
        c->vloop_cur_idx = -1;
        gpu_pool_free(c);
        job_cancel_and_release(&c->v_job);
        close_track(&c->video);
    }
}

static void video_maybe_prefetch(Clip *c, int64_t pos, bool sub_frame_loop) {
    if (!c->loop || sub_frame_loop || c->v_single_frame || c->vloop_ready || c->vloop_ok) return;
    if (c->v_job || !c->video.reader) return;
    if (clip_now_us() < c->v_restart_not_before_us) return;
    int64_t lead = c->length / 2;
    if (lead > CLIP_PREFETCH_LEAD_SAMPLES) lead = CLIP_PREFETCH_LEAD_SAMPLES;
    if (!c->video.eof && pos + lead < c->length) return;
    c->v_job = win_bg_submit(c, false, false);
}

static int video_try_swap_restart(Clip *c) {
    if (!c->v_job) {
        if (clip_now_us() >= c->v_restart_not_before_us) {
            c->v_job = win_bg_submit(c, false, false);
        }
        return 0;
    }
    ClipJob *j = c->v_job;
    AcquireSRWLockShared(&j->lock);
    bool done = j->done;
    bool ok = j->ok;
    uint64_t elapsed = j->elapsed_us;
    ReleaseSRWLockShared(&j->lock);
    if (!done) return 0;

    c->v_job = NULL;
    if (elapsed > CLIP_SLOW_RESTART_US) {
        uint64_t cd = elapsed > CLIP_MAX_COOLDOWN_US ? CLIP_MAX_COOLDOWN_US : elapsed;
        c->v_restart_not_before_us = clip_now_us() + cd;
    }
    if (!ok) {
        if (c->v_sw_pending) {
            c->v_sw_pending = false;
            c->v_sw_failed = true;
            c->v_wrap_waiting = false;
        }
        c->v_restart_not_before_us = clip_now_us() + 2000000u;
        job_release(j);
        return -1;
    }
    if (j->force_sw) c->force_sw = true;
    bool from_zero = (j->seek_pos == 0);
    close_track(&c->video);
    c->video = j->video;
    j->video = (Track){0};
    if (!c->video.gpu) gpu_pool_free(c);
    c->layout = j->layout;
    job_release(j);

    c->v_sw_pending = false;
    c->v_sw_failed = false;
    c->v_sw_seek_pos = 0;
    if (!from_zero) {
        vloop_free(c);
    } else if (c->vloop_ok && !c->vloop_ready) {
        vloop_free(c);
        c->vloop_ok = true;
    }
    c->v_wrap_waiting = false;
    c->v_pass_from_zero = from_zero;
    c->v_pass_frames = 0;
    c->v_pass_incomplete = false;
    return 1;
}

// Switch a clip whose GPU video reader failed after opening to a software
// reader on a background worker, releasing the GPU reader and its DXGI pin
// immediately. The caller holds the last good frame (or reports loading, 3u)
// until the software reader finishes opening and seeking to pos.
static bool video_begin_sw_fallback(Clip *c, int64_t pos) {
    if (!c->video.gpu || !c->file || blood_dxgi_removed_reason() != 0) return false;
    c->v_sw_has_rebase = c->video.has_rebase;
    c->v_sw_rebase_hns = c->video.rebase_hns;
    c->v_sw_seek_pos = pos > 0 ? pos : 0;
    c->force_sw = true;
    c->v_sw_pending = true;
    c->v_sw_failed = false;
    c->v_wrap_waiting = true;
    job_cancel_and_release(&c->v_job);
    close_track(&c->video);
    gpu_pool_free(c);
    vloop_free(c);
    c->v_restart_not_before_us = 0;
    c->v_job = win_bg_submit(c, false, false);
    return true;
}

bool iso_clip_frame(uint32_t i, uint64_t token, uint64_t slot, UINT fps, UINT *w, UINT *h) {
    if (i >= LIMIT || !w || !h || slot > UINT32_MAX) return false;
    Clip *c = &clips[i];
    int open_state = clip_poll_open(c);
    if (token == 0 && fps == 0) {
        if (open_state == 0) { *w = 3u; return false; }
        if (open_state < 0) { *w = 4u; return false; }
        // slot == 1 prefetches a background rewind while an outgoing clip finishes playing.
        if (slot == 1 && c->video.reader && !c->v_single_frame && !c->vloop_ready &&
            !c->v_job && c->has_last_raw_pos && c->last_slot > 0 &&
            clip_now_us() >= c->v_restart_not_before_us) {
            c->v_job = win_bg_submit(c, false, false);
        }
        *w = (c->video.reader || c->v_sw_pending || c->v_sw_failed || c->v_single_frame || c->vloop_ready) ? 0u : 5u;
        *h = 0u;
        return true;
    }
    if (!fps) return false;
    if (open_state == 0) { *w = 3u; return false; }
    if (open_state < 0) { *w = 4u; return false; }
    if (c->v_single_frame) return bind_image(c, token, w, h);

    double step_samples = 48000.0 * c->speed / (double)fps;
    int64_t raw_pos = (int64_t)(((double)slot + 0.5) * step_samples);
    bool sub_frame_loop = c->loop && (double)c->length < step_samples;
    int64_t pos = (c->loop && !sub_frame_loop) ? (raw_pos % c->length) : min(raw_pos, c->length - 1);
    bool rewind = c->has_last_raw_pos && raw_pos < c->last_raw_pos;
    c->has_last_raw_pos = true;
    c->last_raw_pos = raw_pos;
    c->last_slot = slot;

    if (c->vloop_ready) {
        size_t pick = 0;
        for (size_t k = 0; k < c->vloop_count; k++) {
            if (c->vloop_frames[k].pts <= pos) pick = k;
            else break;
        }
        VLoopFrame *vf = &c->vloop_frames[pick];
        if ((int)pick != c->vloop_cur_idx || !c->image) {
            if (c->image) ID3D11Texture2D_Release(c->image);
            ID3D11Texture2D_AddRef(vf->tex);
            c->image = vf->tex;
            c->w = vf->w;
            c->h = vf->h;
            c->vloop_cur_idx = (int)pick;
        }
        return bind_image(c, token, w, h);
    }

    Track *t = &c->video;
    if (c->v_sw_failed) { *w = 0u; return false; }
    if (!t->reader && !c->v_sw_pending) { *w = 5u; return false; }

    // Forward loop wraps hold the last picture; explicit backward rewinds
    // drop it so a stale frame never shows while restarting or on a late pts.
    if (rewind && (c->v_wrap_waiting || c->v_sw_pending || pos < t->last || c->v_pass_frames == 0)) {
        if (c->image) { ID3D11Texture2D_Release(c->image); c->image = NULL; }
    }
    if (c->v_wrap_waiting || c->v_sw_pending || pos < t->last) {
        if (c->v_sw_pending && !c->v_job) c->v_sw_seek_pos = pos > 0 ? pos : 0;
        int64_t sought = c->v_sw_pending ? c->v_sw_seek_pos : 0;
        c->v_wrap_waiting = true;
        int sr = video_try_swap_restart(c);
        if (sr < 0 && c->v_sw_failed) { *w = 0u; return false; }
        if (sr <= 0) {
            if (c->image) return bind_image(c, token, w, h);
            *w = 3u;
            return false;
        }
        // If the clip wrapped or rewound while a mid-stream fallback was
        // seeking (including when the seek landed at EOF with t->next == NULL,
        // or within 1 s of pos), queue a clean rewind from zero on CPU.
        if (!c->v_pass_from_zero && (pos < sought || (t->next && t->at > pos + 48000))) {
            c->v_wrap_waiting = true;
            if (c->image) return bind_image(c, token, w, h);
            *w = 3u;
            return false;
        }
    } else if (t->last >= 0 && pos - t->last > 48000) {
        if (clip_now_us() >= c->v_restart_not_before_us) {
            uint64_t s0 = clip_now_us();
            bool sok = seek(t, pos);
            uint64_t s1 = clip_now_us();
            if (s1 > s0 && s1 - s0 > CLIP_SLOW_RESTART_US) {
                uint64_t cd = (s1 - s0) > CLIP_MAX_COOLDOWN_US ? CLIP_MAX_COOLDOWN_US : (s1 - s0);
                c->v_restart_not_before_us = s1 + cd;
            }
            if (!sok) {
                if (video_begin_sw_fallback(c, pos)) {
                    if (c->image) return bind_image(c, token, w, h);
                    *w = 3u;
                    return false;
                }
                if (t->gpu) {
                    close_track(t);
                    gpu_pool_free(c);
                    c->v_sw_failed = true;
                    *w = 0u;
                }
                return false;
            }
            c->v_pass_from_zero = (pos == 0);
            c->v_pass_frames = 0;
            c->v_pass_incomplete = false;
            if (!c->v_pass_from_zero) vloop_free(c);
        }
    }
    t->last = pos;

    uint64_t hard_deadline = clip_now_us() + CLIP_HARD_WAIT_US;
    unsigned excess_steps = 0;
    size_t excess_bytes = 0;
    uint64_t excess_us = 0;
    bool has_max_pts = false;
    int64_t max_pts = 0;
    IMFSample *best = NULL;
    Layout layout = {0};
    int64_t best_pts = 0;
    bool ok = true;
    for (int k = 0; k < 256; k++) {
        uint64_t t0 = clip_now_us();
        if (!pull_cancel(t, true, &c->layout, hard_deadline, NULL)) { ok = false; break; }
        uint64_t t1 = clip_now_us();
        if (!t->next || (t->at > pos && (best || c->image))) break;
        bool advancing = !has_max_pts || t->at >= max_pts + CLIP_VIDEO_MIN_STEP;
        if (!advancing && (best || c->image) &&
            (excess_steps >= CLIP_VIDEO_EXCESS_STEPS ||
             excess_bytes >= CLIP_VIDEO_EXCESS_BYTES ||
             excess_us >= CLIP_VIDEO_EXCESS_US)) {
            c->v_pass_incomplete = true;
            vloop_free(c);
            break;
        }
        int64_t accepted_pts = t->at;
        if (best) IMFSample_Release(best);
        best = t->next;
        layout = c->layout;
        best_pts = accepted_pts;
        t->next = NULL;
        if (c->v_pass_frames < 2u) c->v_pass_frames++;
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
    if (ok && best && t->gpu) {
        uint32_t fail_at = media_test_gpu_fail_frame();
        if (fail_at > 0u && c->gpu_frames + 1u >= fail_at) ok = false;
    }
    if (ok && best) {
        ok = upload(c, best, layout);
        if (ok && t->gpu) c->gpu_frames++;
        if (ok && c->vloop_ok) vloop_append(c, best_pts, c->image, c->w, c->h);
    }
    if (best) IMFSample_Release(best);
    if (!ok && t->gpu) {
        if (video_begin_sw_fallback(c, pos)) {
            if (c->image) return bind_image(c, token, w, h);
            *w = 3u;
            return false;
        }
        // Device removed (or no file): drop the GPU reader and its DXGI pin
        // immediately so no in-flight read or pin lingers.
        close_track(t);
        gpu_pool_free(c);
        c->v_sw_failed = true;
        *w = 0u;
        return false;
    }
    if (ok) {
        vloop_maybe_seal(c);
        video_maybe_prefetch(c, pos, sub_frame_loop);
    }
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
        if (u_base - c->until <= HISTORY / 2) {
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

static void loop_seal(Clip *c) {
    c->loop_filled = c->length;
    c->loop_ready = true;
    c->a_epoch_done = false;
    job_cancel_and_release(&c->a_job);
    close_audio_track(&c->audio);
}

static void loop_record_stereo_buf(Clip *c, int64_t file_base, const BYTE *src, int64_t count) {
    if (!c->loop_pcm || c->loop_ready || c->loop_dirty || !src || count <= 0) return;
    int64_t f0 = file_base;
    int64_t f1 = file_base + count;
    if (f1 <= 0 || f0 >= c->length) return;
    int64_t copy_from = f0 < 0 ? 0 : f0;
    int64_t copy_to = f1 > c->length ? c->length : f1;
    if (copy_to <= c->loop_filled) return;
    if (copy_from < c->loop_filled) copy_from = c->loop_filled;
    for (int64_t p = copy_from; p < copy_to; p++) {
        float lr[2];
        memcpy(lr, src + (p - f0) * 8, 8);
        c->loop_pcm[2 * p] = isfinite(lr[0]) ? lr[0] : 0.0f;
        c->loop_pcm[2 * p + 1] = isfinite(lr[1]) ? lr[1] : 0.0f;
    }
    c->loop_filled = copy_to;
}

static void audio_maybe_prefetch(Clip *c, int64_t raw_pos) {
    if (!c->loop || c->loop_ready || c->audio_failed || c->a_job || !c->audio.reader) return;
    if (c->loop_pcm && !c->loop_dirty) return;
    if (clip_now_us() < c->a_restart_not_before_us) return;
    int64_t file_pos = raw_pos % c->length;
    int64_t lead = c->length / 2;
    if (lead > CLIP_PREFETCH_LEAD_SAMPLES) lead = CLIP_PREFETCH_LEAD_SAMPLES;
    if (!c->audio.eof && !c->a_epoch_done && file_pos + lead < c->length) return;
    c->a_job = win_bg_submit(c, false, true);
}

static int audio_try_swap_restart(Clip *c, bool keep_cache, int64_t new_epoch, int64_t reset_pos) {
    if (!c->a_job) {
        if (clip_now_us() >= c->a_restart_not_before_us) {
            c->a_job = win_bg_submit(c, false, true);
        }
        return 0;
    }
    ClipJob *j = c->a_job;
    AcquireSRWLockShared(&j->lock);
    bool done = j->done;
    bool ok = j->ok;
    uint64_t elapsed = j->elapsed_us;
    ReleaseSRWLockShared(&j->lock);
    if (!done) return 0;

    c->a_job = NULL;
    if (elapsed > CLIP_SLOW_RESTART_US) {
        uint64_t cd = elapsed > CLIP_MAX_COOLDOWN_US ? CLIP_MAX_COOLDOWN_US : elapsed;
        c->a_restart_not_before_us = clip_now_us() + cd;
    }
    if (!ok) {
        c->audio_failed = true;
        close_audio_track(&c->audio);
        job_release(j);
        return -1;
    }
    if (keep_cache) {
        if (c->until > c->from && new_epoch == c->audio_epoch + 1) {
            int64_t boundary = new_epoch * c->length;
            if (boundary > c->until && boundary - c->until <= HISTORY / 2) {
                pcm_zero_range(c, c->until, boundary);
            }
        }
    } else {
        c->from = reset_pos;
        c->until = reset_pos;
        c->audio_max = reset_pos;
    }
    c->audio_epoch = new_epoch;
    if (c->loop_pcm && !c->loop_ready) {
        memset(c->loop_pcm, 0, (size_t)c->length * 2u * sizeof(float));
        c->loop_filled = 0;
        c->loop_dirty = false;
    }
    close_audio_track(&c->audio);
    c->audio = j->audio;
    j->audio = (Track){0};
    c->a_epoch_done = false;
    c->a_pending_slow = false;
    c->a_discarding = false;
    c->has_a_max_end = false;
    c->a_max_end = 0;
    c->a_obs_steps = 0;
    c->a_obs_frames = 0;
    c->a_obs_us = 0;
    c->a_obs_out_us = 0;
    c->a_obs_bad_bytes = 0;
    c->a_slow_us = 0;
    c->a_slow_out_us = 0;
    c->a_load_at_us = 0;
    c->a_load_pct = 0;
    c->a_heavy_streak = 0;
    job_release(j);
    c->a_reset_pending = false;
    return 1;
}

static bool audio_request(Track *t) {
    if (!t->reader || !t->read) return false;
    if (t->eof || t->next || t->pending) return true;
    if (FAILED(IMFSourceReader_ReadSample(t->reader, MF_SOURCE_READER_FIRST_AUDIO_STREAM,
                                          0, NULL, NULL, NULL, NULL))) {
        return false;
    }
    t->pending = true;
    return true;
}

static DWORD audio_wait_ready(HANDLE ready, uint64_t wait_us) {
    if (wait_us == 0) return WaitForSingleObject(ready, 0);
    if (WaitForSingleObject(ready, 0) == WAIT_OBJECT_0) return WAIT_OBJECT_0;
    if (!g_audio_timer) {
        g_audio_timer = CreateWaitableTimerExW(NULL, NULL, CREATE_WAITABLE_TIMER_HIGH_RESOLUTION,
                                               TIMER_MODIFY_STATE | SYNCHRONIZE);
    }
    if (g_audio_timer) {
        LARGE_INTEGER due;
        due.QuadPart = -(LONGLONG)(wait_us * 10u);
        if (SetWaitableTimer(g_audio_timer, &due, 0, NULL, NULL, FALSE)) {
            HANDLE hs[2] = { ready, g_audio_timer };
            DWORD cap_ms = (DWORD)((wait_us + 999u) / 1000u) + 2u;
            DWORD wr = WaitForMultipleObjects(2, hs, FALSE, cap_ms);
            if (wr == WAIT_OBJECT_0) return WAIT_OBJECT_0;
            if (wr == WAIT_OBJECT_0 + 1 || wr == WAIT_TIMEOUT) return WAIT_TIMEOUT;
            return WAIT_FAILED;
        }
    }
    DWORD ms = (DWORD)((wait_us + 999u) / 1000u);
    return WaitForSingleObject(ready, ms);
}

// Poll an in-flight async MF audio read with bounded wait_us.
// Returns 1 when a callback landed (sample, empty, or EOF), 0 while pending, -1 on error/stall.
static int audio_poll(Track *t, uint64_t wait_us, size_t *bytes_out) {
    if (bytes_out) *bytes_out = 0;
    if (!t->pending) return 1;
    if (!t->reader || !t->read) return -1;
    DWORD wr = audio_wait_ready(t->read->ready, wait_us);
    if (wr == WAIT_TIMEOUT) {
        uint64_t now = clip_now_us();
        if (t->wait_since_us == 0) {
            t->wait_since_us = now ? now : 1u;
        } else if (now >= t->wait_since_us && now - t->wait_since_us >= CLIP_AUDIO_STALL_US) {
            return -1;
        }
        return 0;
    }
    if (wr != WAIT_OBJECT_0) return -1;
    t->pending = false;
    t->wait_since_us = 0;
    Completion *r = t->read;
    if (FAILED(r->status)) return -1;
    DWORD flags = r->flags;
    LONGLONG pts = r->pts;
    t->next = r->sample;
    r->sample = NULL;
    if ((flags & MF_SOURCE_READERF_ERROR) ||
        ((flags & MF_SOURCE_READERF_CURRENTMEDIATYPECHANGED) && !checked_format_track(t, false, NULL)) ||
        pts < -100000000 || pts > (INT64_MAX - 5000000) / 48000) {
        if (t->next) { IMFSample_Release(t->next); t->next = NULL; }
        return -1;
    }
    t->eof = (flags & MF_SOURCE_READERF_ENDOFSTREAM) != 0;
    int64_t pres_hns = track_presentation_hns(t, false, (int64_t)pts);
    t->at = hns_to_samples(pres_hns);
    if (t->next) {
        DWORD total = 0;
        if (FAILED(IMFSample_GetTotalLength(t->next, &total)) ||
            total == 0 || (total % 8u) != 0 || total > CLIP_AUDIO_MAX_SAMPLE_BYTES) {
            IMFSample_Release(t->next);
            t->next = NULL;
            return -1;
        }
        audio_snap_at(t, (int64_t)(total / 8u));
        if (bytes_out) *bytes_out = (size_t)total;
    }
    return 1;
}

static void audio_obs_clear(Clip *c) {
    c->a_obs_steps = 0;
    c->a_obs_frames = 0;
    c->a_obs_us = 0;
    c->a_obs_out_us = 0;
    c->a_obs_bad_bytes = 0;
}

static void audio_mark_throttled(Clip *c) {
    c->a_throttled = true;
    c->a_slow_us = 0;
    c->a_slow_out_us = 0;
    c->a_load_at_us = 0;
    c->a_load_pct = 0;
    c->a_heavy_streak = 0;
    audio_obs_clear(c);
}

static unsigned audio_ratio_pct(uint64_t us, uint64_t out_us) {
    if (out_us == 0) return 1000u;
    if (us / 10u >= out_us) return 1000u;
    return (unsigned)((us * 100u) / out_us);
}

static unsigned audio_other_load_pct(const Clip *c, uint64_t now) {
    unsigned sum = 0;
    for (unsigned k = 0; k < LIMIT; ++k) {
        const Clip *x = &clips[k];
        if (x == c || x->a_throttled || x->audio_failed || x->loop_ready ||
            x->a_load_at_us == 0 || now < x->a_load_at_us ||
            now - x->a_load_at_us > CLIP_AUDIO_LOAD_TTL_US) {
            continue;
        }
        sum += x->a_load_pct;
    }
    return sum;
}

static uint64_t audio_adv_out_us(uint64_t adv_frames, double speed) {
    if (adv_frames == 0 || !(speed > 0.0)) return 0;
    double us = ((double)adv_frames / speed) * (1000000.0 / 48000.0);
    if (!(us > 0.0)) return 0;
    if (us >= 10000000.0) return 10000000u;
    return (uint64_t)us;
}

static void audio_win_begin(Clip *c, uint64_t now) {
    if (g_audio_throttle.win_start_us == 0 || now < g_audio_throttle.win_start_us ||
        now - g_audio_throttle.win_start_us >= CLIP_AUDIO_WIN_US) {
        g_audio_throttle.win_start_us = now ? now : 1u;
        g_audio_throttle.steps = 0;
        g_audio_throttle.us = 0;
        g_audio_throttle.bytes = 0;
    }
    if (c->audio_win_start != g_audio_throttle.win_start_us) {
        c->audio_win_start = g_audio_throttle.win_start_us;
        c->a_th_steps = 0;
        c->a_th_us = 0;
        c->a_th_bytes = 0;
        c->a_disc_steps = 0;
        c->a_disc_us = 0;
        c->a_disc_bytes = 0;
    }
}

static bool audio_throttle_exhausted(const Clip *c) {
    if (c->a_th_steps >= CLIP_AUDIO_TH_CLIP_STEPS ||
        c->a_th_us >= CLIP_AUDIO_TH_CLIP_US ||
        c->a_th_bytes >= CLIP_AUDIO_TH_CLIP_BYTES) {
        return true;
    }
    return c->a_th_steps >= 1u &&
           (g_audio_throttle.steps >= CLIP_AUDIO_TH_SHARED_STEPS ||
            g_audio_throttle.us >= CLIP_AUDIO_TH_SHARED_US ||
            g_audio_throttle.bytes >= CLIP_AUDIO_TH_SHARED_BYTES);
}

static bool audio_discard_exhausted(const Clip *c) {
    return c->a_disc_steps >= CLIP_AUDIO_DISC_MAX_STEPS ||
           c->a_disc_us >= CLIP_AUDIO_DISC_MAX_US ||
           c->a_disc_bytes >= CLIP_AUDIO_DISC_MAX_BYTES;
}

// Leave ordinary clips unrestricted; throttle only clips whose sustained reads
// average fewer than 15 frames, exceed real-time mixer cost, or stay >= 15%
// of real time while active clips together exceed 70%.
static bool audio_step_allow(const Clip *c, bool check_discard, uint64_t *wait_out) {
    *wait_out = 0;
    if (!c->a_throttled) {
        if (c->a_pending_slow) return true;
        if (check_discard && audio_discard_exhausted(c)) return false;
        *wait_out = CLIP_AUDIO_NORMAL_WAIT_US;
        return true;
    }
    if (audio_throttle_exhausted(c)) return false;
    if (c->a_pending_slow) return true;
    uint64_t rem_c = CLIP_AUDIO_TH_CLIP_US > c->a_th_us
        ? (CLIP_AUDIO_TH_CLIP_US - c->a_th_us) : 0u;
    uint64_t rem_g = CLIP_AUDIO_TH_SHARED_US > g_audio_throttle.us
        ? (CLIP_AUDIO_TH_SHARED_US - g_audio_throttle.us) : 0u;
    *wait_out = rem_c < rem_g ? rem_c : rem_g;
    return true;
}

static void audio_note_time(Clip *c, uint64_t dt, bool is_discard) {
    if (c->a_throttled) {
        c->a_th_us += dt;
        g_audio_throttle.us += dt;
        c->a_obs_us += dt;
    } else {
        c->a_slow_us += dt;
        if (is_discard) c->a_disc_us += dt;
    }
}

static void audio_observe_read(Clip *c, bool was_th, bool was_ps,
                               uint64_t adv, uint64_t dt, size_t bytes,
                               bool caught_up, uint64_t now) {
    if (adv > 1000000u) adv = 1000000u;
    uint64_t out_us = audio_adv_out_us(adv, c->speed);
    if (was_th) {
        if (was_ps) return;
        if (c->a_th_steps < 2u && !caught_up) return;
        c->a_obs_steps++;
        c->a_obs_frames += adv;
        c->a_obs_us += dt;
        c->a_obs_out_us += out_us;
        unsigned obs_pct = audio_ratio_pct(c->a_obs_us, c->a_obs_out_us);
        unsigned other = (obs_pct < CLIP_AUDIO_HEAVY_PCT) ? 0u : audio_other_load_pct(c, now);
        bool fits = obs_pct < CLIP_AUDIO_HEAVY_PCT || other == 0u ||
                    other + obs_pct <= CLIP_AUDIO_TOTAL_PCT;
        if (fits &&
            c->a_obs_frames >= (uint64_t)c->a_obs_steps * CLIP_AUDIO_MIN_AVG_FRAMES &&
            c->a_obs_us <= c->a_obs_out_us / 2u &&
            (c->a_obs_steps >= CLIP_AUDIO_OBS_STEPS ||
             (c->a_obs_steps >= CLIP_AUDIO_UNMARK_STEPS &&
              c->a_obs_frames >= CLIP_AUDIO_UNMARK_FRAMES))) {
            c->a_throttled = false;
            c->a_slow_us = 0;
            c->a_slow_out_us = 0;
            c->a_load_pct = obs_pct;
            c->a_load_at_us = now ? now : 1u;
            c->a_heavy_streak = 0;
            audio_obs_clear(c);
        } else if (c->a_obs_steps >= CLIP_AUDIO_OBS_STEPS) {
            audio_obs_clear(c);
        }
        return;
    }
    c->a_obs_steps++;
    c->a_obs_frames += adv;
    if (adv < CLIP_AUDIO_MIN_AVG_FRAMES) c->a_obs_bad_bytes += bytes;
    if (c->a_obs_bad_bytes >= CLIP_AUDIO_OBS_BAD_BYTES) {
        audio_mark_throttled(c);
        return;
    }
    if (c->a_obs_steps >= CLIP_AUDIO_OBS_STEPS) {
        bool low = c->a_obs_frames < (uint64_t)CLIP_AUDIO_OBS_STEPS * CLIP_AUDIO_MIN_AVG_FRAMES;
        audio_obs_clear(c);
        if (low) {
            audio_mark_throttled(c);
            return;
        }
    }
    c->a_slow_us += dt;
    c->a_slow_out_us += out_us;
    if (c->a_slow_us >= CLIP_AUDIO_SLOW_WIN_US ||
        c->a_slow_out_us >= CLIP_AUDIO_SLOW_WIN_US) {
        unsigned pct = audio_ratio_pct(c->a_slow_us, c->a_slow_out_us);
        unsigned other = (pct < CLIP_AUDIO_HEAVY_PCT) ? 0u : audio_other_load_pct(c, now);
        if (c->a_slow_us >= CLIP_AUDIO_SLOW_WIN_US && c->a_slow_us > c->a_slow_out_us) {
            audio_mark_throttled(c);
            return;
        }
        if (pct >= CLIP_AUDIO_HEAVY_PCT && other > 0u &&
            other + pct > CLIP_AUDIO_TOTAL_PCT) {
            if (++c->a_heavy_streak >= 2u) {
                audio_mark_throttled(c);
                return;
            }
        } else {
            c->a_heavy_streak = 0;
        }
        c->a_load_pct = pct;
        c->a_load_at_us = now ? now : 1u;
        c->a_slow_us = 0;
        c->a_slow_out_us = 0;
    }
}

static int audio_step_nonblock(Clip *c, int64_t raw_pos, bool check_discard) {
    Track *t = &c->audio;
    if (t->eof || c->a_epoch_done) return 1;
    uint64_t wait_us = 0;
    if (!audio_step_allow(c, check_discard, &wait_us)) return 0;
    bool was_th = c->a_throttled;
    bool was_ps = c->a_pending_slow;
    uint64_t t0 = clip_now_us();
    if (!t->next && !t->pending && !audio_request(t)) return -1;
    size_t step_bytes = 0;
    int pr = audio_poll(t, wait_us, &step_bytes);
    bool req_ok = true;
    if (pr == 1 && !t->next && !t->eof) {
        req_ok = audio_request(t);
    }
    uint64_t t1 = clip_now_us();
    uint64_t dt = (t1 > t0) ? (t1 - t0) : 0u;
    if (pr < 0 || !req_ok) return -1;
    if (was_th) {
        c->a_th_steps++;
        g_audio_throttle.steps++;
        c->a_th_us += dt;
        g_audio_throttle.us += dt;
        c->a_th_bytes += step_bytes;
        g_audio_throttle.bytes += step_bytes;
    }
    if (pr == 0) {
        c->a_pending_slow = true;
        if (was_th) {
            if (wait_us >= CLIP_AUDIO_TH_CLIP_US) {
                audio_obs_clear(c);
            } else if (!was_ps) {
                c->a_obs_us += dt;
            }
        } else if (!was_ps) {
            c->a_slow_us += dt;
            if (c->a_slow_us >= CLIP_AUDIO_SLOW_WIN_US) {
                if (c->a_slow_us > c->a_slow_out_us) {
                    audio_mark_throttled(c);
                } else {
                    c->a_slow_us = 0;
                    c->a_slow_out_us = 0;
                }
            }
        }
        return 0;
    }
    c->a_pending_slow = false;
    if (t->next) {
        int64_t pkt_frames = (int64_t)(step_bytes / 8u);
        int64_t new_end = c->audio_epoch * c->length + t->at + pkt_frames;
        if (c->loop) {
            int64_t epoch_end = (c->audio_epoch + 1) * c->length;
            if (new_end > epoch_end) new_end = epoch_end;
        }
        uint64_t adv = 0;
        if (c->has_a_max_end) {
            if (new_end > c->a_max_end) adv = (uint64_t)(new_end - c->a_max_end);
        } else if (pkt_frames > 0) {
            adv = (uint64_t)pkt_frames;
        }
        if (!c->has_a_max_end || new_end > c->a_max_end) {
            c->a_max_end = new_end;
            c->has_a_max_end = true;
        }
        if (check_discard && !was_th && new_end <= raw_pos) {
            c->a_disc_steps++;
            c->a_disc_us += dt;
            c->a_disc_bytes += step_bytes;
        }
        audio_observe_read(c, was_th, was_ps, adv, dt, step_bytes, new_end > raw_pos, t1);
    } else if (!t->eof) {
        audio_observe_read(c, was_th, was_ps, 0, dt, 0, false, t1);
    }
    return 1;
}

static bool sample_length_ok(IMFSample *s) {
    DWORD total = 0;
    return SUCCEEDED(IMFSample_GetTotalLength(s, &total)) &&
           total > 0 && (total % 8u) == 0 && total <= CLIP_AUDIO_MAX_SAMPLE_BYTES;
}

static bool fill(Clip *c, int64_t raw_pos, bool *read_blocked) {
    Track *t = &c->audio;
    int64_t target_epoch = c->loop ? (raw_pos / c->length) : 0;

    if (!c->audio_started) {
        c->audio_started = true;
        c->audio_epoch = target_epoch;
    }

    if (target_epoch > c->audio_epoch) {
        if (c->loop_pcm && !c->loop_ready && !c->loop_dirty) {
            while (!c->loop_ready && !*read_blocked) {
                if (!t->next) {
                    if (t->eof || c->a_epoch_done) break;
                    int pr = audio_step_nonblock(c, raw_pos, true);
                    if (pr < 0) return false;
                    if (pr == 0) {
                        *read_blocked = true;
                        return true;
                    }
                    if (!t->next) {
                        if (t->eof) {
                            loop_seal(c);
                            return true;
                        }
                        continue;
                    }
                }
                if (t->at >= c->length) {
                    loop_seal(c);
                    return true;
                }
                uint64_t c0 = clip_now_us();
                if (!sample_length_ok(t->next)) return false;
                IMFMediaBuffer *buf = NULL;
                if (FAILED(IMFSample_ConvertToContiguousBuffer(t->next, &buf))) return false;
                BYTE *p = NULL;
                DWORD len = 0;
                HRESULT hr = IMFMediaBuffer_Lock(buf, &p, NULL, &len);
                bool ok = SUCCEEDED(hr) && len && len % 8 == 0 && len <= CLIP_AUDIO_MAX_SAMPLE_BYTES;
                if (ok) loop_record_stereo_buf(c, t->at, p, (int64_t)(len / 8));
                if (SUCCEEDED(hr)) IMFMediaBuffer_Unlock(buf);
                IMFMediaBuffer_Release(buf);
                if (!ok) return false;
                if (c->loop_filled >= c->length) {
                    uint64_t c1 = clip_now_us();
                    if (c1 > c0) audio_note_time(c, c1 - c0, true);
                    loop_seal(c);
                    return true;
                }
                advance(t);
                bool req_ok = t->eof || audio_request(t);
                uint64_t c1 = clip_now_us();
                if (c1 > c0) audio_note_time(c, c1 - c0, true);
                if (!req_ok) return false;
            }
            if (c->loop_ready) return true;
            if (!t->next && t->eof) {
                loop_seal(c);
                return true;
            }
        }
        if (c->a_throttled && audio_throttle_exhausted(c)) return true;
        int sr = audio_try_swap_restart(c, true, target_epoch, raw_pos);
        if (sr < 0) return false;
        if (sr == 0) return true;
    }

    while (!*read_blocked) {
        if (!t->next) {
            if (t->eof || c->a_epoch_done) {
                if (!t->next && t->eof && c->loop_pcm && !c->loop_ready && !c->loop_dirty) loop_seal(c);
                return true;
            }
            int pr = audio_step_nonblock(c, raw_pos, c->a_discarding);
            if (pr < 0) return false;
            if (pr == 0) {
                *read_blocked = true;
                return true;
            }
            if (!t->next) {
                if (t->eof) {
                    if (c->loop_pcm && !c->loop_ready && !c->loop_dirty) loop_seal(c);
                    return true;
                }
                continue;
            }
        }
        if (c->loop_pcm && !c->loop_ready && !c->loop_dirty && t->at >= c->length) {
            loop_seal(c);
            return true;
        }
        int64_t delay_samp = t->has_edit ? hns_to_samples(t->edit.delay_hns) : 0;
        int64_t u_base = c->audio_epoch * c->length + t->at;
        int64_t u_min = c->audio_epoch * c->length + delay_samp;
        if (c->loop && u_base >= (c->audio_epoch + 1) * c->length) {
            advance(t);
            c->a_epoch_done = true;
            return true;
        }
        if (raw_pos < (u_base > u_min ? u_base : u_min)) { c->a_discarding = false; return true; }

        uint64_t c0 = clip_now_us();
        if (!sample_length_ok(t->next)) return false;
        IMFMediaBuffer *buf = NULL;
        if (FAILED(IMFSample_ConvertToContiguousBuffer(t->next, &buf))) return false;
        BYTE *p = NULL;
        DWORD len = 0;
        HRESULT hr = IMFMediaBuffer_Lock(buf, &p, NULL, &len);
        bool ok = SUCCEEDED(hr) && len && len % 8 == 0 && len <= CLIP_AUDIO_MAX_SAMPLE_BYTES;
        int64_t u_end = u_base + (int64_t)(len / 8);
        if (c->loop && u_end > (c->audio_epoch + 1) * c->length) u_end = (c->audio_epoch + 1) * c->length;
        if (ok) {
            if (c->loop_pcm && !c->loop_ready && !c->loop_dirty) {
                int64_t rec_skip = (t->at < delay_samp) ? (delay_samp - t->at) : 0;
                int64_t rec_cnt = (int64_t)(len / 8) - rec_skip;
                if (rec_cnt > 0) loop_record_stereo_buf(c, t->at + rec_skip, p + rec_skip * 8, rec_cnt);
            }
            if (raw_pos < u_end && u_end > u_min) {
                int64_t eff_base = u_base < u_min ? u_min : u_base;
                int64_t fill_from = (c->until > c->from && c->until > eff_base && c->until <= raw_pos) ? c->until : eff_base;
                int64_t fill_to = u_end;
                if (fill_to - fill_from > HISTORY / 2) {
                    fill_to = raw_pos + 16384;
                    if (fill_to > u_end) fill_to = u_end;
                    if (fill_to - fill_from > HISTORY / 2) fill_from = fill_to - HISTORY / 2;
                }
                pcm_append_stereo(c, fill_from, p, fill_from - u_base, fill_to - fill_from);
            } else if (u_end > c->until && u_end > u_min && raw_pos - u_end < CACHE) {
                int64_t eff_base = u_base < u_min ? u_min : u_base;
                int64_t slice_from = (c->until > eff_base && c->until < u_end) ? c->until : eff_base;
                if (u_end - slice_from > HISTORY / 2) slice_from = u_end - HISTORY / 2;
                pcm_append_stereo(c, slice_from, p, slice_from - u_base, u_end - slice_from);
            }
        }
        if (SUCCEEDED(hr)) IMFMediaBuffer_Unlock(buf);
        IMFMediaBuffer_Release(buf);
        if (!ok) return false;
        if (c->loop_pcm && !c->loop_ready && !c->loop_dirty && c->loop_filled >= c->length) {
            uint64_t c1 = clip_now_us();
            if (c1 > c0) audio_note_time(c, c1 - c0, raw_pos >= u_end);
            loop_seal(c);
            return true;
        }
        bool req_ok = true;
        if (raw_pos >= u_end || c->until >= u_end) {
            advance(t);
            if (!t->eof && !c->a_epoch_done) req_ok = audio_request(t);
        }
        uint64_t c1 = clip_now_us();
        if (c1 > c0) audio_note_time(c, c1 - c0, raw_pos >= u_end);
        if (!req_ok) return false;
        if (raw_pos < u_end) { c->a_discarding = false; return true; }
        c->a_discarding = true;
    }
    return true;
}

// The graph uses two planes, the decoder produces interleaved stereo.
bool iso_clip_pcm(uint32_t i, uint64_t start, float *out, size_t n) {
    if (i >= LIMIT || !out || n != 256 || start > UINT64_C(1000000000000)) return false;
    Clip *c = &clips[i];
    int open_state = clip_poll_open(c);
    if (open_state == 0) {
        memset(out, 0, n * sizeof(float));
        return true;
    }
    if (open_state < 0 || c->audio_failed || (!c->audio.reader && !c->loop_ready)) return false;
    if (c->loop_ready) {
        for (size_t j = 0; j < 128; j++) {
            int64_t raw_pos = (int64_t)(((double)(start + j)) * c->speed);
            if (raw_pos < 0) raw_pos = 0;
            size_t idx = (size_t)((uint64_t)raw_pos % (uint64_t)c->length) * 2u;
            out[j] = c->loop_pcm[idx];
            out[128 + j] = c->loop_pcm[idx + 1u];
        }
        return true;
    }
    audio_win_begin(c, clip_now_us());
    bool read_blocked = false;
    int64_t last_raw_pos = 0;

    for (size_t j = 0; j < 128; j++) {
        int64_t raw_pos = (int64_t)(((double)(start + j)) * c->speed);
        if (raw_pos < 0) raw_pos = 0;
        last_raw_pos = raw_pos;
        if (!c->loop && raw_pos >= c->length) {
            out[j] = 0;
            out[128 + j] = 0;
            continue;
        }
        if (c->loop_ready) {
            size_t idx = (size_t)((uint64_t)raw_pos % (uint64_t)c->length) * 2u;
            out[j] = c->loop_pcm[idx];
            out[128 + j] = c->loop_pcm[idx + 1u];
            continue;
        }
        if (c->a_reset_pending) {
            int sr = audio_try_swap_restart(c, false, c->a_reset_epoch, c->a_reset_pos);
            if (sr < 0) return false;
            if (sr == 0) {
                out[j] = 0;
                out[128 + j] = 0;
                continue;
            }
        }
        if (raw_pos < c->from || raw_pos >= c->until) {
            if (c->audio_max >= 0 && raw_pos < c->audio_max) {
                if (c->audio_max - raw_pos <= HISTORY) {
                    out[j] = 0;
                    out[128 + j] = 0;
                    continue;
                }
                if (c->a_throttled && audio_throttle_exhausted(c)) {
                    out[j] = 0;
                    out[128 + j] = 0;
                    continue;
                }
                int64_t target_epoch = c->loop ? (raw_pos / c->length) : 0;
                c->a_reset_pending = true;
                c->a_reset_pos = raw_pos;
                c->a_reset_epoch = target_epoch;
                int sr = audio_try_swap_restart(c, false, target_epoch, raw_pos);
                if (sr < 0) return false;
                if (sr == 0) {
                    out[j] = 0;
                    out[128 + j] = 0;
                    continue;
                }
            }
            if (raw_pos > c->audio_max) c->audio_max = raw_pos;
            if (!read_blocked && !fill(c, raw_pos, &read_blocked)) {
                c->audio_failed = true;
                close_audio_track(&c->audio);
                return false;
            }
            if (c->loop_ready) {
                size_t idx = (size_t)((uint64_t)raw_pos % (uint64_t)c->length) * 2u;
                out[j] = c->loop_pcm[idx];
                out[128 + j] = c->loop_pcm[idx + 1u];
                continue;
            }
        } else if (raw_pos > c->audio_max) {
            c->audio_max = raw_pos;
        }
        for (unsigned ch = 0; ch < 2; ch++) {
            float value = raw_pos >= c->from && raw_pos < c->until ? c->pcm[2 * ((uint64_t)raw_pos % CACHE) + ch] : 0;
            out[ch * 128 + j] = isfinite(value) ? value : 0;
        }
    }
    audio_maybe_prefetch(c, last_raw_pos);
    return true;
}

// --- Atomic no-follow picture file handles & immutable D3D11 still textures ---
enum { PIC_FILE_SLOTS = 16, STILL_POOL_SLOTS = 384, STILL_BIND_SLOTS = 256 };
_Static_assert(STILL_POOL_SLOTS < 65535, "still id slot bits");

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
            id = (still_seq << 16) | (uint64_t)(i + 1u);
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
    unsigned idx = (unsigned)((still_id & 0xffffu) - 1u);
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
    unsigned idx = (unsigned)((still_id & 0xffffu) - 1u);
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

void iso_still_release_all(void) {
    ID3D11Texture2D *drop[STILL_POOL_SLOTS];
    unsigned n = 0;
    AcquireSRWLockExclusive(&still_lock);
    for (unsigned i = 0; i < STILL_POOL_SLOTS; ++i) {
        if (still_pool[i].tex) drop[n++] = still_pool[i].tex;
        still_pool[i] = (StillSlot){0};
    }
    ReleaseSRWLockExclusive(&still_lock);
    for (unsigned i = 0; i < n; ++i) ID3D11Texture2D_Release(drop[i]);
    (void)blood_dxgi_free_bank(19170);
    (void)blood_dxgi_free_bank(19200);
    (void)blood_dxgi_free_bank(19201);
}

// --- Out-of-process `--svg-render` child runner (Windows) ---
// Job Object memory cap (768 MiB) + KILL_ON_JOB_CLOSE, explicit PROC_THREAD_ATTRIBUTE_HANDLE_LIST,
// 1 MiB overlapped named reply pipe (wakes immediately on data; zero 10 ms sleeps per chunk),
// SystemRoot passed in minimal environment, 5 s wall-clock timeout, instant TerminateJobObject on Stop.

enum {
    SVG_PROC_SLOTS = 8,
    // 16 MiB SVG/SVGZ + up to 4 MiB parent-supplied bundled fonts + ISV2 framing.
    SVG_MAX_INPUT = 20u * 1024u * 1024u + 4096u,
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

// --- Out-of-process `--machine-calibration-worker` child runner (Windows) ---
// Job Object with KILL_ON_JOB_CLOSE (no tight SVG memory cap; inherits any outer
// job limit), explicit PROC_THREAD_ATTRIBUTE_HANDLE_LIST, minimal env (no secrets),
// stdin kept open as a parent-death pipe, 28 s self-exit watchdog, 29 s parent kill+reap.

enum {
    CAL_PROC_SLOTS = 2,
    CAL_MAX_INPUT = 16384u,
    CAL_WALL_MS = 29000ULL,
    CAL_CHILD_MS = 28000ULL,
};

typedef struct {
    bool in_use;
    uint32_t gen;
    HANDLE job;
    HANDLE proc;
    HANDLE in_wr;
    HANDLE out_rd;
    HANDLE ev;
    OVERLAPPED ov;
    bool read_pending;
    uint8_t read_buf[65536];
    size_t buf_off;
    size_t buf_len;
    ULONGLONG deadline_ms;
} CalProcSlot;

static SRWLOCK cal_proc_lock = SRWLOCK_INIT;
static CalProcSlot cal_procs[CAL_PROC_SLOTS];
static uint32_t cal_next_gen = 1;
static INIT_ONCE cal_guard_once = INIT_ONCE_STATIC_INIT;

static DWORD WINAPI cal_watchdog_thread(LPVOID param) {
    (void)param;
    ULONGLONG deadline = GetTickCount64() + CAL_CHILD_MS;
    for (;;) {
        if (GetTickCount64() >= deadline) TerminateProcess(GetCurrentProcess(), 2);
        HANDLE h = GetStdHandle(STD_INPUT_HANDLE);
        if (!h || h == INVALID_HANDLE_VALUE) TerminateProcess(GetCurrentProcess(), 2);
        if (GetFileType(h) == FILE_TYPE_PIPE) {
            DWORD avail = 0;
            if (!PeekNamedPipe(h, NULL, 0, NULL, &avail, NULL)) TerminateProcess(GetCurrentProcess(), 2);
        }
        Sleep(200);
    }
    return 0;
}

static BOOL CALLBACK cal_guard_init(PINIT_ONCE once, PVOID param, PVOID *ctx) {
    (void)once; (void)param; (void)ctx;
    (void)SetPriorityClass(GetCurrentProcess(), BELOW_NORMAL_PRIORITY_CLASS);
    HANDLE th = CreateThread(NULL, 0, cal_watchdog_thread, NULL, 0, NULL);
    if (th) CloseHandle(th);
    return TRUE;
}

void iso_cal_child_guard(void) {
    (void)InitOnceExecuteOnce(&cal_guard_once, cal_guard_init, NULL, NULL);
}

bool iso_pid_dead(uint32_t pid) {
    if (pid == 0) return false;
    HANDLE h = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, FALSE, (DWORD)pid);
    if (!h) return GetLastError() == ERROR_INVALID_PARAMETER;
    DWORD code = 0;
    bool dead = GetExitCodeProcess(h, &code) && code != STILL_ACTIVE;
    CloseHandle(h);
    return dead;
}

static void cal_slot_kill_reap(CalProcSlot *s) {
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
    if (s->in_wr) { CloseHandle(s->in_wr); s->in_wr = NULL; }
    if (s->out_rd) { CloseHandle(s->out_rd); s->out_rd = NULL; }
    if (s->ev) { CloseHandle(s->ev); s->ev = NULL; }
    if (s->proc) {
        WaitForSingleObject(s->proc, 5000);
        CloseHandle(s->proc);
        s->proc = NULL;
    }
    if (s->job) { CloseHandle(s->job); s->job = NULL; }
    s->buf_off = 0;
    s->buf_len = 0;
}

static CalProcSlot *cal_lookup_locked(int64_t handle) {
    if (handle <= 0) return NULL;
    int idx = (int)(handle & 0xff);
    uint32_t gen = (uint32_t)((uint64_t)handle >> 8);
    if (idx < 0 || idx >= CAL_PROC_SLOTS || gen == 0) return NULL;
    CalProcSlot *s = &cal_procs[idx];
    return (s->in_use && s->gen == gen) ? s : NULL;
}

static WCHAR *cal_build_env(void) {
    static const WCHAR *const allow[] = {
        L"SystemRoot", L"SystemDrive", L"WINDIR", L"PATH", L"TEMP", L"TMP",
        L"ProgramData", L"LOCALAPPDATA", L"BLOOD_OPENH264_PATH", L"ISOCAST_OPENH264",
        L"BLOOD_COMPOSITOR_CSO",
    };
    const size_t nkeys = sizeof allow / sizeof allow[0];
    size_t cap = 65536u;
    WCHAR *block = (WCHAR *)calloc(cap, sizeof(WCHAR));
    if (!block) return NULL;
    size_t pos = 0;
    WCHAR *val = (WCHAR *)malloc(32768u * sizeof(WCHAR));
    if (!val) { free(block); return NULL; }
    for (size_t i = 0; i < nkeys; ++i) {
        DWORD vl = GetEnvironmentVariableW(allow[i], val, 32768u);
        if (vl == 0 || vl >= 32768u) continue;
        size_t kl = wcslen(allow[i]);
        if (pos + kl + 1u + (size_t)vl + 2u > cap) continue;
        memcpy(block + pos, allow[i], kl * sizeof(WCHAR));
        pos += kl;
        block[pos++] = L'=';
        memcpy(block + pos, val, (size_t)vl * sizeof(WCHAR));
        pos += (size_t)vl;
        block[pos++] = 0;
    }
    free(val);
    block[pos] = 0;
    return block;
}

int64_t iso_cal_spawn(const uint8_t *exe, size_t exe_len, const uint8_t *data, size_t data_len) {
    if (!exe || exe_len == 0 || exe_len > 32000 || !data || data_len == 0 || data_len > CAL_MAX_INPUT) {
        return -1;
    }
    if (memchr(exe, '\0', exe_len) != NULL) return -1;
    int wlen = MultiByteToWideChar(CP_UTF8, MB_ERR_INVALID_CHARS, (const char *)exe, (int)exe_len, NULL, 0);
    if (wlen <= 0 || wlen >= 32000) return -1;
    WCHAR *wexe = (WCHAR *)malloc(((size_t)wlen + 1u) * sizeof(WCHAR));
    WCHAR *cmdline = (WCHAR *)malloc(((size_t)wlen + 48u) * sizeof(WCHAR));
    if (!wexe || !cmdline) { free(wexe); free(cmdline); return -1; }
    MultiByteToWideChar(CP_UTF8, MB_ERR_INVALID_CHARS, (const char *)exe, (int)exe_len, wexe, wlen);
    wexe[wlen] = 0;
    cmdline[0] = L'"';
    memcpy(cmdline + 1, wexe, (size_t)wlen * sizeof(WCHAR));
    static const WCHAR suffix[] = L"\" --machine-calibration-worker";
    memcpy(cmdline + 1 + wlen, suffix, sizeof suffix);

    HANDLE job = CreateJobObjectW(NULL, NULL);
    if (!job) { free(wexe); free(cmdline); return -1; }
    JOBOBJECT_EXTENDED_LIMIT_INFORMATION jli;
    memset(&jli, 0, sizeof jli);
    jli.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
    if (!SetInformationJobObject(job, JobObjectExtendedLimitInformation, &jli, sizeof jli)) {
        CloseHandle(job); free(wexe); free(cmdline); return -1;
    }

    HANDLE in_rd = NULL, in_wr = NULL, out_rd = NULL, out_wr = NULL, ev = NULL;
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
    HANDLE nul_err = CreateFileW(L"NUL", GENERIC_WRITE, FILE_SHARE_READ | FILE_SHARE_WRITE,
                                 &nul_sa, OPEN_EXISTING, FILE_ATTRIBUTE_NORMAL, NULL);
    if (nul_err == INVALID_HANDLE_VALUE ||
        !SetHandleInformation(in_rd, HANDLE_FLAG_INHERIT, HANDLE_FLAG_INHERIT) ||
        !SetHandleInformation(out_wr, HANDLE_FLAG_INHERIT, HANDLE_FLAG_INHERIT)) {
        if (nul_err != INVALID_HANDLE_VALUE) CloseHandle(nul_err);
        CloseHandle(in_rd); CloseHandle(in_wr); CloseHandle(out_rd); CloseHandle(out_wr); CloseHandle(ev);
        CloseHandle(job); free(wexe); free(cmdline); return -1;
    }

    // Write the bounded request (<= 16392 bytes) into the 64 KiB pipe before
    // resuming the child, and keep in_wr open as the parent-liveness pipe.
    uint8_t hdr[8];
    hdr[0] = 'I'; hdr[1] = 'C'; hdr[2] = 'A'; hdr[3] = 'L';
    uint32_t dlen = (uint32_t)data_len;
    hdr[4] = (uint8_t)(dlen & 0xffu);
    hdr[5] = (uint8_t)((dlen >> 8) & 0xffu);
    hdr[6] = (uint8_t)((dlen >> 16) & 0xffu);
    hdr[7] = (uint8_t)((dlen >> 24) & 0xffu);
    DWORD w1 = 0, w2 = 0;
    if (!WriteFile(in_wr, hdr, 8, &w1, NULL) || w1 != 8 ||
        !WriteFile(in_wr, data, (DWORD)data_len, &w2, NULL) || w2 != (DWORD)data_len) {
        CloseHandle(nul_err); CloseHandle(in_rd); CloseHandle(in_wr);
        CloseHandle(out_rd); CloseHandle(out_wr); CloseHandle(ev);
        CloseHandle(job); free(wexe); free(cmdline); return -1;
    }

    WCHAR *env_block = cal_build_env();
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
    if (env_block && attr_list && InitializeProcThreadAttributeList(attr_list, 1, 0, &attr_size)) {
        if (UpdateProcThreadAttribute(attr_list, 0, PROC_THREAD_ATTRIBUTE_HANDLE_LIST,
                                      inherit_list, sizeof inherit_list, NULL, NULL)) {
            si.lpAttributeList = attr_list;
            if (CreateProcessW(wexe, cmdline, NULL, NULL, TRUE,
                               CREATE_SUSPENDED | CREATE_NO_WINDOW | CREATE_UNICODE_ENVIRONMENT |
                               BELOW_NORMAL_PRIORITY_CLASS | EXTENDED_STARTUPINFO_PRESENT,
                               env_block, NULL, &si.StartupInfo, &pi)) {
                spawned = true;
            }
        }
        DeleteProcThreadAttributeList(attr_list);
    }
    free(env_block);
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

    int64_t handle = -1;
    AcquireSRWLockExclusive(&cal_proc_lock);
    for (int i = 0; i < CAL_PROC_SLOTS; ++i) {
        if (!cal_procs[i].in_use) {
            uint32_t gen = cal_next_gen++;
            if (cal_next_gen == 0 || cal_next_gen > 0x007fffffu) cal_next_gen = 1;
            memset(&cal_procs[i], 0, sizeof cal_procs[i]);
            cal_procs[i].in_use = true;
            cal_procs[i].gen = gen;
            cal_procs[i].job = job;
            cal_procs[i].proc = pi.hProcess;
            cal_procs[i].in_wr = in_wr;
            cal_procs[i].out_rd = out_rd;
            cal_procs[i].ev = ev;
            cal_procs[i].deadline_ms = GetTickCount64() + CAL_WALL_MS;
            handle = ((int64_t)gen << 8) | (int64_t)i;
            break;
        }
    }
    ReleaseSRWLockExclusive(&cal_proc_lock);
    if (handle < 0) {
        CalProcSlot tmp;
        memset(&tmp, 0, sizeof tmp);
        tmp.in_use = true; tmp.job = job; tmp.proc = pi.hProcess;
        tmp.in_wr = in_wr; tmp.out_rd = out_rd; tmp.ev = ev;
        cal_slot_kill_reap(&tmp);
    }
    return handle;
}

static int64_t cal_check_exit_locked(CalProcSlot *s) {
    if (!s->proc) return -2;
    if (WaitForSingleObject(s->proc, 0) == WAIT_TIMEOUT) return 0;
    DWORD code = 1;
    if (!GetExitCodeProcess(s->proc, &code)) code = 1;
    CloseHandle(s->proc); s->proc = NULL;
    if (s->in_wr) { CloseHandle(s->in_wr); s->in_wr = NULL; }
    if (s->job) { CloseHandle(s->job); s->job = NULL; }
    return (code == 0) ? -1 : -2;
}

int64_t iso_cal_poll(int64_t handle, uint8_t *dst, size_t cap) {
    if (!dst || cap == 0) return -2;
    AcquireSRWLockExclusive(&cal_proc_lock);
    CalProcSlot *s = cal_lookup_locked(handle);
    if (!s) { ReleaseSRWLockExclusive(&cal_proc_lock); return -2; }
    if (s->buf_off < s->buf_len) {
        size_t avail = s->buf_len - s->buf_off;
        size_t take = avail < cap ? avail : cap;
        memcpy(dst, s->read_buf + s->buf_off, take);
        s->buf_off += take;
        if (s->buf_off >= s->buf_len) { s->buf_off = 0; s->buf_len = 0; }
        ReleaseSRWLockExclusive(&cal_proc_lock);
        return (int64_t)take;
    }
    if (GetTickCount64() >= s->deadline_ms) {
        cal_slot_kill_reap(s);
        ReleaseSRWLockExclusive(&cal_proc_lock);
        return -3;
    }
    if (!s->out_rd) {
        int64_t r = cal_check_exit_locked(s);
        ReleaseSRWLockExclusive(&cal_proc_lock);
        return r;
    }
    if (!s->read_pending) {
        memset(&s->ov, 0, sizeof s->ov);
        s->ov.hEvent = s->ev;
        ResetEvent(s->ev);
        DWORD want = (DWORD)(cap < sizeof s->read_buf ? cap : sizeof s->read_buf);
        DWORD got = 0;
        if (ReadFile(s->out_rd, s->read_buf, want, &got, &s->ov)) {
            if (got == 0) {
                CloseHandle(s->out_rd); s->out_rd = NULL;
                CloseHandle(s->ev); s->ev = NULL;
                int64_t r = cal_check_exit_locked(s);
                ReleaseSRWLockExclusive(&cal_proc_lock);
                return r;
            }
            size_t take = (size_t)got < cap ? (size_t)got : cap;
            memcpy(dst, s->read_buf, take);
            if (take < (size_t)got) { s->buf_off = take; s->buf_len = (size_t)got; }
            ReleaseSRWLockExclusive(&cal_proc_lock);
            return (int64_t)take;
        }
        DWORD err = GetLastError();
        if (err == ERROR_IO_PENDING) {
            s->read_pending = true;
        } else if (err == ERROR_BROKEN_PIPE || err == ERROR_HANDLE_EOF || err == ERROR_PIPE_NOT_CONNECTED) {
            CloseHandle(s->out_rd); s->out_rd = NULL;
            CloseHandle(s->ev); s->ev = NULL;
            int64_t r = cal_check_exit_locked(s);
            ReleaseSRWLockExclusive(&cal_proc_lock);
            return r;
        } else {
            cal_slot_kill_reap(s);
            ReleaseSRWLockExclusive(&cal_proc_lock);
            return -2;
        }
    }
    DWORD w = WaitForSingleObject(s->ev, 0);
    if (w == WAIT_TIMEOUT) { ReleaseSRWLockExclusive(&cal_proc_lock); return 0; }
    if (w != WAIT_OBJECT_0) {
        cal_slot_kill_reap(s);
        ReleaseSRWLockExclusive(&cal_proc_lock);
        return -2;
    }
    DWORD got = 0;
    if (!GetOverlappedResult(s->out_rd, &s->ov, &got, FALSE)) {
        DWORD err = GetLastError();
        if (err == ERROR_IO_INCOMPLETE) { ReleaseSRWLockExclusive(&cal_proc_lock); return 0; }
        s->read_pending = false;
        if (err == ERROR_BROKEN_PIPE || err == ERROR_HANDLE_EOF || err == ERROR_PIPE_NOT_CONNECTED) {
            CloseHandle(s->out_rd); s->out_rd = NULL;
            CloseHandle(s->ev); s->ev = NULL;
            int64_t r = cal_check_exit_locked(s);
            ReleaseSRWLockExclusive(&cal_proc_lock);
            return r;
        }
        cal_slot_kill_reap(s);
        ReleaseSRWLockExclusive(&cal_proc_lock);
        return -2;
    }
    s->read_pending = false;
    if (got == 0) {
        CloseHandle(s->out_rd); s->out_rd = NULL;
        CloseHandle(s->ev); s->ev = NULL;
        int64_t r = cal_check_exit_locked(s);
        ReleaseSRWLockExclusive(&cal_proc_lock);
        return r;
    }
    size_t take = (size_t)got < cap ? (size_t)got : cap;
    memcpy(dst, s->read_buf, take);
    if (take < (size_t)got) { s->buf_off = take; s->buf_len = (size_t)got; }
    ReleaseSRWLockExclusive(&cal_proc_lock);
    return (int64_t)take;
}

void iso_cal_close(int64_t handle) {
    AcquireSRWLockExclusive(&cal_proc_lock);
    CalProcSlot *s = cal_lookup_locked(handle);
    if (s) {
        cal_slot_kill_reap(s);
        s->in_use = false;
    }
    ReleaseSRWLockExclusive(&cal_proc_lock);
}
