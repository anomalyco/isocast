// Matroska and WebM clip decoding for macOS: container parsing and codec
// header inspection run in pure Blood (blood/pkg/mkv/demux.blood via
// mkv_abi.blood). This file only invokes OS APIs (VideoToolbox, AudioToolbox,
// CoreVideo, CoreMedia, Accelerate/vImage, pread), the statically linked
// libvpx VP8 decoder, and IPC to the sandboxed `--vorbis-decode` child
// (vorbis_ipc.c).
#import "webm.h"
#include "vorbis_ipc.h"
#import <Accelerate/Accelerate.h>
#import <AudioToolbox/AudioToolbox.h>
#import <CoreVideo/CoreVideo.h>
#import <VideoToolbox/VideoToolbox.h>
#include <errno.h>
#include <fcntl.h>
#include <math.h>
#include <pthread.h>
#include <stdatomic.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/stat.h>
#include <unistd.h>

#include <vpx/vpx_decoder.h>
#include <vpx/vp8dx.h>

// --- Blood @export ABI (must match blood/apps/isocastd/mkv_abi.blood) ---

enum {
    MKV_VCODEC_NONE = 0,
    MKV_VCODEC_VP9 = 1,
    MKV_VCODEC_VP8 = 2,
    MKV_VCODEC_AV1 = 3,
    MKV_VCODEC_H264 = 4,
    MKV_VCODEC_HEVC = 5,

    MKV_ACODEC_NONE = 0,
    MKV_ACODEC_OPUS = 1,
    MKV_ACODEC_AAC = 2,
    MKV_ACODEC_VORBIS = 3,
};

typedef struct {
    uint64_t duration_ns;
    uint64_t video_track;
    uint64_t video_default_dur_ns;
    uint64_t audio_track;
    double audio_sample_rate;
    double audio_output_rate;
    uint64_t audio_codec_delay_ns;
    uint64_t audio_skip_frames;
    int64_t audio_offset_ns;
    uint32_t has_stated_duration;
    uint32_t is_webm;
    uint32_t has_video;
    uint32_t video_codec;
    uint32_t video_width;
    uint32_t video_height;
    uint32_t video_alpha;
    uint32_t video_encoded;
    uint32_t video_priv_len;
    int32_t video_matrix;
    int32_t video_primaries;
    int32_t video_transfer;
    int32_t video_range;
    uint32_t video_bits;
    uint32_t has_audio;
    uint32_t audio_codec;
    uint32_t audio_channels;
    uint32_t audio_in_channels;
    uint32_t audio_encoded;
    uint32_t audio_cookie_len;
    uint32_t audio_valid;
    uint32_t pad;
} MkvMeta;

typedef struct {
    int64_t time_ns;
    uint64_t data_off;
    uint64_t data_len;
    uint64_t alpha_off;
    uint64_t alpha_len;
    uint32_t has_alpha;
    uint32_t keyframe;
} MkvPacket;

typedef struct {
    int32_t matrix;
    int32_t primaries;
    int32_t transfer;
    uint32_t width;
    uint32_t height;
    uint8_t profile;
    uint8_t bit_depth;
    uint8_t full_range;
    uint8_t pad;
    uint8_t vpcc[12];
} MkvVp9Info;

_Static_assert(sizeof(MkvMeta) == 160, "MkvMeta size mismatch");
_Static_assert(offsetof(MkvMeta, has_stated_duration) == 72, "MkvMeta offset mismatch");
_Static_assert(offsetof(MkvMeta, audio_valid) == 152, "MkvMeta offset mismatch");
_Static_assert(sizeof(MkvPacket) == 48, "MkvPacket size mismatch");
_Static_assert(sizeof(MkvVp9Info) == 36, "MkvVp9Info size mismatch");
_Static_assert(offsetof(MkvVp9Info, vpcc) == 24, "MkvVp9Info offset mismatch");

extern uint64_t iso_mkv_open(int32_t fd, uint32_t cancel_id, uint64_t file_len,
                             bool compute_dur, MkvMeta *meta);
extern void iso_mkv_close(uint64_t handle);
extern uint64_t iso_mkv_copy_blob(uint64_t handle, uint32_t which, uint8_t *dst, size_t len);
extern bool iso_mkv_rewind(uint64_t handle);
extern int32_t iso_mkv_next_packet(uint64_t handle, int32_t fd, uint32_t cancel_id,
                                   uint64_t track, MkvPacket *pkt);
extern bool iso_mkv_vp9_info(const uint8_t *data, size_t len, int32_t c_matrix,
                             int32_t c_primaries, int32_t c_transfer, int32_t c_range,
                             MkvVp9Info *out);
extern int32_t iso_mkv_vp9_dims(const uint8_t *data, size_t len, uint32_t *dims, size_t dims_len);
extern int32_t iso_mkv_vp8_dims(const uint8_t *data, size_t len, uint32_t *dims, size_t dims_len);
extern int32_t iso_mkv_av1_dims(const uint8_t *data, size_t len, uint32_t *dims, size_t dims_len);
extern bool iso_mkv_h264_sps(const uint8_t *nal, size_t len, uint32_t *out, size_t out_len);
extern bool iso_mkv_hevc_sps(const uint8_t *nal, size_t len, uint32_t *out, size_t out_len);
extern uint32_t iso_mkv_opus_samples(const uint8_t *data, size_t len);
extern bool iso_mkv_vorbis_headers(const uint8_t *data, size_t len, uint64_t *offs, size_t offs_len);

enum {
    WEBM_SAMPLE_RATE = 48000,
    WEBM_AUDIO_CHUNK = 1024,
    WEBM_REORDER_DEPTH = 4,
    WEBM_VT_REF_FRAMES = 4,
    WEBM_DEFAULT_AHEAD = 3,
    WEBM_MAX_DIM = 8192,
    WEBM_VP8_THREADS = 4,
    WEBM_MAX_PENDING = 32,
    WEBM_MAX_VT_OUT = 16,
    WEBM_MAX_SPS_BYTES = 65536,
    WEBM_MAX_HIDDEN_FRAMES = 4096,
    WEBM_MAX_AUDIO_SKIP_ITERS = 2048,
    WEBM_MAX_VORBIS_EMPTY = 256,
    WEBM_CANCEL_SLOTS = 512,
    WEBM_DUR_CACHE_CAP = 64,
    WEBM_READ_FAILED = 0x72656164, // 'read'
};

static const uint64_t WEBM_MAX_PACKET_BYTES = 64u * 1024u * 1024u;
static const uint64_t WEBM_MAX_AUDIO_PACKET_BYTES = 4u * 1024u * 1024u;
// Frames larger than 16 MiB BGRA (e.g. 4K = 31.6 MiB) keep a 1-frame lookahead
// ring (plus current image and next = 3 BGRA surfaces) so multiple 4K clips fit
// inside the shared 512 MiB video budget.
static const size_t WEBM_LARGE_FRAME_BYTES = 16u * 1024u * 1024u;
static const int64_t WEBM_MAX_DURATION_NS = 30LL * 24LL * 3600LL * 1000000000LL;
static const size_t WEBM_READ_CHUNK = 1024u * 1024u;

typedef struct {
    uint8_t *data;
    size_t len;
    size_t cap;
} ByteBuf;

static bool bbReserve(ByteBuf *b, size_t extra, size_t maxCap) {
    if (extra > maxCap || b->len > maxCap - extra) return false;
    size_t need = b->len + extra;
    if (need <= b->cap) return true;
    size_t nc = b->cap ? b->cap : 4096u;
    while (nc < need) {
        if (nc > maxCap / 2u) { nc = maxCap; break; }
        nc *= 2u;
    }
    uint8_t *p = realloc(b->data, nc);
    if (!p) return false;
    b->data = p;
    b->cap = nc;
    return true;
}

static bool bbCopy(ByteBuf *b, const uint8_t *src, size_t len, size_t maxCap) {
    b->len = 0;
    if (len == 0) return true;
    if (!src || !bbReserve(b, len, maxCap)) return false;
    memcpy(b->data, src, len);
    b->len = len;
    return true;
}

static void putLe32(uint8_t *p, uint32_t v) {
    p[0] = (uint8_t)(v & 0xffu);
    p[1] = (uint8_t)((v >> 8) & 0xffu);
    p[2] = (uint8_t)((v >> 16) & 0xffu);
    p[3] = (uint8_t)((v >> 24) & 0xffu);
}

// --- Video memory accounting (charged against actual decoded dimensions) ---

static bool addU64(uint64_t a, uint64_t b, uint64_t *out) {
    if (b > UINT64_MAX - a) return false;
    *out = a + b;
    return true;
}

static bool mulU64(uint64_t a, uint64_t b, uint64_t *out) {
    if (a != 0 && b > UINT64_MAX / a) return false;
    *out = a * b;
    return true;
}

static bool validDims(uint32_t w, uint32_t h) {
    return w >= 1u && h >= 1u && w <= WEBM_MAX_DIM && h <= WEBM_MAX_DIM;
}

static uint64_t bgraFrameBytes(uint32_t w, uint32_t h) {
    uint64_t stride = ((uint64_t)w * 4u + 63u) & ~63ULL;
    return stride * (uint64_t)h;
}

static uint64_t yuvFrameBytes(uint32_t w, uint32_t h, uint32_t bitDepth, uint32_t chroma) {
    uint64_t bpc = (bitDepth > 8u) ? 2u : 1u;
    uint64_t aw = ((uint64_t)w + 15u) & ~15ULL;
    uint64_t ah = ((uint64_t)h + 15u) & ~15ULL;
    uint64_t stride = (aw * bpc + 63u) & ~63ULL;
    if (chroma >= 3u) return 3u * stride * ah; // 4:4:4 (including separate_colour_plane)
    if (chroma == 2u) return 2u * stride * ah; // 4:2:2
    return stride * ah + stride * (ah / 2u);   // 4:2:0 (also bounds 4:0:0)
}

static uint64_t yuv420FrameBytes(uint32_t w, uint32_t h, uint32_t bitDepth) {
    return yuvFrameBytes(w, h, bitDepth, 1u);
}

// Exact upper bound on one libvpx VP8 decoder instance (vp8_alloc_frame_buffers:
// 4 bordered YV12 buffers with VP8BORDERINPIXELS=32, temp_scale_frame, MODE_INFO
// array [76 B on arm64, charged at 128 B], above_context, and multithread row
// buffers from vp8mt_alloc_temp_buffers).
static uint64_t vp8StreamBytes(uint32_t w, uint32_t h) {
    uint64_t aw = ((uint64_t)w + 15u) & ~15ULL;
    uint64_t ah = ((uint64_t)h + 15u) & ~15ULL;
    const uint64_t border = 32u;
    uint64_t yStride = (aw + 2u * border + 31u) & ~31ULL;
    uint64_t yPlane = (ah + 2u * border) * yStride;
    uint64_t uvPlane = (ah / 2u + border) * (yStride / 2u);
    uint64_t yv12 = yPlane + 2u * uvPlane;
    uint64_t tempScale = (16u + 2u * border) * yStride + 2u * (8u + border) * (yStride / 2u);
    uint64_t mbCols = aw >> 4;
    uint64_t mbRows = ah >> 4;
    uint64_t mip = (mbCols + 1u) * (mbRows + 1u) * 128u;
    uint64_t mt = (mbRows + 1u) * (2u * aw + 256u) + mbCols * 64u + 65536u;
    return 4u * yv12 + tempScale + mip + mt;
}

static unsigned defaultAheadForBgra(uint64_t bgra) {
    return bgra > (uint64_t)WEBM_LARGE_FRAME_BYTES ? 1u : (unsigned)WEBM_DEFAULT_AHEAD;
}

static bool calcVideoSourceBytes(uint32_t codec, bool hasAlpha,
                                 uint32_t colorW, uint32_t colorH,
                                 uint32_t colorBits, uint32_t colorChroma,
                                 uint32_t alphaW, uint32_t alphaH, uint32_t alphaBits,
                                 size_t reorder, unsigned ringSlots,
                                 size_t baseImageBytes,
                                 size_t *totalOut, size_t *extraImgOut) {
    if (!validDims(colorW, colorH) || ringSlots == 0) return false;
    uint64_t bgra = bgraFrameBytes(colorW, colorH);
    uint64_t extraImg = bgra > (uint64_t)baseImageBytes ? (bgra - (uint64_t)baseImageBytes) : 0u;
    // `next` (1) + `ring` (ringSlots; an in-flight decode fills the last free slot).
    uint64_t outBytes = 0;
    if (!mulU64(bgra, (uint64_t)ringSlots + 1u, &outBytes)) return false;

    uint64_t dec = 0;
    uint32_t aw = alphaW ? alphaW : colorW;
    uint32_t ah = alphaH ? alphaH : colorH;
    if (hasAlpha && !validDims(aw, ah)) return false;

    if (codec == MKV_VCODEC_VP8) {
        dec = vp8StreamBytes(colorW, colorH);
        if (hasAlpha && !addU64(dec, vp8StreamBytes(aw, ah), &dec)) return false;
    } else {
        uint64_t cRef = yuvFrameBytes(colorW, colorH, colorBits, colorChroma);
        if (!mulU64(cRef, WEBM_VT_REF_FRAMES, &dec)) return false;
        if (reorder > 0) {
            // H.264/HEVC stay in biplanar 4:2:0 while queued in pending[] and
            // convert to 32BGRA only when popped (up to reorder + 1 queued).
            uint64_t cPend = yuv420FrameBytes(colorW, colorH, colorBits);
            uint64_t rBytes = 0;
            if (!mulU64(cPend, (uint64_t)reorder + 1u, &rBytes) || !addU64(dec, rBytes, &dec)) {
                return false;
            }
        }
        if (hasAlpha) {
            // Alpha VT session: reference frames + 1 decoded alpha surface +
            // 1 scratch BGRA when the color surface is not modifiable in place.
            uint64_t aYuv = yuv420FrameBytes(aw, ah, alphaBits ? alphaBits : 8u);
            uint64_t aBytes = 0;
            if (!mulU64(aYuv, WEBM_VT_REF_FRAMES + 1u, &aBytes) ||
                !addU64(dec, aBytes, &dec) ||
                !addU64(dec, bgra, &dec)) {
                return false;
            }
        }
    }
    uint64_t total = 0;
    if (!addU64(dec, outBytes, &total) || !addU64(total, extraImg, &total) ||
        total > (uint64_t)SIZE_MAX) {
        return false;
    }
    *totalOut = (size_t)total;
    *extraImgOut = (size_t)extraImg;
    return true;
}

// --- H.264 / HEVC SPS queries (via pure-Blood blood/pkg/{h264,hevc}/sps.blood) ---
// Charge against pre-crop coded_width/coded_height and SPS-signalled bit depth
// and chroma format so a heavy conformance/frame crop (e.g. 3840x2160 -> 16x16)
// cannot bypass the video budget; keep cropped width/height for display output.

typedef struct {
    uint32_t codedW;
    uint32_t codedH;
    uint32_t dispW;
    uint32_t dispH;
    uint32_t bits;
    uint32_t chroma;
} SpsSummary;

static uint16_t getBe16(const uint8_t *p) {
    return (uint16_t)(((uint16_t)p[0] << 8) | (uint16_t)p[1]);
}

static bool foldSpsNal(uint32_t codec, const uint8_t *nal, size_t len, SpsSummary *acc) {
    if (!nal || len == 0 || len > WEBM_MAX_SPS_BYTES) return false;
    uint32_t info[6] = { 0 };
    bool ok = (codec == MKV_VCODEC_H264)
        ? iso_mkv_h264_sps(nal, len, info, 6)
        : iso_mkv_hevc_sps(nal, len, info, 6);
    if (!ok || info[0] == 0 || info[1] == 0 || info[2] == 0 || info[3] == 0 ||
        info[2] > info[0] || info[3] > info[1] || info[4] < 8u || info[5] > 3u) {
        return false;
    }
    if (info[0] > acc->codedW) acc->codedW = info[0];
    if (info[1] > acc->codedH) acc->codedH = info[1];
    if (info[2] > acc->dispW) acc->dispW = info[2];
    if (info[3] > acc->dispH) acc->dispH = info[3];
    if (info[4] > acc->bits) acc->bits = info[4];
    if (info[5] > acc->chroma) acc->chroma = info[5];
    return true;
}

static bool parseAvccDims(const uint8_t *p, size_t len, SpsSummary *out,
                          uint8_t *nalLenOut, ByteBuf *firstSps) {
    memset(out, 0, sizeof *out);
    out->bits = 8u;
    out->chroma = 1u;
    if (!p || len < 7u || p[0] != 1u) return false;
    uint8_t profile = p[1];
    uint8_t nls = (uint8_t)((p[4] & 0x03u) + 1u);
    if (nls != 1u && nls != 2u && nls != 4u) return false;
    size_t numSps = p[5] & 0x1fu;
    if (numSps == 0 || numSps > 32u) return false;
    const uint8_t *sps0 = NULL;
    size_t sps0Len = 0;
    size_t pos = 6u;
    for (size_t i = 0; i < numSps; ++i) {
        if (len - pos < 2u) return false;
        size_t sl = getBe16(p + pos);
        pos += 2u;
        if (sl == 0 || sl > len - pos) return false;
        if (!foldSpsNal(MKV_VCODEC_H264, p + pos, sl, out)) return false;
        if (i == 0) { sps0 = p + pos; sps0Len = sl; }
        pos += sl;
    }
    if (len - pos < 1u) return false;
    size_t numPps = p[pos++];
    if (numPps == 0 || numPps > 32u) return false;
    for (size_t i = 0; i < numPps; ++i) {
        if (len - pos < 2u) return false;
        size_t pl = getBe16(p + pos);
        pos += 2u;
        if (pl == 0 || pl > len - pos) return false;
        pos += pl;
    }
    if ((profile == 100u || profile == 110u || profile == 122u || profile == 144u) &&
        len - pos >= 3u) {
        uint32_t cf = p[pos] & 0x03u;
        uint32_t bl = 8u + (p[pos + 1] & 0x07u);
        uint32_t bc = 8u + (p[pos + 2] & 0x07u);
        if (cf > out->chroma) out->chroma = cf;
        if (bl > out->bits) out->bits = bl;
        if (bc > out->bits) out->bits = bc;
    }
    if (!bbCopy(firstSps, sps0, sps0Len, WEBM_MAX_SPS_BYTES)) return false;
    *nalLenOut = nls;
    return true;
}

static bool parseHvccDims(const uint8_t *p, size_t len, SpsSummary *out,
                          uint8_t *nalLenOut, ByteBuf *firstSps) {
    memset(out, 0, sizeof *out);
    if (!p || len < 23u) return false;
    uint32_t cf = p[16] & 0x03u;
    uint32_t bl = 8u + (p[17] & 0x07u);
    uint32_t bc = 8u + (p[18] & 0x07u);
    out->bits = bl > bc ? bl : bc;
    out->chroma = cf > 1u ? cf : 1u;
    uint8_t nls = (uint8_t)((p[21] & 0x03u) + 1u);
    if (nls != 1u && nls != 2u && nls != 4u) return false;
    size_t numArrays = p[22];
    size_t pos = 23u;
    const uint8_t *sps0 = NULL;
    size_t sps0Len = 0;
    size_t nVps = 0, nSps = 0, nPps = 0;
    for (size_t a = 0; a < numArrays; ++a) {
        if (len - pos < 3u) return false;
        uint8_t ntype = p[pos] & 0x3fu;
        size_t cnt = getBe16(p + pos + 1u);
        pos += 3u;
        for (size_t i = 0; i < cnt; ++i) {
            if (len - pos < 2u) return false;
            size_t nl = getBe16(p + pos);
            pos += 2u;
            if (nl == 0 || nl > len - pos) return false;
            if (ntype == 32u) {
                if (nVps >= 16u) return false;
                nVps++;
            } else if (ntype == 33u) {
                if (nSps >= 16u) return false;
                if (!foldSpsNal(MKV_VCODEC_HEVC, p + pos, nl, out)) return false;
                if (nSps == 0) { sps0 = p + pos; sps0Len = nl; }
                nSps++;
            } else if (ntype == 34u) {
                if (nPps >= 32u) return false;
                nPps++;
            }
            pos += nl;
        }
    }
    if (nVps == 0 || nSps == 0 || nPps == 0) return false;
    if (!bbCopy(firstSps, sps0, sps0Len, WEBM_MAX_SPS_BYTES)) return false;
    *nalLenOut = nls;
    return true;
}

static bool scanInbandSps(uint32_t codec, uint8_t nls,
                          const uint8_t *data, size_t len,
                          const ByteBuf *savedSps, SpsSummary *out) {
    memset(out, 0, sizeof *out);
    if (nls != 1u && nls != 2u && nls != 4u) return false;
    size_t nNew = 0;
    size_t pos = 0;
    while (pos < len) {
        if (len - pos < nls) return false;
        uint32_t nl = 0;
        for (uint8_t b = 0; b < nls; ++b) nl = (nl << 8) | data[pos + b];
        pos += nls;
        if (nl == 0 || (size_t)nl > len - pos) return false;
        const uint8_t *nal = data + pos;
        uint8_t nt = (codec == MKV_VCODEC_H264) ? (nal[0] & 0x1fu) : ((nal[0] >> 1) & 0x3fu);
        uint8_t spsType = (codec == MKV_VCODEC_H264) ? 7u : 33u;
        if (nt == spsType && (nl != savedSps->len || memcmp(nal, savedSps->data, nl) != 0)) {
            if (nNew >= 16u || !foldSpsNal(codec, nal, nl, out)) return false;
            nNew++;
        }
        pos += nl;
    }
    return true;
}

// --- Cancellation table & pread callback for Blood ---

static pthread_mutex_t gCancelLock = PTHREAD_MUTEX_INITIALIZER;
static bool gCancelUsed[WEBM_CANCEL_SLOTS];
static _Atomic int gCancelFlag[WEBM_CANCEL_SLOTS];
static volatile int *_Atomic gCancelExt[WEBM_CANCEL_SLOTS];

static uint32_t cancelAlloc(volatile int *ext) {
    uint32_t id = 0;
    pthread_mutex_lock(&gCancelLock);
    for (uint32_t i = 1; i < WEBM_CANCEL_SLOTS; ++i) {
        if (!gCancelUsed[i]) {
            gCancelUsed[i] = true;
            atomic_store_explicit(&gCancelFlag[i], 0, memory_order_release);
            atomic_store_explicit(&gCancelExt[i], ext, memory_order_release);
            id = i;
            break;
        }
    }
    pthread_mutex_unlock(&gCancelLock);
    return id;
}

static void cancelSetExt(uint32_t id, volatile int *ext) {
    if (id > 0 && id < WEBM_CANCEL_SLOTS) {
        atomic_store_explicit(&gCancelExt[id], ext, memory_order_release);
    }
}

static void cancelTrip(uint32_t id) {
    if (id > 0 && id < WEBM_CANCEL_SLOTS) {
        atomic_store_explicit(&gCancelFlag[id], 1, memory_order_release);
    }
}

static void cancelFree(uint32_t id) {
    if (id == 0 || id >= WEBM_CANCEL_SLOTS) return;
    pthread_mutex_lock(&gCancelLock);
    atomic_store_explicit(&gCancelExt[id], NULL, memory_order_release);
    atomic_store_explicit(&gCancelFlag[id], 0, memory_order_release);
    gCancelUsed[id] = false;
    pthread_mutex_unlock(&gCancelLock);
}

static bool cancelActive(uint32_t id) {
    if (id == 0 || id >= WEBM_CANCEL_SLOTS) return false;
    if (atomic_load_explicit(&gCancelFlag[id], memory_order_acquire)) return true;
    volatile int *ext = atomic_load_explicit(&gCancelExt[id], memory_order_acquire);
    if (ext && __atomic_load_n(ext, __ATOMIC_ACQUIRE)) return true;
    return false;
}

uint64_t iso_mkv_pread(int32_t fd, uint32_t cancel_id, uint64_t offset, uint8_t *dst, size_t len) {
    if (fd < 0 || !dst || len == 0 || offset > (uint64_t)INT64_MAX) return 0;
    if (cancelActive(cancel_id)) return 0;
    ssize_t got;
    do {
        got = pread(fd, dst, len, (off_t)offset);
    } while (got < 0 && errno == EINTR && !cancelActive(cancel_id));
    return got > 0 ? (uint64_t)got : 0;
}

static bool readFileRange(int fd, off_t fileSize, uint32_t cancelId,
                          uint64_t off, uint64_t len, uint8_t *dst) {
    if (len == 0) return true;
    if (fd < 0 || fileSize <= 0 || !dst) return false;
    uint64_t flen = (uint64_t)fileSize;
    if (off > flen || len > flen - off) return false;
    uint64_t done = 0;
    while (done < len) {
        if (cancelActive(cancelId)) return false;
        size_t want = (size_t)((len - done > WEBM_READ_CHUNK) ? WEBM_READ_CHUNK : (len - done));
        ssize_t got;
        do {
            got = pread(fd, dst + done, want, (off_t)(off + done));
        } while (got < 0 && errno == EINTR && !cancelActive(cancelId));
        if (got <= 0) return false;
        done += (uint64_t)got;
    }
    return true;
}

// --- Duration cache (64 entries, keyed by file identity) ---

typedef struct {
    uint64_t dev, ino, size, durNs;
    int64_t mtimeSec, mtimeNsec;
} DurEntry;

static pthread_mutex_t gDurLock = PTHREAD_MUTEX_INITIALIZER;
static DurEntry gDurCache[WEBM_DUR_CACHE_CAP];
static size_t gDurCount = 0;
static size_t gDurNext = 0;

static bool durCacheGet(const struct stat *st, uint64_t *outNs) {
    bool hit = false;
    pthread_mutex_lock(&gDurLock);
    for (size_t i = 0; i < gDurCount; ++i) {
        const DurEntry *e = &gDurCache[i];
        if (e->dev == (uint64_t)st->st_dev && e->ino == (uint64_t)st->st_ino &&
            e->size == (uint64_t)st->st_size &&
            e->mtimeSec == (int64_t)st->st_mtimespec.tv_sec &&
            e->mtimeNsec == (int64_t)st->st_mtimespec.tv_nsec) {
            *outNs = e->durNs;
            hit = true;
            break;
        }
    }
    pthread_mutex_unlock(&gDurLock);
    return hit;
}

static void durCachePut(const struct stat *st, uint64_t durNs) {
    pthread_mutex_lock(&gDurLock);
    for (size_t i = 0; i < gDurCount; ++i) {
        const DurEntry *e = &gDurCache[i];
        if (e->dev == (uint64_t)st->st_dev && e->ino == (uint64_t)st->st_ino &&
            e->size == (uint64_t)st->st_size &&
            e->mtimeSec == (int64_t)st->st_mtimespec.tv_sec &&
            e->mtimeNsec == (int64_t)st->st_mtimespec.tv_nsec) {
            pthread_mutex_unlock(&gDurLock);
            return;
        }
    }
    DurEntry ent = {
        (uint64_t)st->st_dev, (uint64_t)st->st_ino, (uint64_t)st->st_size, durNs,
        (int64_t)st->st_mtimespec.tv_sec, (int64_t)st->st_mtimespec.tv_nsec,
    };
    gDurCache[gDurNext] = ent;
    gDurNext = (gDurNext + 1u) % WEBM_DUR_CACHE_CAP;
    if (gDurCount < WEBM_DUR_CACHE_CAP) gDurCount++;
    pthread_mutex_unlock(&gDurLock);
}

static int64_t nsToSamplesRound(int64_t ns) {
    if (ns > WEBM_MAX_DURATION_NS) ns = WEBM_MAX_DURATION_NS;
    if (ns < -WEBM_MAX_DURATION_NS) ns = -WEBM_MAX_DURATION_NS;
    if (ns >= 0) {
        return (int64_t)(((__int128)ns * WEBM_SAMPLE_RATE + 500000000) / 1000000000);
    }
    return -(int64_t)(((__int128)(-ns) * WEBM_SAMPLE_RATE + 500000000) / 1000000000);
}

static int64_t satAddI64(int64_t a, int64_t b) {
    if (b > 0 && a > INT64_MAX - b) return INT64_MAX;
    if (b < 0 && a < INT64_MIN - b) return INT64_MIN;
    return a + b;
}

// --- CoreVideo colour tags & BGRA pool ---

typedef struct {
    CFStringRef matrix;
    CFStringRef primaries;
    CFStringRef transfer;
} ColorTags;

static ColorTags makeColorTags(int32_t mat, int32_t prim, int32_t tr, bool default709) {
    ColorTags t = { NULL, NULL, NULL };
    switch (mat) {
        case 1: t.matrix = kCVImageBufferYCbCrMatrix_ITU_R_709_2; break;
        case 5: case 6: t.matrix = kCVImageBufferYCbCrMatrix_ITU_R_601_4; break;
        case 7: t.matrix = kCVImageBufferYCbCrMatrix_SMPTE_240M_1995; break;
        case 9: case 10: t.matrix = kCVImageBufferYCbCrMatrix_ITU_R_2020; break;
        default: if (default709) t.matrix = kCVImageBufferYCbCrMatrix_ITU_R_709_2; break;
    }
    switch (prim) {
        case 1: t.primaries = kCVImageBufferColorPrimaries_ITU_R_709_2; break;
        case 5: case 6: t.primaries = kCVImageBufferColorPrimaries_SMPTE_C; break;
        case 9: t.primaries = kCVImageBufferColorPrimaries_ITU_R_2020; break;
        case 12: t.primaries = kCVImageBufferColorPrimaries_P3_D65; break;
        default: if (default709) t.primaries = kCVImageBufferColorPrimaries_ITU_R_709_2; break;
    }
    switch (tr) {
        case 1: case 6: case 14: case 15: t.transfer = kCVImageBufferTransferFunction_ITU_R_709_2; break;
        case 13: t.transfer = kCVImageBufferTransferFunction_sRGB; break;
        case 16: t.transfer = kCVImageBufferTransferFunction_SMPTE_ST_2084_PQ; break;
        case 18: t.transfer = kCVImageBufferTransferFunction_ITU_R_2100_HLG; break;
        default: if (default709) t.transfer = kCVImageBufferTransferFunction_ITU_R_709_2; break;
    }
    return t;
}

static CVPixelBufferRef allocBgraFromPool(CVPixelBufferPoolRef *pool, uint32_t *pw, uint32_t *ph,
                                          uint32_t w, uint32_t h) {
    if (w == 0 || h == 0 || w > WEBM_MAX_DIM || h > WEBM_MAX_DIM) return NULL;
    if (!*pool || *pw != w || *ph != h) {
        if (*pool) {
            CVPixelBufferPoolFlush(*pool, kCVPixelBufferPoolFlushExcessBuffers);
            CVPixelBufferPoolRelease(*pool);
            *pool = NULL;
        }
        NSDictionary *poolAttrs = @{
            (id)kCVPixelBufferPoolMinimumBufferCountKey: @0,
            (id)kCVPixelBufferPoolMaximumBufferAgeKey: @0.5,
        };
        NSDictionary *attrs = @{
            (id)kCVPixelBufferPixelFormatTypeKey: @(kCVPixelFormatType_32BGRA),
            (id)kCVPixelBufferWidthKey: @(w),
            (id)kCVPixelBufferHeightKey: @(h),
            (id)kCVPixelBufferIOSurfacePropertiesKey: @{},
            (id)kCVPixelBufferMetalCompatibilityKey: @YES,
        };
        if (CVPixelBufferPoolCreate(NULL, (__bridge CFDictionaryRef)poolAttrs,
                                    (__bridge CFDictionaryRef)attrs, pool) != kCVReturnSuccess || !*pool) {
            return NULL;
        }
        *pw = w;
        *ph = h;
    }
    CVPixelBufferRef pb = NULL;
    if (CVPixelBufferPoolCreatePixelBuffer(NULL, *pool, &pb) != kCVReturnSuccess) return NULL;
    return pb;
}

// --- VideoToolbox decoder wrapper ---

typedef struct {
    CVPixelBufferRef pb;
    BOOL modifiable;
    BOOL hasPts;
    int64_t ptsNs;
    size_t chargedBytes; // surplus bytes reserved before CVPixelBufferRetain
} VtFrame;

typedef struct {
    pthread_mutex_t mu;
    OSStatus err;
    BOOL oom;
    uint32_t maxW;
    uint32_t maxH;
    IsoVideoBudget budget;
    size_t freeSlots; // frames already covered by the source's reservation
    size_t slotBytes; // byte charge per surplus frame beyond freeSlots
    VtFrame frames[WEBM_MAX_VT_OUT];
    size_t count;
} VtOut;

typedef struct {
    VTDecompressionSessionRef session;
    CMFormatDescriptionRef format;
    VtOut *out;
    uint32_t width;
    uint32_t height;
} VtDec;

static void vtFrameRelease(VtFrame *f, IsoVideoBudget budget) {
    if (f->pb) { CVPixelBufferRelease(f->pb); f->pb = NULL; }
    if (f->chargedBytes > 0) {
        size_t b = f->chargedBytes;
        f->chargedBytes = 0;
        if (budget.release) budget.release(b);
    }
}

static void onVtDecoded(void *refcon, void *frameRefcon, OSStatus status,
                        VTDecodeInfoFlags flags, CVImageBufferRef image,
                        CMTime pts, CMTime duration) {
    (void)frameRefcon;
    (void)duration;
    if (!refcon) return;
    VtOut *out = (VtOut *)refcon;
    pthread_mutex_lock(&out->mu);
    if (status != noErr) {
        out->err = status;
        pthread_mutex_unlock(&out->mu);
        return;
    }
    if (image && out->err == noErr) {
        size_t iw = CVPixelBufferGetWidth(image);
        size_t ih = CVPixelBufferGetHeight(image);
        if (iw == 0 || ih == 0 || iw > out->maxW || ih > out->maxH ||
            out->count >= WEBM_MAX_VT_OUT) {
            out->err = kVTParameterErr;
        } else {
            // Charge any callback frame beyond the source's already-reserved
            // freeSlots BEFORE retaining it, so a decode/flush burst cannot
            // hold uncharged surfaces past the global cap.
            size_t charged = 0;
            if (out->count >= out->freeSlots) {
                charged = out->slotBytes;
                if (charged > 0 && out->budget.reserve && !out->budget.reserve(charged)) {
                    out->err = kVTParameterErr;
                    out->oom = YES;
                    pthread_mutex_unlock(&out->mu);
                    return;
                }
            }
            BOOL hasPts = CMTIME_IS_NUMERIC(pts);
            int64_t t = hasPts
                ? CMTimeConvertScale(pts, 1000000000, kCMTimeRoundingMethod_Default).value
                : 0;
            out->frames[out->count++] = (VtFrame){
                CVPixelBufferRetain(image),
                (flags & kVTDecodeInfo_ImageBufferModifiable) != 0,
                hasPts,
                t,
                charged,
            };
        }
    }
    pthread_mutex_unlock(&out->mu);
}

static void vtDecDestroy(VtDec *d) {
    if (!d) return;
    if (d->session) {
        VTDecompressionSessionInvalidate(d->session);
        CFRelease(d->session);
        d->session = NULL;
    }
    if (d->format) {
        CFRelease(d->format);
        d->format = NULL;
    }
    if (d->out) {
        for (size_t i = 0; i < d->out->count; ++i) {
            vtFrameRelease(&d->out->frames[i], d->out->budget);
        }
        pthread_mutex_destroy(&d->out->mu);
        free(d->out);
        d->out = NULL;
    }
    free(d);
}

static VtDec *vtDecCreate(CMVideoCodecType codec, uint32_t w, uint32_t h,
                          NSString *atomKey, const uint8_t *atom, size_t atomLen,
                          ColorTags tags, int fullRange /* -1 unset, 0 no, 1 yes */,
                          OSType pixelFormat, IsoVideoBudget budget) {
    if (w == 0 || h == 0 || w > WEBM_MAX_DIM || h > WEBM_MAX_DIM || !atomKey || !atom || atomLen == 0) {
        return NULL;
    }
    NSMutableDictionary *ext = [NSMutableDictionary dictionary];
    ext[(id)kCMFormatDescriptionExtension_SampleDescriptionExtensionAtoms] = @{
        atomKey: [NSData dataWithBytes:atom length:atomLen],
    };
    if (tags.matrix) ext[(id)kCVImageBufferYCbCrMatrixKey] = (__bridge id)tags.matrix;
    if (tags.primaries) ext[(id)kCVImageBufferColorPrimariesKey] = (__bridge id)tags.primaries;
    if (tags.transfer) ext[(id)kCVImageBufferTransferFunctionKey] = (__bridge id)tags.transfer;
    if (fullRange >= 0) ext[(id)kCMFormatDescriptionExtension_FullRangeVideo] = @(fullRange != 0);

    CMFormatDescriptionRef fmt = NULL;
    OSStatus st = CMVideoFormatDescriptionCreate(NULL, codec, (int32_t)w, (int32_t)h,
                                                 (__bridge CFDictionaryRef)ext, &fmt);
    if (st != noErr || !fmt) return NULL;

    VtOut *out = calloc(1, sizeof(VtOut));
    if (!out) { CFRelease(fmt); return NULL; }
    pthread_mutex_init(&out->mu, NULL);
    out->maxW = w;
    out->maxH = h;
    out->budget = budget;
    out->freeSlots = 0;
    uint64_t defSlot = (pixelFormat == kCVPixelFormatType_32BGRA)
        ? bgraFrameBytes(w, h)
        : yuv420FrameBytes(w, h, (pixelFormat == kCVPixelFormatType_420YpCbCr10BiPlanarVideoRange ||
                                  pixelFormat == kCVPixelFormatType_420YpCbCr10BiPlanarFullRange) ? 10u : 8u);
    out->slotBytes = defSlot > (uint64_t)SIZE_MAX ? SIZE_MAX : (size_t)defSlot;

    NSDictionary *attrs = @{
        (id)kCVPixelBufferPixelFormatTypeKey: @(pixelFormat),
        (id)kCVPixelBufferWidthKey: @(w),
        (id)kCVPixelBufferHeightKey: @(h),
        (id)kCVPixelBufferIOSurfacePropertiesKey: @{},
        (id)kCVPixelBufferMetalCompatibilityKey: @YES,
    };
    VTDecompressionOutputCallbackRecord cb = { onVtDecoded, out };
    VTDecompressionSessionRef sess = NULL;
    st = VTDecompressionSessionCreate(NULL, fmt, NULL, (__bridge CFDictionaryRef)attrs, &cb, &sess);
    if (st != noErr || !sess) {
        pthread_mutex_destroy(&out->mu);
        free(out);
        CFRelease(fmt);
        return NULL;
    }
    VtDec *d = calloc(1, sizeof(VtDec));
    if (!d) {
        VTDecompressionSessionInvalidate(sess);
        CFRelease(sess);
        pthread_mutex_destroy(&out->mu);
        free(out);
        CFRelease(fmt);
        return NULL;
    }
    d->session = sess;
    d->format = fmt;
    d->out = out;
    d->width = w;
    d->height = h;
    return d;
}

static void vtOutArm(VtOut *out, size_t freeSlots, size_t slotBytes) {
    pthread_mutex_lock(&out->mu);
    out->freeSlots = freeSlots;
    out->slotBytes = slotBytes;
    out->oom = NO;
    pthread_mutex_unlock(&out->mu);
}

static bool vtDecDecode(VtDec *d, const uint8_t *data, size_t len, int64_t timeNs,
                        size_t freeSlots, size_t slotBytes,
                        VtFrame *dst, size_t *outCount, BOOL *oomOut) {
    *outCount = 0;
    if (oomOut) *oomOut = NO;
    if (!d || !data || len == 0) return false;
    CMBlockBufferRef bb = NULL;
    if (CMBlockBufferCreateWithMemoryBlock(NULL, (void *)data, len, kCFAllocatorNull,
                                           NULL, 0, len, 0, &bb) != kCMBlockBufferNoErr || !bb) {
        return false;
    }
    CMSampleTimingInfo ti = {
        .duration = kCMTimeInvalid,
        .presentationTimeStamp = CMTimeMake(timeNs, 1000000000),
        .decodeTimeStamp = kCMTimeInvalid,
    };
    CMSampleBufferRef sb = NULL;
    OSStatus st = CMSampleBufferCreateReady(NULL, bb, d->format, 1, 1, &ti, 1, &len, &sb);
    CFRelease(bb);
    if (st != noErr || !sb) return false;

    vtOutArm(d->out, freeSlots, slotBytes);
    VTDecodeInfoFlags info = 0;
    st = VTDecompressionSessionDecodeFrame(d->session, sb, 0, NULL, &info);
    VTDecompressionSessionWaitForAsynchronousFrames(d->session);
    CFRelease(sb);

    pthread_mutex_lock(&d->out->mu);
    OSStatus cbErr = d->out->err;
    BOOL cbOom = d->out->oom;
    d->out->err = noErr;
    d->out->oom = NO;
    d->out->freeSlots = 0;
    size_t n = d->out->count;
    if (cbErr != noErr || st != noErr) {
        for (size_t i = 0; i < n; ++i) vtFrameRelease(&d->out->frames[i], d->out->budget);
        d->out->count = 0;
        pthread_mutex_unlock(&d->out->mu);
        if (oomOut && cbOom) *oomOut = YES;
        return false;
    }
    for (size_t i = 0; i < n; ++i) dst[i] = d->out->frames[i];
    d->out->count = 0;
    pthread_mutex_unlock(&d->out->mu);
    *outCount = n;
    return true;
}

static bool vtDecFlush(VtDec *d, size_t freeSlots, size_t slotBytes,
                       VtFrame *dst, size_t *outCount, BOOL *oomOut) {
    *outCount = 0;
    if (oomOut) *oomOut = NO;
    if (!d || !d->session) return true;
    vtOutArm(d->out, freeSlots, slotBytes);
    VTDecompressionSessionFinishDelayedFrames(d->session);
    VTDecompressionSessionWaitForAsynchronousFrames(d->session);
    pthread_mutex_lock(&d->out->mu);
    size_t n = d->out->count;
    bool ok = (d->out->err == noErr);
    BOOL cbOom = d->out->oom;
    d->out->err = noErr;
    d->out->oom = NO;
    d->out->freeSlots = 0;
    if (ok) {
        for (size_t i = 0; i < n; ++i) dst[i] = d->out->frames[i];
        *outCount = n;
    } else {
        for (size_t i = 0; i < n; ++i) vtFrameRelease(&d->out->frames[i], d->out->budget);
    }
    d->out->count = 0;
    pthread_mutex_unlock(&d->out->mu);
    if (!ok && oomOut && cbOom) *oomOut = YES;
    return ok;
}

static int alphaPlaneBits(CVPixelBufferRef pb) {
    OSType fmt = CVPixelBufferGetPixelFormatType(pb);
    if (fmt == kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange ||
        fmt == kCVPixelFormatType_420YpCbCr8BiPlanarFullRange) return 8;
    if (fmt == kCVPixelFormatType_420YpCbCr10BiPlanarVideoRange ||
        fmt == kCVPixelFormatType_420YpCbCr10BiPlanarFullRange) return 10;
    return 0;
}

static bool copyBgra(CVPixelBufferRef src, CVPixelBufferRef dst) {
    if (CVPixelBufferGetPixelFormatType(src) != kCVPixelFormatType_32BGRA ||
        CVPixelBufferGetPixelFormatType(dst) != kCVPixelFormatType_32BGRA) return false;
    if (CVPixelBufferLockBaseAddress(src, kCVPixelBufferLock_ReadOnly) != kCVReturnSuccess) return false;
    if (CVPixelBufferLockBaseAddress(dst, 0) != kCVReturnSuccess) {
        CVPixelBufferUnlockBaseAddress(src, kCVPixelBufferLock_ReadOnly);
        return false;
    }
    const uint8_t *sp = CVPixelBufferGetBaseAddress(src);
    uint8_t *dp = CVPixelBufferGetBaseAddress(dst);
    size_t ss = CVPixelBufferGetBytesPerRow(src);
    size_t ds = CVPixelBufferGetBytesPerRow(dst);
    size_t sw = CVPixelBufferGetWidth(src), dw = CVPixelBufferGetWidth(dst);
    size_t sh = CVPixelBufferGetHeight(src), dh = CVPixelBufferGetHeight(dst);
    size_t rowBytes = (sw < dw ? sw : dw) * 4u;
    size_t h = sh < dh ? sh : dh;
    bool ok = sp && dp && ss >= rowBytes && ds >= rowBytes;
    if (ok) {
        for (size_t y = 0; y < h; ++y) memcpy(dp + y * ds, sp + y * ss, rowBytes);
    }
    CVPixelBufferUnlockBaseAddress(dst, 0);
    CVPixelBufferUnlockBaseAddress(src, kCVPixelBufferLock_ReadOnly);
    return ok;
}

// --- VP8 (libvpx) + vImage I420 -> 32BGRA ---

typedef enum { VP8_MAT_709 = 0, VP8_MAT_601 = 1, VP8_MAT_2020 = 2 } Vp8Matrix;

static Vp8Matrix vp8MatrixOf(int32_t code) {
    if (code == 5 || code == 6) return VP8_MAT_601;
    if (code == 9 || code == 10) return VP8_MAT_2020;
    return VP8_MAT_709;
}

static void vp8MatrixCoeffs(Vp8Matrix m, float *kr, float *kb) {
    switch (m) {
        case VP8_MAT_601: *kr = 0.299f; *kb = 0.114f; break;
        case VP8_MAT_2020: *kr = 0.2627f; *kb = 0.0593f; break;
        default: *kr = 0.2126f; *kb = 0.0722f; break;
    }
}

typedef struct {
    vpx_codec_ctx_t color;
    vpx_codec_ctx_t alpha;
    bool colorInit;
    bool alphaInit;
    bool hasAlpha;
    int32_t rangeCode;
    Vp8Matrix matrix;
    bool convValid;
    bool convFull;
    Vp8Matrix convMat;
    float kr, kb;
    vImage_YpCbCrToARGB conv;
} Vp8Dec;

static void vp8DecDestroy(Vp8Dec *d) {
    if (!d) return;
    if (d->colorInit) vpx_codec_destroy(&d->color);
    if (d->alphaInit) vpx_codec_destroy(&d->alpha);
    free(d);
}

static Vp8Dec *vp8DecCreate(bool hasAlpha, int32_t matrixCode, int32_t rangeCode) {
    Vp8Dec *d = calloc(1, sizeof(Vp8Dec));
    if (!d) return NULL;
    vpx_codec_dec_cfg_t cfg = { .threads = WEBM_VP8_THREADS, .w = 0, .h = 0 };
    if (vpx_codec_dec_init(&d->color, vpx_codec_vp8_dx(), &cfg, 0) != VPX_CODEC_OK) {
        free(d);
        return NULL;
    }
    d->colorInit = true;
    d->hasAlpha = hasAlpha;
    if (hasAlpha) {
        if (vpx_codec_dec_init(&d->alpha, vpx_codec_vp8_dx(), &cfg, 0) != VPX_CODEC_OK) {
            vp8DecDestroy(d);
            return NULL;
        }
        d->alphaInit = true;
    }
    d->matrix = vp8MatrixOf(matrixCode);
    d->rangeCode = rangeCode;
    return d;
}

static bool vp8ValidImage(const vpx_image_t *img) {
    if (!img || img->fmt != VPX_IMG_FMT_I420 || img->bit_depth != 8 ||
        img->x_chroma_shift != 1 || img->y_chroma_shift != 1) return false;
    if (img->d_w == 0 || img->d_h == 0 || img->d_w > WEBM_MAX_DIM || img->d_h > WEBM_MAX_DIM) return false;
    size_t w = img->d_w, h = img->d_h;
    size_t cw = (w + 1u) / 2u, ch = (h + 1u) / 2u;
    size_t pw[3] = { w, cw, cw }, ph[3] = { h, ch, ch };
    for (int i = 0; i < 3; ++i) {
        if (!img->planes[i] || img->stride[i] <= 0 || (size_t)img->stride[i] < pw[i]) return false;
        size_t st = (size_t)img->stride[i];
        if (ph[i] > 1 && st > (SIZE_MAX - pw[i]) / (ph[i] - 1u)) return false;
    }
    return true;
}

// Returns 1 with *imgOut, 0 for hidden/empty frame, -1 on error.
// Caller must already have validated and reserved budget for (maxW, maxH).
static int vp8DecodeOne(vpx_codec_ctx_t *ctx, const uint8_t *data, size_t len,
                        uint32_t maxW, uint32_t maxH, const vpx_image_t **imgOut) {
    *imgOut = NULL;
    if (len == 0) return 0;
    if (!data || len > UINT32_MAX || !validDims(maxW, maxH)) return -1;
    uint32_t dims[2] = { 0, 0 };
    int32_t krc = iso_mkv_vp8_dims(data, len, dims, 2);
    if (krc < 0 || (krc == 1 && (dims[0] > maxW || dims[1] > maxH))) return -1;
    if (vpx_codec_decode(ctx, data, (unsigned int)len, NULL, 0) != VPX_CODEC_OK) return -1;
    vpx_codec_iter_t iter = NULL;
    const vpx_image_t *last = NULL;
    const vpx_image_t *cur = NULL;
    while ((cur = vpx_codec_get_frame(ctx, &iter)) != NULL) last = cur;
    if (!last) return 0;
    if (!vp8ValidImage(last) || last->d_w > maxW || last->d_h > maxH) return -1;
    *imgOut = last;
    return 1;
}

static bool vp8EnsureConv(Vp8Dec *d, bool full, Vp8Matrix mat) {
    if (d->convValid && d->convFull == full && d->convMat == mat) return true;
    float kr = 0, kb = 0;
    vp8MatrixCoeffs(mat, &kr, &kb);
    float kg = 1.0f - kr - kb;
    vImage_YpCbCrToARGBMatrix m = {
        .Yp = 1.0f,
        .Cr_R = 2.0f * (1.0f - kr),
        .Cr_G = -2.0f * kr * (1.0f - kr) / kg,
        .Cb_G = -2.0f * kb * (1.0f - kb) / kg,
        .Cb_B = 2.0f * (1.0f - kb),
    };
    vImage_YpCbCrPixelRange r = full
        ? (vImage_YpCbCrPixelRange){ 0, 128, 255, 255, 255, 0, 255, 0 }
        : (vImage_YpCbCrPixelRange){ 16, 128, 235, 240, 255, 0, 255, 0 };
    if (vImageConvert_YpCbCrToARGB_GenerateConversion(
            &m, &r, &d->conv, kvImage420Yp8_Cb8_Cr8, kvImageARGB8888, kvImageNoFlags) != kvImageNoError) {
        return false;
    }
    d->convValid = true;
    d->convFull = full;
    d->convMat = mat;
    d->kr = kr;
    d->kb = kb;
    return true;
}

static uint8_t clampU8(float v) {
    float r = roundf(v);
    if (r <= 0.0f) return 0;
    if (r >= 255.0f) return 255;
    return (uint8_t)r;
}

static void vp8WriteOddPixel(const vpx_image_t *img, const Vp8Dec *d, size_t x, size_t y, uint8_t *dst) {
    float luma = (float)img->planes[0][y * (size_t)img->stride[0] + x];
    float cb = (float)img->planes[1][(y / 2u) * (size_t)img->stride[1] + (x / 2u)];
    float cr = (float)img->planes[2][(y / 2u) * (size_t)img->stride[2] + (x / 2u)];
    float ys = d->convFull ? 1.0f : (255.0f / 219.0f);
    float cs = d->convFull ? 1.0f : (255.0f / 224.0f);
    float yb = d->convFull ? 0.0f : 16.0f;
    float yy = (luma - yb) * ys;
    cb = (cb - 128.0f) * cs;
    cr = (cr - 128.0f) * cs;
    float kg = 1.0f - d->kr - d->kb;
    float r = yy + 2.0f * (1.0f - d->kr) * cr;
    float b = yy + 2.0f * (1.0f - d->kb) * cb;
    float g = yy - 2.0f * d->kr * (1.0f - d->kr) / kg * cr - 2.0f * d->kb * (1.0f - d->kb) / kg * cb;
    dst[0] = clampU8(b);
    dst[1] = clampU8(g);
    dst[2] = clampU8(r);
    dst[3] = 255;
}

static bool vp8WriteBgra(Vp8Dec *d, const vpx_image_t *img, const vpx_image_t *alpha,
                         CVPixelBufferRef target) {
    bool full = (d->rangeCode == 1) ? false : (d->rangeCode == 2 ? true : (img->range == VPX_CR_FULL_RANGE));
    if (!vp8EnsureConv(d, full, d->matrix)) return false;
    if (CVPixelBufferGetPixelFormatType(target) != kCVPixelFormatType_32BGRA) return false;
    if (CVPixelBufferLockBaseAddress(target, 0) != kCVReturnSuccess) return false;
    uint8_t *base = CVPixelBufferGetBaseAddress(target);
    size_t stride = CVPixelBufferGetBytesPerRow(target);
    size_t w = img->d_w < CVPixelBufferGetWidth(target) ? img->d_w : CVPixelBufferGetWidth(target);
    size_t h = img->d_h < CVPixelBufferGetHeight(target) ? img->d_h : CVPixelBufferGetHeight(target);
    bool ok = base && stride >= w * 4u;
    if (ok) {
        size_t ew = w & ~(size_t)1u;
        size_t eh = h & ~(size_t)1u;
        if (ew > 0 && eh > 0) {
            vImage_Buffer yb = { img->planes[0], eh, ew, (size_t)img->stride[0] };
            vImage_Buffer ub = { img->planes[1], eh / 2u, ew / 2u, (size_t)img->stride[1] };
            vImage_Buffer vb = { img->planes[2], eh / 2u, ew / 2u, (size_t)img->stride[2] };
            vImage_Buffer db = { base, eh, ew, stride };
            const uint8_t permute[4] = { 3, 2, 1, 0 }; // ARGB -> BGRA
            if (vImageConvert_420Yp8_Cb8_Cr8ToARGB8888(
                    &yb, &ub, &vb, &db, &d->conv, permute, 255, kvImageNoFlags) != kvImageNoError) {
                ok = false;
            }
        }
        if (ok && w > ew) {
            for (size_t y = 0; y < eh; ++y) {
                vp8WriteOddPixel(img, d, w - 1u, y, base + y * stride + (w - 1u) * 4u);
            }
        }
        if (ok && h > eh) {
            for (size_t x = 0; x < w; ++x) {
                vp8WriteOddPixel(img, d, x, h - 1u, base + (h - 1u) * stride + x * 4u);
            }
        }
        if (ok && alpha) {
            size_t aw = w < alpha->d_w ? w : alpha->d_w;
            size_t ah = h < alpha->d_h ? h : alpha->d_h;
            if (aw > 0 && ah > 0) {
                vImage_Buffer ab = { alpha->planes[0], ah, aw, (size_t)alpha->stride[0] };
                vImage_Buffer db = { base, ah, aw, stride };
                if (vImageOverwriteChannels_ARGB8888(&ab, &db, &db, 0x1, kvImageNoFlags) != kvImageNoError) {
                    ok = false;
                }
            }
        }
    }
    CVPixelBufferUnlockBaseAddress(target, 0);
    return ok;
}

// --- IsoMkvVideoSource ---

typedef struct {
    int64_t timeNs;
    CVPixelBufferRef pb;
} PendingFrame;

@interface IsoMkvVideoSource : NSObject <IsoSampleSource> {
@public
    int fd;
    off_t fileSize;
    uint32_t cancelId;
    uint64_t demux;
    uint64_t track;
    int64_t defaultDurNs;
    uint32_t codec;
    uint32_t width, height;
    BOOL hasAlpha;
    BOOL pendingIsYuv;
    ColorTags tags;
    VtDec *color;
    VtDec *alpha;
    Vp8Dec *vp8;
    VTPixelTransferSessionRef xfer;
    CVPixelBufferPoolRef pool;
    uint32_t poolW, poolH;
    CMVideoFormatDescriptionRef outFmt;
    PendingFrame pending[WEBM_MAX_PENDING];
    size_t pendingCount;
    size_t reorder;
    BOOL ended;
    BOOL flushed;
    _Atomic int didFail;
    _Atomic int didOom;
    uint8_t *dataBuf;
    size_t dataCap;
    uint8_t *alphaBuf;
    size_t alphaCap;
    uint8_t nalLenSize;
    ByteBuf savedSps;
    // Video memory reservation owned by this source until dealloc (after all
    // decoders, pools, and pending/ring/next surfaces are released).
    pthread_mutex_t memMu;
    IsoVideoBudget budget;
    size_t reservedBytes;
    size_t baseImageBytes;
    size_t extraImageBytes;
    size_t extraPendingBytes;
    uint32_t colorW, colorH, colorBits, colorChroma;
    uint32_t alphaW, alphaH, alphaBits;
    unsigned ringSlots;
}
@end

static uint8_t *ensureBuf(uint8_t **buf, size_t *cap, size_t need) {
    if (need == 0) return NULL;
    if (*cap >= need && !(*cap > 4u * 1024u * 1024u && need < 1024u * 1024u)) return *buf;
    free(*buf);
    *buf = malloc(need);
    *cap = *buf ? need : 0;
    return *buf;
}

@implementation IsoMkvVideoSource
- (instancetype)init {
    self = [super init];
    if (self) {
        fd = -1;
        colorBits = 8u;
        colorChroma = 1u;
        alphaBits = 8u;
        pthread_mutex_init(&memMu, NULL);
    }
    return self;
}

- (void)dealloc {
    for (size_t i = 0; i < pendingCount; ++i) {
        if (pending[i].pb) CVPixelBufferRelease(pending[i].pb);
    }
    if (outFmt) CFRelease(outFmt);
    if (xfer) {
        VTPixelTransferSessionInvalidate(xfer);
        CFRelease(xfer);
    }
    if (pool) {
        CVPixelBufferPoolFlush(pool, kCVPixelBufferPoolFlushExcessBuffers);
        CVPixelBufferPoolRelease(pool);
    }
    @autoreleasepool {
        vtDecDestroy(color);
        vtDecDestroy(alpha);
    }
    vp8DecDestroy(vp8);
    if (demux) iso_mkv_close(demux);
    if (fd >= 0) close(fd);
    cancelFree(cancelId);
    free(dataBuf);
    free(alphaBuf);
    free(savedSps.data);
    if (reservedBytes > 0 && budget.release) {
        budget.release(reservedBytes);
        reservedBytes = 0;
    }
    pthread_mutex_destroy(&memMu);
}

- (BOOL)failed {
    return atomic_load_explicit(&didFail, memory_order_acquire) != 0;
}

- (BOOL)oom {
    return atomic_load_explicit(&didOom, memory_order_acquire) != 0;
}

- (void)cancel {
    cancelTrip(cancelId);
}

- (BOOL)ensureBudgetColorW:(uint32_t)cw colorH:(uint32_t)ch colorBits:(uint32_t)cb
               colorChroma:(uint32_t)cc
                    alphaW:(uint32_t)aw alphaH:(uint32_t)ah alphaBits:(uint32_t)ab
                 ringSlots:(unsigned)rs markOom:(BOOL)markOom {
    pthread_mutex_lock(&memMu);
    uint32_t ncw = cw > colorW ? cw : colorW;
    uint32_t nch = ch > colorH ? ch : colorH;
    uint32_t ncb = cb > colorBits ? cb : colorBits;
    uint32_t ncc = cc > colorChroma ? cc : colorChroma;
    uint32_t naw = aw > alphaW ? aw : alphaW;
    uint32_t nah = ah > alphaH ? ah : alphaH;
    uint32_t nab = ab > alphaBits ? ab : alphaBits;
    unsigned nrs = rs > ringSlots ? rs : ringSlots;
    size_t baseNeed = 0, extraImg = 0;
    if (!calcVideoSourceBytes(codec, hasAlpha != NO, ncw, nch, ncb, ncc, naw, nah, nab,
                              reorder, nrs, baseImageBytes, &baseNeed, &extraImg) ||
        extraPendingBytes > SIZE_MAX - baseNeed) {
        pthread_mutex_unlock(&memMu);
        if (markOom) atomic_store_explicit(&didOom, 1, memory_order_release);
        return NO;
    }
    size_t need = baseNeed + extraPendingBytes;
    if (need > reservedBytes) {
        size_t delta = need - reservedBytes;
        if (budget.reserve && !budget.reserve(delta)) {
            pthread_mutex_unlock(&memMu);
            if (markOom) atomic_store_explicit(&didOom, 1, memory_order_release);
            return NO;
        }
        reservedBytes += delta;
    }
    colorW = ncw; colorH = nch; colorBits = ncb; colorChroma = ncc;
    alphaW = naw; alphaH = nah; alphaBits = nab;
    ringSlots = nrs;
    if (extraImg > extraImageBytes) extraImageBytes = extraImg;
    pthread_mutex_unlock(&memMu);
    return YES;
}

- (size_t)pendingSlotBytesLocked {
    uint64_t b = pendingIsYuv ? yuv420FrameBytes(colorW, colorH, colorBits)
                              : bgraFrameBytes(colorW, colorH);
    return b > (uint64_t)SIZE_MAX ? SIZE_MAX : (size_t)b;
}

- (void)vtColorAllowanceFree:(size_t *)freeOut slotBytes:(size_t *)slotOut {
    size_t included = reorder + 1u;
    *freeOut = pendingCount < included ? (included - pendingCount) : 0u;
    pthread_mutex_lock(&memMu);
    *slotOut = [self pendingSlotBytesLocked];
    pthread_mutex_unlock(&memMu);
}

// Reserves surplus pending slots beyond `reorder + 1`, adopting any bytes
// already reserved inside onVtDecoded (`*precharged`) without double-charging.
- (BOOL)reserveExtraPendingForCount:(size_t)newCount precharged:(size_t *)precharged {
    size_t included = reorder + 1u;
    if (newCount <= included) return YES;
    size_t have = precharged ? *precharged : 0u;
    pthread_mutex_lock(&memMu);
    size_t slot = [self pendingSlotBytesLocked];
    size_t extraCnt = newCount - included;
    if (slot > 0 && extraCnt > SIZE_MAX / slot) {
        pthread_mutex_unlock(&memMu);
        atomic_store_explicit(&didOom, 1, memory_order_release);
        return NO;
    }
    size_t want = extraCnt * slot;
    if (want > extraPendingBytes) {
        size_t delta = want - extraPendingBytes;
        size_t take = have < delta ? have : delta;
        size_t needMore = delta - take;
        if (delta > SIZE_MAX - reservedBytes ||
            (needMore > 0 && budget.reserve && !budget.reserve(needMore))) {
            pthread_mutex_unlock(&memMu);
            atomic_store_explicit(&didOom, 1, memory_order_release);
            return NO;
        }
        if (precharged) *precharged -= take;
        reservedBytes += delta;
        extraPendingBytes = want;
    }
    pthread_mutex_unlock(&memMu);
    return YES;
}

- (void)releaseExtraPendingForCount:(size_t)newCount {
    pthread_mutex_lock(&memMu);
    if (extraPendingBytes > 0) {
        size_t included = reorder + 1u;
        size_t want = 0;
        if (newCount > included) {
            size_t slot = [self pendingSlotBytesLocked];
            size_t extraCnt = newCount - included;
            want = (slot > 0 && extraCnt > SIZE_MAX / slot) ? extraPendingBytes : extraCnt * slot;
        }
        if (want < extraPendingBytes) {
            size_t drop = extraPendingBytes - want;
            if (drop > reservedBytes) drop = reservedBytes;
            extraPendingBytes -= drop;
            reservedBytes -= drop;
            if (drop > 0 && budget.release) budget.release(drop);
        }
    }
    pthread_mutex_unlock(&memMu);
}

- (BOOL)pushFrame:(CVPixelBufferRef)pb timeNs:(int64_t)timeNs precharged:(size_t *)precharged {
    if (!pb || pendingCount >= WEBM_MAX_PENDING) return NO;
    size_t w = CVPixelBufferGetWidth(pb), h = CVPixelBufferGetHeight(pb);
    if (w == 0 || h == 0 || w > colorW || h > colorH) return NO;
    OSType fmt = CVPixelBufferGetPixelFormatType(pb);
    if (pendingIsYuv) {
        int pbBits = alphaPlaneBits(pb);
        if (pbBits == 0 || (pbBits > 8 && colorBits <= 8u)) return NO;
    } else if (fmt != kCVPixelFormatType_32BGRA) {
        return NO;
    }
    if (![self reserveExtraPendingForCount:pendingCount + 1u precharged:precharged]) return NO;
    if (tags.matrix) CVBufferSetAttachment(pb, kCVImageBufferYCbCrMatrixKey, tags.matrix, kCVAttachmentMode_ShouldPropagate);
    if (tags.primaries) CVBufferSetAttachment(pb, kCVImageBufferColorPrimariesKey, tags.primaries, kCVAttachmentMode_ShouldPropagate);
    if (tags.transfer) CVBufferSetAttachment(pb, kCVImageBufferTransferFunctionKey, tags.transfer, kCVAttachmentMode_ShouldPropagate);
    pending[pendingCount++] = (PendingFrame){ timeNs, CVPixelBufferRetain(pb) };
    return YES;
}

- (CVPixelBufferRef)toBgra:(CVPixelBufferRef)pb {
    if (CVPixelBufferGetPixelFormatType(pb) == kCVPixelFormatType_32BGRA) {
        return CVPixelBufferRetain(pb);
    }
    uint32_t w = (uint32_t)CVPixelBufferGetWidth(pb);
    uint32_t h = (uint32_t)CVPixelBufferGetHeight(pb);
    if (w == 0 || h == 0 || w > colorW || h > colorH) return NULL;
    if (!xfer) {
        if (VTPixelTransferSessionCreate(NULL, &xfer) != noErr || !xfer) return NULL;
    }
    CVPixelBufferRef dst = allocBgraFromPool(&pool, &poolW, &poolH, w, h);
    if (!dst) return NULL;
    if (VTPixelTransferSessionTransferImage(xfer, pb, dst) != noErr) {
        CVPixelBufferRelease(dst);
        return NULL;
    }
    if (tags.matrix) CVBufferSetAttachment(dst, kCVImageBufferYCbCrMatrixKey, tags.matrix, kCVAttachmentMode_ShouldPropagate);
    if (tags.primaries) CVBufferSetAttachment(dst, kCVImageBufferColorPrimariesKey, tags.primaries, kCVAttachmentMode_ShouldPropagate);
    if (tags.transfer) CVBufferSetAttachment(dst, kCVImageBufferTransferFunctionKey, tags.transfer, kCVAttachmentMode_ShouldPropagate);
    return dst;
}

- (CVPixelBufferRef)decodeVp9Alpha:(const uint8_t *)data len:(size_t)len timeNs:(int64_t)timeNs ok:(BOOL *)ok {
    *ok = YES;
    if (!data || len == 0) return NULL;
    uint32_t adims[3] = { 0, 0, 0 };
    int32_t drc = iso_mkv_vp9_dims(data, len, adims, 3);
    if (drc < 0) { *ok = NO; return NULL; }
    if (drc == 1) {
        if (!validDims(adims[0], adims[1]) || adims[0] > colorW || adims[1] > colorH) {
            *ok = NO;
            return NULL;
        }
        if (![self ensureBudgetColorW:colorW colorH:colorH colorBits:colorBits colorChroma:colorChroma
                              alphaW:adims[0] alphaH:adims[1] alphaBits:adims[2]
                           ringSlots:ringSlots markOom:YES]) {
            *ok = NO;
            return NULL;
        }
    }
    if (!alpha) {
        MkvVp9Info info;
        if (!iso_mkv_vp9_info(data, len, -1, -1, -1, -1, &info)) return NULL;
        if (!validDims(info.width, info.height) || info.width > colorW || info.height > colorH) {
            *ok = NO;
            return NULL;
        }
        if (![self ensureBudgetColorW:colorW colorH:colorH colorBits:colorBits colorChroma:colorChroma
                              alphaW:info.width alphaH:info.height alphaBits:info.bit_depth
                           ringSlots:ringSlots markOom:YES]) {
            *ok = NO;
            return NULL;
        }
        OSType fmt;
        if (info.bit_depth > 8) {
            fmt = info.full_range ? kCVPixelFormatType_420YpCbCr10BiPlanarFullRange
                                  : kCVPixelFormatType_420YpCbCr10BiPlanarVideoRange;
        } else {
            fmt = info.full_range ? kCVPixelFormatType_420YpCbCr8BiPlanarFullRange
                                  : kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange;
        }
        ColorTags none = { NULL, NULL, NULL };
        alpha = vtDecCreate(kCMVideoCodecType_VP9, info.width, info.height,
                            @"vpcC", info.vpcc, sizeof info.vpcc, none, info.full_range ? 1 : 0, fmt, budget);
        if (!alpha) { *ok = NO; return NULL; }
    }
    uint64_t aSlot64 = yuv420FrameBytes(alphaW ? alphaW : colorW, alphaH ? alphaH : colorH, alphaBits);
    size_t aSlot = aSlot64 > (uint64_t)SIZE_MAX ? SIZE_MAX : (size_t)aSlot64;
    VtFrame out[WEBM_MAX_VT_OUT];
    size_t n = 0;
    BOOL aOom = NO;
    if (!vtDecDecode(alpha, data, len, timeNs, 1u, aSlot, out, &n, &aOom)) {
        if (aOom) atomic_store_explicit(&didOom, 1, memory_order_release);
        *ok = NO;
        return NULL;
    }
    CVPixelBufferRef last = NULL;
    for (size_t i = 0; i < n; ++i) {
        if (i + 1u == n) {
            // Earlier alpha frames are already released, so `last` now sits in
            // the single pre-reserved alpha output slot; drop any surplus charge.
            last = out[i].pb;
            out[i].pb = NULL;
            vtFrameRelease(&out[i], budget);
        } else {
            vtFrameRelease(&out[i], budget);
        }
    }
    return last;
}

- (CVPixelBufferRef)combineColor:(CVPixelBufferRef)cPb modifiable:(BOOL)modifiable alpha:(CVPixelBufferRef)aPb {
    uint32_t w = (uint32_t)CVPixelBufferGetWidth(cPb);
    uint32_t h = (uint32_t)CVPixelBufferGetHeight(cPb);
    CVPixelBufferRef target = NULL;
    if (modifiable && CVPixelBufferGetPixelFormatType(cPb) == kCVPixelFormatType_32BGRA &&
        CVPixelBufferGetIOSurface(cPb) != NULL) {
        target = CVPixelBufferRetain(cPb);
    } else {
        target = allocBgraFromPool(&pool, &poolW, &poolH, w, h);
        if (!target) return NULL;
        if (!copyBgra(cPb, target)) { CVPixelBufferRelease(target); return NULL; }
    }
    if (CVPixelBufferLockBaseAddress(target, 0) != kCVReturnSuccess) {
        CVPixelBufferRelease(target);
        return NULL;
    }
    uint8_t *base = CVPixelBufferGetBaseAddress(target);
    size_t stride = CVPixelBufferGetBytesPerRow(target);
    bool ok = CVPixelBufferGetPixelFormatType(target) == kCVPixelFormatType_32BGRA && base && stride >= (size_t)w * 4u;
    int bits = (ok && aPb) ? alphaPlaneBits(aPb) : 0;
    if (ok && bits > 0) {
        if (CVPixelBufferLockBaseAddress(aPb, kCVPixelBufferLock_ReadOnly) != kCVReturnSuccess) {
            ok = false;
        } else {
            const uint8_t *plane = CVPixelBufferGetBaseAddressOfPlane(aPb, 0);
            size_t pstride = CVPixelBufferGetBytesPerRowOfPlane(aPb, 0);
            size_t aw = CVPixelBufferGetWidthOfPlane(aPb, 0);
            size_t ah = CVPixelBufferGetHeightOfPlane(aPb, 0);
            if (aw > w) aw = w;
            if (ah > h) ah = h;
            size_t need = (bits == 10) ? aw * 2u : aw;
            if (!plane || pstride < need) {
                ok = false;
            } else if (bits == 8 && aw > 0 && ah > 0) {
                vImage_Buffer ab = { (void *)plane, ah, aw, pstride };
                vImage_Buffer db = { base, ah, aw, stride };
                if (vImageOverwriteChannels_ARGB8888(&ab, &db, &db, 0x1, kvImageNoFlags) != kvImageNoError) {
                    ok = false;
                }
            } else if (bits == 10) {
                for (size_t y = 0; y < ah; ++y) {
                    uint8_t *row = base + y * stride;
                    const uint8_t *src = plane + y * pstride;
                    for (size_t x = 0; x < aw; ++x) row[x * 4u + 3u] = src[x * 2u + 1u];
                }
            }
            if (ok) {
                for (size_t y = 0; y < ah; ++y) {
                    uint8_t *row = base + y * stride;
                    for (size_t x = aw; x < w; ++x) row[x * 4u + 3u] = 255;
                }
                for (size_t y = ah; y < h; ++y) {
                    uint8_t *row = base + y * stride;
                    for (size_t x = 0; x < w; ++x) row[x * 4u + 3u] = 255;
                }
            }
            CVPixelBufferUnlockBaseAddress(aPb, kCVPixelBufferLock_ReadOnly);
        }
    } else if (ok) {
        for (size_t y = 0; y < h; ++y) {
            uint8_t *row = base + y * stride;
            for (size_t x = 0; x < w; ++x) row[x * 4u + 3u] = 255;
        }
    }
    CVPixelBufferUnlockBaseAddress(target, 0);
    if (!ok) { CVPixelBufferRelease(target); return NULL; }
    return target;
}

- (BOOL)decodePacket:(const uint8_t *)data len:(size_t)len
               alpha:(const uint8_t *)aData alphaLen:(size_t)aLen
              timeNs:(int64_t)timeNs {
    if (!data || len == 0) return NO;
    if (vp8) {
        // Check and reserve every VP8 color and alpha keyframe against the
        // global video budget before libvpx allocates reference buffers.
        uint32_t cdims[2] = { 0, 0 };
        int32_t crc = iso_mkv_vp8_dims(data, len, cdims, 2);
        if (crc < 0) return NO;
        if (crc == 1) {
            if (!validDims(cdims[0], cdims[1])) return NO;
            if (![self ensureBudgetColorW:cdims[0] colorH:cdims[1] colorBits:8u colorChroma:1u
                                  alphaW:alphaW alphaH:alphaH alphaBits:8u
                               ringSlots:ringSlots markOom:YES]) return NO;
        }
        if (vp8->hasAlpha && aData && aLen > 0) {
            uint32_t adims[2] = { 0, 0 };
            int32_t arc = iso_mkv_vp8_dims(aData, aLen, adims, 2);
            if (arc < 0) return NO;
            if (arc == 1) {
                if (!validDims(adims[0], adims[1]) || adims[0] > colorW || adims[1] > colorH) {
                    return NO;
                }
                if (![self ensureBudgetColorW:colorW colorH:colorH colorBits:8u colorChroma:1u
                                      alphaW:adims[0] alphaH:adims[1] alphaBits:8u
                                   ringSlots:ringSlots markOom:YES]) return NO;
            }
        }
        const vpx_image_t *img = NULL;
        int cr = vp8DecodeOne(&vp8->color, data, len, colorW, colorH, &img);
        if (cr < 0) return NO;
        const vpx_image_t *aImg = NULL;
        if (vp8->hasAlpha && aData && aLen > 0) {
            uint32_t amw = alphaW ? alphaW : colorW;
            uint32_t amh = alphaH ? alphaH : colorH;
            if (vp8DecodeOne(&vp8->alpha, aData, aLen, amw, amh, &aImg) < 0) return NO;
        }
        if (!img) return YES;
        CVPixelBufferRef pb = allocBgraFromPool(&pool, &poolW, &poolH, img->d_w, img->d_h);
        if (!pb) return NO;
        BOOL ok = vp8WriteBgra(vp8, img, aImg, pb) && [self pushFrame:pb timeNs:timeNs precharged:NULL];
        CVPixelBufferRelease(pb);
        return ok;
    }

    // Validate and reserve any explicitly signalled bitstream size/depth change
    // before handing the packet to VideoToolbox.
    if (codec == MKV_VCODEC_VP9) {
        uint32_t dims[3] = { 0, 0, 0 };
        int32_t drc = iso_mkv_vp9_dims(data, len, dims, 3);
        if (drc < 0) return NO;
        if (drc == 1) {
            if (!validDims(dims[0], dims[1])) return NO;
            if (![self ensureBudgetColorW:dims[0] colorH:dims[1] colorBits:dims[2] colorChroma:colorChroma
                                  alphaW:alphaW alphaH:alphaH alphaBits:alphaBits
                               ringSlots:ringSlots markOom:YES]) return NO;
        }
    } else if (codec == MKV_VCODEC_AV1) {
        uint32_t dims[2] = { 0, 0 };
        int32_t drc = iso_mkv_av1_dims(data, len, dims, 2);
        if (drc < 0) return NO;
        if (drc == 1) {
            if (!validDims(dims[0], dims[1])) return NO;
            if (![self ensureBudgetColorW:dims[0] colorH:dims[1] colorBits:colorBits colorChroma:colorChroma
                                  alphaW:0 alphaH:0 alphaBits:8u
                               ringSlots:ringSlots markOom:YES]) return NO;
        }
    } else if (codec == MKV_VCODEC_H264 || codec == MKV_VCODEC_HEVC) {
        SpsSummary ib;
        if (!scanInbandSps(codec, nalLenSize, data, len, &savedSps, &ib)) return NO;
        if (ib.codedW > 0 || ib.codedH > 0) {
            if (!validDims(ib.codedW, ib.codedH)) return NO;
            if (![self ensureBudgetColorW:ib.codedW colorH:ib.codedH
                               colorBits:ib.bits colorChroma:ib.chroma
                                  alphaW:0 alphaH:0 alphaBits:8u
                               ringSlots:ringSlots markOom:YES]) return NO;
        }
    }

    size_t freeSlots = 0, slotBytes = 0;
    [self vtColorAllowanceFree:&freeSlots slotBytes:&slotBytes];
    VtFrame out[WEBM_MAX_VT_OUT];
    size_t n = 0;
    BOOL cOom = NO;
    if (!vtDecDecode(color, data, len, timeNs, freeSlots, slotBytes, out, &n, &cOom)) {
        if (cOom) atomic_store_explicit(&didOom, 1, memory_order_release);
        return NO;
    }
    CVPixelBufferRef aPb = NULL;
    if (hasAlpha && aData && aLen > 0) {
        BOOL aok = YES;
        aPb = [self decodeVp9Alpha:aData len:aLen timeNs:timeNs ok:&aok];
        if (!aok) {
            for (size_t i = 0; i < n; ++i) vtFrameRelease(&out[i], budget);
            return NO;
        }
    }
    BOOL ok = YES;
    for (size_t i = 0; i < n; ++i) {
        if (!out[i].pb) { vtFrameRelease(&out[i], budget); continue; }
        if (ok) {
            size_t ow = CVPixelBufferGetWidth(out[i].pb);
            size_t oh = CVPixelBufferGetHeight(out[i].pb);
            int64_t pts = out[i].hasPts ? out[i].ptsNs : timeNs;
            if (ow == 0 || oh == 0 || ow > colorW || oh > colorH) {
                ok = NO;
            } else if (hasAlpha) {
                CVPixelBufferRef merged = [self combineColor:out[i].pb modifiable:out[i].modifiable alpha:aPb];
                if (!merged || ![self pushFrame:merged timeNs:pts precharged:&out[i].chargedBytes]) ok = NO;
                if (merged) CVPixelBufferRelease(merged);
            } else if (![self pushFrame:out[i].pb timeNs:pts precharged:&out[i].chargedBytes]) {
                ok = NO;
            }
        }
        vtFrameRelease(&out[i], budget);
    }
    if (aPb) CVPixelBufferRelease(aPb);
    return ok;
}

- (BOOL)readAndDecode:(const MkvPacket *)pkt {
    if (pkt->data_len == 0 || pkt->data_len > WEBM_MAX_PACKET_BYTES) return NO;
    uint8_t *dp = ensureBuf(&dataBuf, &dataCap, (size_t)pkt->data_len);
    if (!dp || !readFileRange(fd, fileSize, cancelId, pkt->data_off, pkt->data_len, dp)) return NO;
    const uint8_t *ap = NULL;
    size_t alen = 0;
    if ((hasAlpha || (vp8 && vp8->hasAlpha)) && pkt->has_alpha && pkt->alpha_len > 0) {
        if (pkt->alpha_len > WEBM_MAX_PACKET_BYTES) return NO;
        uint8_t *ab = ensureBuf(&alphaBuf, &alphaCap, (size_t)pkt->alpha_len);
        if (!ab || !readFileRange(fd, fileSize, cancelId, pkt->alpha_off, pkt->alpha_len, ab)) return NO;
        ap = ab;
        alen = (size_t)pkt->alpha_len;
    }
    return [self decodePacket:dp len:(size_t)pkt->data_len alpha:ap alphaLen:alen timeNs:pkt->time_ns];
}

- (CMSampleBufferRef)wrapFrame:(CVPixelBufferRef)pb timeNs:(int64_t)timeNs {
    if (!outFmt || !CMVideoFormatDescriptionMatchesImageBuffer(outFmt, pb)) {
        if (outFmt) { CFRelease(outFmt); outFmt = NULL; }
        if (CMVideoFormatDescriptionCreateForImageBuffer(NULL, pb, &outFmt) != noErr || !outFmt) {
            return NULL;
        }
    }
    int64_t pts = timeNs > 0 ? timeNs : 0;
    CMSampleTimingInfo ti = {
        .duration = defaultDurNs > 0 ? CMTimeMake(defaultDurNs, 1000000000) : kCMTimeInvalid,
        .presentationTimeStamp = CMTimeMake(pts, 1000000000),
        .decodeTimeStamp = kCMTimeInvalid,
    };
    CMSampleBufferRef sb = NULL;
    if (CMSampleBufferCreateReadyWithImageBuffer(NULL, pb, outFmt, &ti, &sb) != noErr) return NULL;
    return sb;
}

- (CMSampleBufferRef)copyNextSampleBuffer {
    unsigned hidden = 0;
    for (;;) {
        if (cancelActive(cancelId) || [self failed]) return NULL;
        if (pendingCount > reorder || (ended && pendingCount > 0)) {
            size_t best = 0;
            for (size_t i = 1; i < pendingCount; ++i) {
                if (pending[i].timeNs < pending[best].timeNs) best = i;
            }
            PendingFrame pf = pending[best];
            for (size_t i = best + 1u; i < pendingCount; ++i) pending[i - 1u] = pending[i];
            pendingCount--;
            CVPixelBufferRef bgra = [self toBgra:pf.pb];
            CVPixelBufferRelease(pf.pb);
            [self releaseExtraPendingForCount:pendingCount];
            CMSampleBufferRef sb = bgra ? [self wrapFrame:bgra timeNs:pf.timeNs] : NULL;
            if (bgra) CVPixelBufferRelease(bgra);
            if (!sb) atomic_store_explicit(&didFail, 1, memory_order_release);
            return sb;
        }
        if (ended) return NULL;
        if (hidden >= WEBM_MAX_HIDDEN_FRAMES) {
            atomic_store_explicit(&didFail, 1, memory_order_release);
            return NULL;
        }
        MkvPacket pkt;
        int32_t rc = iso_mkv_next_packet(demux, fd, cancelId, track, &pkt);
        if (rc < 0) {
            if (!cancelActive(cancelId)) atomic_store_explicit(&didFail, 1, memory_order_release);
            return NULL;
        }
        if (rc == 0) {
            ended = YES;
            if (color && !flushed && !hasAlpha) {
                flushed = YES;
                size_t freeSlots = 0, slotBytes = 0;
                [self vtColorAllowanceFree:&freeSlots slotBytes:&slotBytes];
                VtFrame out[WEBM_MAX_VT_OUT];
                size_t n = 0;
                BOOL fOom = NO;
                bool fok = vtDecFlush(color, freeSlots, slotBytes, out, &n, &fOom);
                if (fOom) atomic_store_explicit(&didOom, 1, memory_order_release);
                for (size_t i = 0; i < n; ++i) {
                    if (out[i].pb && fok &&
                        ![self pushFrame:out[i].pb timeNs:out[i].ptsNs precharged:&out[i].chargedBytes]) {
                        fok = false;
                    }
                    vtFrameRelease(&out[i], budget);
                }
                if (!fok) {
                    atomic_store_explicit(&didFail, 1, memory_order_release);
                    return NULL;
                }
            }
            continue;
        }
        size_t before = pendingCount;
        if (![self readAndDecode:&pkt]) {
            if (!cancelActive(cancelId)) atomic_store_explicit(&didFail, 1, memory_order_release);
            return NULL;
        }
        if (pendingCount == before) hidden++;
        else hidden = 0;
    }
}
@end

static IsoMkvVideoSource *openVideoSource(int srcFd, off_t fileSize, uint64_t demux,
                                          const MkvMeta *meta, size_t heldImageBytes,
                                          IsoVideoBudget budget, volatile int *extCancel,
                                          bool *tookDemux, BOOL *oomOut) {
    *tookDemux = false;
    if (oomOut) *oomOut = NO;
    if (!meta->has_video || meta->video_encoded || meta->video_codec == MKV_VCODEC_NONE) return nil;
    if (!validDims(meta->video_width, meta->video_height)) return nil;

    uint32_t cid = cancelAlloc(extCancel);
    if (cid == 0) return nil;
    int dupFd = fcntl(srcFd, F_DUPFD_CLOEXEC, 0);
    if (dupFd < 0) { cancelFree(cid); return nil; }

    IsoMkvVideoSource *s = [IsoMkvVideoSource new];
    s->fd = dupFd;
    s->fileSize = fileSize;
    s->cancelId = cid;
    s->demux = demux;
    *tookDemux = true;
    s->track = meta->video_track;
    s->codec = meta->video_codec;
    s->width = meta->video_width;
    s->height = meta->video_height;
    s->budget = budget;
    s->baseImageBytes = heldImageBytes;
    s->defaultDurNs = (meta->video_default_dur_ns > 0 && meta->video_default_dur_ns <= 10000000000ULL)
        ? (int64_t)meta->video_default_dur_ns : 0;

    MkvPacket first;
    if (iso_mkv_next_packet(s->demux, s->fd, s->cancelId, s->track, &first) != 1) return nil;
    if (first.data_len == 0 || first.data_len > WEBM_MAX_PACKET_BYTES) return nil;
    uint8_t *dp = ensureBuf(&s->dataBuf, &s->dataCap, (size_t)first.data_len);
    if (!dp || !readFileRange(s->fd, fileSize, s->cancelId, first.data_off, first.data_len, dp)) return nil;

    uint8_t *vpriv = NULL;
    size_t vprivLen = meta->video_priv_len;
    if (vprivLen > 0) {
        vpriv = malloc(vprivLen);
        if (!vpriv || iso_mkv_copy_blob(s->demux, 0, vpriv, vprivLen) != vprivLen) {
            free(vpriv);
            return nil;
        }
    }

    // Inspect actual bitstream dimensions and bit depth BEFORE reserving memory
    // or creating any decoder instance so a tiny container header cannot bypass
    // the global video budget.
    uint32_t streamW = meta->video_width, streamH = meta->video_height;
    uint32_t chargeW = meta->video_width, chargeH = meta->video_height;
    uint32_t bits = meta->video_bits > 8u ? meta->video_bits : 8u;
    uint32_t chroma = 1u;
    MkvVp9Info vp9Info;
    memset(&vp9Info, 0, sizeof vp9Info);
    BOOL hdrOk = NO;

    switch (meta->video_codec) {
        case MKV_VCODEC_VP8: {
            uint32_t dims[2] = { 0, 0 };
            int32_t rc = iso_mkv_vp8_dims(dp, (size_t)first.data_len, dims, 2);
            if (rc == 1 && validDims(dims[0], dims[1])) {
                streamW = dims[0]; streamH = dims[1];
                if (dims[0] > chargeW) chargeW = dims[0];
                if (dims[1] > chargeH) chargeH = dims[1];
                bits = 8u;
                s->hasAlpha = (meta->video_alpha != 0);
                s->reorder = 0;
                hdrOk = YES;
            }
            break;
        }
        case MKV_VCODEC_VP9: {
            uint32_t dims[3] = { 0, 0, 0 };
            int32_t drc = iso_mkv_vp9_dims(dp, (size_t)first.data_len, dims, 3);
            if (drc >= 0 &&
                iso_mkv_vp9_info(dp, (size_t)first.data_len, meta->video_matrix,
                                 meta->video_primaries, meta->video_transfer, meta->video_range, &vp9Info) &&
                validDims(vp9Info.width, vp9Info.height)) {
                uint32_t mw = vp9Info.width > dims[0] ? vp9Info.width : dims[0];
                uint32_t mh = vp9Info.height > dims[1] ? vp9Info.height : dims[1];
                if (validDims(mw, mh)) {
                    streamW = vp9Info.width; streamH = vp9Info.height;
                    if (mw > chargeW) chargeW = mw;
                    if (mh > chargeH) chargeH = mh;
                    bits = vp9Info.bit_depth > dims[2] ? vp9Info.bit_depth : dims[2];
                    if (bits < 8u) bits = 8u;
                    s->hasAlpha = (meta->video_alpha != 0);
                    s->reorder = 0;
                    hdrOk = YES;
                }
            }
            break;
        }
        case MKV_VCODEC_AV1: {
            if (!meta->video_alpha && vprivLen >= 4 &&
                VTIsHardwareDecodeSupported(kCMVideoCodecType_AV1)) {
                uint32_t cBits = (vpriv[2] & 0x40u) ? ((vpriv[2] & 0x20u) ? 12u : 10u) : 8u;
                if (cBits > bits) bits = cBits;
                uint32_t mw = 0, mh = 0;
                bool found = false, bad = false;
                if (vprivLen > 4) {
                    uint32_t d[2] = { 0, 0 };
                    int32_t rc = iso_mkv_av1_dims(vpriv + 4, vprivLen - 4, d, 2);
                    if (rc < 0) bad = true;
                    else if (rc == 1) { mw = d[0]; mh = d[1]; found = true; }
                }
                uint32_t fd2[2] = { 0, 0 };
                int32_t frc = iso_mkv_av1_dims(dp, (size_t)first.data_len, fd2, 2);
                if (frc < 0) bad = true;
                else if (frc == 1) {
                    if (fd2[0] > mw) mw = fd2[0];
                    if (fd2[1] > mh) mh = fd2[1];
                    found = true;
                }
                if (!bad && found && validDims(mw, mh)) {
                    streamW = mw; streamH = mh;
                    if (mw > chargeW) chargeW = mw;
                    if (mh > chargeH) chargeH = mh;
                    s->reorder = 0;
                    hdrOk = YES;
                }
            }
            break;
        }
        case MKV_VCODEC_H264:
        case MKV_VCODEC_HEVC: {
            if (vprivLen > 0) {
                SpsSummary sps;
                uint8_t nls = 0;
                bool pok = (meta->video_codec == MKV_VCODEC_H264)
                    ? parseAvccDims(vpriv, vprivLen, &sps, &nls, &s->savedSps)
                    : parseHvccDims(vpriv, vprivLen, &sps, &nls, &s->savedSps);
                SpsSummary ib;
                if (pok && validDims(sps.codedW, sps.codedH) && validDims(sps.dispW, sps.dispH) &&
                    scanInbandSps(meta->video_codec, nls, dp, (size_t)first.data_len, &s->savedSps, &ib)) {
                    uint32_t cw = ib.codedW > sps.codedW ? ib.codedW : sps.codedW;
                    uint32_t ch = ib.codedH > sps.codedH ? ib.codedH : sps.codedH;
                    uint32_t pb = ib.bits > sps.bits ? ib.bits : sps.bits;
                    uint32_t pc = ib.chroma > sps.chroma ? ib.chroma : sps.chroma;
                    if (validDims(cw, ch)) {
                        // Keep cropped SPS dimensions for display output, but
                        // charge the full pre-crop coded picture size.
                        streamW = sps.dispW; streamH = sps.dispH;
                        if (cw > chargeW) chargeW = cw;
                        if (ch > chargeH) chargeH = ch;
                        if (pb > bits) bits = pb;
                        if (pc > chroma) chroma = pc;
                        s->nalLenSize = nls;
                        s->reorder = WEBM_REORDER_DEPTH;
                        s->pendingIsYuv = YES;
                        hdrOk = YES;
                    }
                }
            }
            break;
        }
        default: break;
    }
    if (!hdrOk) { free(vpriv); return nil; }

    // Pre-read and validate the first alpha packet (if any) before reserving.
    const uint8_t *ap = NULL;
    size_t alen = 0;
    uint32_t initAlphaBits = 8u;
    if (s->hasAlpha && first.has_alpha && first.alpha_len > 0) {
        if (first.alpha_len > WEBM_MAX_PACKET_BYTES) { free(vpriv); return nil; }
        uint8_t *ab = ensureBuf(&s->alphaBuf, &s->alphaCap, (size_t)first.alpha_len);
        if (!ab || !readFileRange(s->fd, fileSize, s->cancelId, first.alpha_off, first.alpha_len, ab)) {
            free(vpriv);
            return nil;
        }
        if (meta->video_codec == MKV_VCODEC_VP8) {
            uint32_t ad[2] = { 0, 0 };
            int32_t arc = iso_mkv_vp8_dims(ab, (size_t)first.alpha_len, ad, 2);
            if (arc < 0 || (arc == 1 && (!validDims(ad[0], ad[1]) || ad[0] > chargeW || ad[1] > chargeH))) {
                free(vpriv);
                return nil;
            }
        } else if (meta->video_codec == MKV_VCODEC_VP9) {
            uint32_t ad[3] = { 0, 0, 0 };
            int32_t arc = iso_mkv_vp9_dims(ab, (size_t)first.alpha_len, ad, 3);
            if (arc < 0 || (arc == 1 && (!validDims(ad[0], ad[1]) || ad[0] > chargeW || ad[1] > chargeH))) {
                free(vpriv);
                return nil;
            }
            if (arc == 1 && ad[2] > initAlphaBits) initAlphaBits = ad[2];
        }
        ap = ab;
        alen = (size_t)first.alpha_len;
    }

    unsigned initAhead = defaultAheadForBgra(bgraFrameBytes(chargeW, chargeH));
    if (![s ensureBudgetColorW:chargeW colorH:chargeH colorBits:bits colorChroma:chroma
                       alphaW:(s->hasAlpha ? chargeW : 0u)
                       alphaH:(s->hasAlpha ? chargeH : 0u)
                    alphaBits:initAlphaBits
                    ringSlots:initAhead markOom:YES]) {
        free(vpriv);
        if (oomOut) *oomOut = YES;
        return nil;
    }
    s->width = streamW;
    s->height = streamH;

    int fullOpt = (meta->video_range == 1) ? 0 : (meta->video_range == 2 ? 1 : -1);
    BOOL initOk = NO;
    switch (meta->video_codec) {
        case MKV_VCODEC_VP8: {
            s->tags = makeColorTags(meta->video_matrix, meta->video_primaries, meta->video_transfer, true);
            s->vp8 = vp8DecCreate(s->hasAlpha != NO, meta->video_matrix, meta->video_range);
            initOk = (s->vp8 != NULL);
            break;
        }
        case MKV_VCODEC_VP9: {
            static dispatch_once_t once;
            dispatch_once(&once, ^{
                VTRegisterSupplementalVideoDecoderIfAvailable(kCMVideoCodecType_VP9);
            });
            s->tags = makeColorTags(vp9Info.matrix, vp9Info.primaries, vp9Info.transfer, true);
            s->color = vtDecCreate(kCMVideoCodecType_VP9, streamW, streamH,
                                   @"vpcC", vp9Info.vpcc, sizeof vp9Info.vpcc, s->tags,
                                   vp9Info.full_range ? 1 : 0, kCVPixelFormatType_32BGRA, budget);
            initOk = (s->color != NULL);
            break;
        }
        case MKV_VCODEC_AV1: {
            s->tags = makeColorTags(meta->video_matrix, meta->video_primaries, meta->video_transfer, false);
            s->color = vtDecCreate(kCMVideoCodecType_AV1, streamW, streamH,
                                   @"av1C", vpriv, vprivLen, s->tags, fullOpt,
                                   kCVPixelFormatType_32BGRA, budget);
            initOk = (s->color != NULL);
            break;
        }
        case MKV_VCODEC_H264:
        case MKV_VCODEC_HEVC: {
            CMVideoCodecType ct = (meta->video_codec == MKV_VCODEC_H264)
                ? kCMVideoCodecType_H264 : kCMVideoCodecType_HEVC;
            NSString *atom = (meta->video_codec == MKV_VCODEC_H264) ? @"avcC" : @"hvcC";
            OSType yuvFmt;
            if (bits > 8u) {
                yuvFmt = (fullOpt == 1) ? kCVPixelFormatType_420YpCbCr10BiPlanarFullRange
                                        : kCVPixelFormatType_420YpCbCr10BiPlanarVideoRange;
            } else {
                yuvFmt = (fullOpt == 1) ? kCVPixelFormatType_420YpCbCr8BiPlanarFullRange
                                        : kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange;
            }
            s->tags = makeColorTags(meta->video_matrix, meta->video_primaries, meta->video_transfer, false);
            s->color = vtDecCreate(ct, streamW, streamH, atom, vpriv, vprivLen,
                                   s->tags, fullOpt, yuvFmt, budget);
            initOk = (s->color != NULL);
            break;
        }
        default: break;
    }
    free(vpriv);
    if (!initOk) return nil;

    if (![s decodePacket:dp len:(size_t)first.data_len alpha:ap alphaLen:alen timeNs:first.time_ns]) {
        if (oomOut && [s oom]) *oomOut = YES;
        return nil;
    }
    return s;
}

// --- IsoMkvAudioSource ---

static IsoVorbisChild *openVorbisChild(const uint8_t *cookie, size_t cookieLen,
                                       uint32_t wantChannels, bool isRestart,
                                       uint32_t cancelId, uint32_t *sampleRateOut,
                                       bool *busyOut) {
    if (busyOut) *busyOut = false;
    uint64_t offs[6] = { 0 };
    if (!cookie || !iso_mkv_vorbis_headers(cookie, cookieLen, offs, 6)) return NULL;
    for (int i = 0; i < 3; ++i) {
        if (offs[i * 2] > cookieLen || offs[i * 2 + 1] > cookieLen - offs[i * 2]) return NULL;
    }
    return isoVorbisChildOpen(cookie + offs[0], (size_t)offs[1],
                              cookie + offs[2], (size_t)offs[3],
                              cookie + offs[4], (size_t)offs[5],
                              wantChannels, isRestart, cancelActive, cancelId,
                              sampleRateOut, busyOut);
}

typedef struct {
    uint8_t *data;
    size_t len;
    int64_t timeNs;
    bool valid;
} AudioPkt;

static void audioPktFree(AudioPkt *p) {
    free(p->data);
    p->data = NULL;
    p->len = 0;
    p->timeNs = 0;
    p->valid = false;
}

@interface IsoMkvAudioSource : NSObject <IsoSampleSource> {
@public
    int fd;
    off_t fileSize;
    uint32_t cancelId;
    uint64_t demux;
    uint64_t track;
    AudioConverterRef converter;
    CMAudioFormatDescriptionRef outFmt;
    uint32_t channels;
    uint32_t inChannels;
    AudioPkt first;
    AudioPkt lent;
    AudioStreamPacketDescription desc;
    BOOL readErr;
    BOOL ended;
    BOOL probing;
    uint64_t skip;
    BOOL hasStart;
    int64_t startSample;
    int64_t offsetNs;
    uint64_t returned;
    BOOL hasEnd;
    int64_t endSample;
    // Set once in openAudioSource before returning; closed (not freed) on EOF
    // or error so concurrent -cancel calls remain race-free until -dealloc.
    IsoVorbisChild *vorbis;
    BOOL vorbisHasStart;
    int64_t vorbisStartNs;
    BOOL vorbisStarted;
    BOOL vorbisDemuxEof;
    BOOL vorbisPendingErr;
    BOOL hasSavedPkt;
    MkvPacket savedPkt;
    ByteBuf vorbisBatch;
    uint8_t *vorbisPcm;
    size_t vorbisPcmCap;
    size_t vorbisPcmLen;
    size_t vorbisPcmOff;
    _Atomic int didFail;
}
@end

static bool vorbisRefillPcm(IsoMkvAudioSource *s) {
    unsigned emptyCount = 0;
    for (;;) {
        if (cancelActive(s->cancelId)) {
            isoVorbisChildClose(s->vorbis);
            s->readErr = YES;
            return false;
        }
        if (s->vorbisPendingErr) {
            isoVorbisChildClose(s->vorbis);
            s->readErr = YES;
            return false;
        }
        if (s->vorbisDemuxEof) {
            isoVorbisChildClose(s->vorbis);
            return true; // clean EOF
        }

        s->vorbisBatch.len = 0;
        uint32_t count = 0;
        while (count < ISO_VORBIS_BATCH_MAX_PKTS) {
            if (cancelActive(s->cancelId)) {
                isoVorbisChildClose(s->vorbis);
                s->readErr = YES;
                return false;
            }
            if (s->first.valid) {
                AudioPkt raw = s->first;
                memset(&s->first, 0, sizeof s->first);
                if (raw.len == 0 || raw.len > ISO_VORBIS_MAX_PACKET_BYTES ||
                    !bbReserve(&s->vorbisBatch, 4u + raw.len, ISO_VORBIS_BATCH_MAX_PAYLOAD)) {
                    audioPktFree(&raw);
                    isoVorbisChildClose(s->vorbis);
                    s->readErr = YES;
                    return false;
                }
                if (!s->vorbisStarted && !s->vorbisHasStart) {
                    s->vorbisHasStart = YES;
                    s->vorbisStartNs = raw.timeNs;
                }
                putLe32(s->vorbisBatch.data + s->vorbisBatch.len, (uint32_t)raw.len);
                memcpy(s->vorbisBatch.data + s->vorbisBatch.len + 4u, raw.data, raw.len);
                s->vorbisBatch.len += 4u + raw.len;
                audioPktFree(&raw);
                count++;
                continue;
            }

            MkvPacket mp;
            if (s->hasSavedPkt) {
                mp = s->savedPkt;
                s->hasSavedPkt = NO;
            } else {
                int32_t rc = iso_mkv_next_packet(s->demux, s->fd, s->cancelId, s->track, &mp);
                if (rc == 0) { s->vorbisDemuxEof = YES; break; }
                if (rc < 0) {
                    if (count > 0) { s->vorbisPendingErr = YES; break; }
                    isoVorbisChildClose(s->vorbis);
                    s->readErr = YES;
                    return false;
                }
            }
            if (mp.data_len == 0 || mp.data_len > ISO_VORBIS_MAX_PACKET_BYTES) {
                if (count > 0) { s->vorbisPendingErr = YES; break; }
                isoVorbisChildClose(s->vorbis);
                s->readErr = YES;
                return false;
            }
            size_t entry = 4u + (size_t)mp.data_len;
            if (count > 0 && entry > ISO_VORBIS_BATCH_MAX_PAYLOAD - s->vorbisBatch.len) {
                s->savedPkt = mp;
                s->hasSavedPkt = YES;
                break;
            }
            if (!bbReserve(&s->vorbisBatch, entry, ISO_VORBIS_BATCH_MAX_PAYLOAD) ||
                !readFileRange(s->fd, s->fileSize, s->cancelId, mp.data_off, mp.data_len,
                               s->vorbisBatch.data + s->vorbisBatch.len + 4u)) {
                if (count > 0 && !cancelActive(s->cancelId)) { s->vorbisPendingErr = YES; break; }
                isoVorbisChildClose(s->vorbis);
                s->readErr = YES;
                return false;
            }
            if (!s->vorbisStarted && !s->vorbisHasStart) {
                s->vorbisHasStart = YES;
                s->vorbisStartNs = mp.time_ns;
            }
            putLe32(s->vorbisBatch.data + s->vorbisBatch.len, (uint32_t)mp.data_len);
            s->vorbisBatch.len += entry;
            count++;
        }

        if (count == 0) {
            isoVorbisChildClose(s->vorbis);
            return true; // clean EOF
        }

        uint32_t frames = 0;
        bool streamErr = false;
        bool ok = isoVorbisChildDecodeBatch(
            s->vorbis, s->vorbisBatch.data, s->vorbisBatch.len, count,
            cancelActive, s->cancelId, &s->vorbisPcm, &s->vorbisPcmCap,
            &frames, &streamErr);
        if (!ok) {
            s->readErr = YES;
            return false;
        }
        if (streamErr) s->vorbisPendingErr = YES;
        if (s->vorbisDemuxEof || s->vorbisPendingErr) {
            isoVorbisChildClose(s->vorbis);
        }
        if (frames > 0) {
            s->vorbisPcmLen = (size_t)frames * s->channels * sizeof(float);
            s->vorbisPcmOff = 0;
            if (!s->vorbisStarted) {
                s->vorbisStarted = YES;
                if (!s->hasStart) {
                    s->hasStart = YES;
                    s->startSample = nsToSamplesRound(satAddI64(s->vorbisStartNs, s->offsetNs));
                }
            }
            return true;
        }
        if (s->vorbisPendingErr) { s->readErr = YES; return false; }
        if (s->vorbisDemuxEof) return true;
        emptyCount += count;
        if (emptyCount >= WEBM_MAX_VORBIS_EMPTY) {
            isoVorbisChildClose(s->vorbis);
            s->readErr = YES;
            return false;
        }
    }
}

static bool audioNextPacket(IsoMkvAudioSource *s, AudioPkt *out) {
    memset(out, 0, sizeof *out);
    if (cancelActive(s->cancelId)) { s->readErr = YES; return false; }
    AudioPkt raw = { NULL, 0, 0, false };
    if (s->first.valid) {
        raw = s->first;
        memset(&s->first, 0, sizeof s->first);
    } else {
        MkvPacket mp;
        int32_t rc = iso_mkv_next_packet(s->demux, s->fd, s->cancelId, s->track, &mp);
        if (rc == 0) return true; // EOF
        if (rc < 0 || mp.data_len == 0 || mp.data_len > WEBM_MAX_AUDIO_PACKET_BYTES) {
            s->readErr = YES;
            return false;
        }
        raw.data = malloc((size_t)mp.data_len);
        if (!raw.data || !readFileRange(s->fd, s->fileSize, s->cancelId,
                                        mp.data_off, mp.data_len, raw.data)) {
            free(raw.data);
            s->readErr = YES;
            return false;
        }
        raw.len = (size_t)mp.data_len;
        raw.timeNs = mp.time_ns;
        raw.valid = true;
    }
    if (raw.len == 0) { audioPktFree(&raw); s->readErr = YES; return false; }
    *out = raw;
    return true;
}

static OSStatus audioSupply(AudioConverterRef conv, UInt32 *ioCount, AudioBufferList *data,
                            AudioStreamPacketDescription **descs, void *user) {
    (void)conv;
    IsoMkvAudioSource *s = (__bridge IsoMkvAudioSource *)user;
    if (s->vorbis) {
        if (s->vorbisPcmOff >= s->vorbisPcmLen) {
            s->vorbisPcmLen = 0;
            s->vorbisPcmOff = 0;
            if (!vorbisRefillPcm(s) || s->vorbisPcmLen == 0) {
                *ioCount = 0;
                data->mBuffers[0].mDataByteSize = 0;
                data->mBuffers[0].mData = NULL;
                return s->readErr ? WEBM_READ_FAILED : noErr;
            }
        }
        size_t frameBytes = sizeof(float) * s->channels;
        size_t avail = (s->vorbisPcmLen - s->vorbisPcmOff) / frameBytes;
        size_t want = *ioCount > 0 ? (size_t)*ioCount : 1u;
        if (want > 4096u) want = 4096u;
        size_t give = avail < want ? avail : want;
        size_t giveBytes = give * frameBytes;
        data->mNumberBuffers = 1;
        data->mBuffers[0].mNumberChannels = s->channels;
        data->mBuffers[0].mDataByteSize = (UInt32)giveBytes;
        data->mBuffers[0].mData = s->vorbisPcm + s->vorbisPcmOff;
        s->vorbisPcmOff += giveBytes;
        *ioCount = (UInt32)give;
        return noErr;
    }
    if (s->probing && s->lent.valid) {
        *ioCount = 0;
        data->mBuffers[0].mDataByteSize = 0;
        data->mBuffers[0].mData = NULL;
        return noErr;
    }
    AudioPkt pkt;
    if (!audioNextPacket(s, &pkt) || !pkt.valid) {
        *ioCount = 0;
        data->mBuffers[0].mDataByteSize = 0;
        data->mBuffers[0].mData = NULL;
        return s->readErr ? WEBM_READ_FAILED : noErr;
    }
    if (pkt.len == 0 || pkt.len > UINT32_MAX) {
        audioPktFree(&pkt);
        s->readErr = YES;
        *ioCount = 0;
        data->mBuffers[0].mDataByteSize = 0;
        data->mBuffers[0].mData = NULL;
        return WEBM_READ_FAILED;
    }
    if (!s->hasStart) {
        s->hasStart = YES;
        s->startSample = nsToSamplesRound(satAddI64(pkt.timeNs, s->offsetNs));
    }
    audioPktFree(&s->lent);
    s->lent = pkt;
    s->desc.mStartOffset = 0;
    s->desc.mVariableFramesInPacket = 0;
    s->desc.mDataByteSize = (UInt32)s->lent.len;
    data->mNumberBuffers = 1;
    data->mBuffers[0].mNumberChannels = s->inChannels;
    data->mBuffers[0].mDataByteSize = (UInt32)s->lent.len;
    data->mBuffers[0].mData = s->lent.data;
    if (descs) *descs = &s->desc;
    *ioCount = 1u;
    return noErr;
}

@implementation IsoMkvAudioSource
- (instancetype)init {
    self = [super init];
    if (self) fd = -1;
    return self;
}

- (void)dealloc {
    if (converter) { @autoreleasepool { AudioConverterDispose(converter); } }
    if (outFmt) CFRelease(outFmt);
    audioPktFree(&first);
    audioPktFree(&lent);
    isoVorbisChildDestroy(vorbis);
    free(vorbisBatch.data);
    free(vorbisPcm);
    if (demux) iso_mkv_close(demux);
    if (fd >= 0) close(fd);
    cancelFree(cancelId);
}

- (BOOL)failed {
    return atomic_load_explicit(&didFail, memory_order_acquire) != 0;
}

- (void)cancel {
    cancelTrip(cancelId);
    if (vorbis) isoVorbisChildCancel(vorbis);
}

- (BOOL)fill:(float *)buf capacity:(UInt32)cap gotFrames:(UInt32 *)got {
    *got = 0;
    readErr = NO;
    AudioBufferList list;
    list.mNumberBuffers = 1;
    list.mBuffers[0].mNumberChannels = channels;
    list.mBuffers[0].mDataByteSize = cap * channels * (UInt32)sizeof(float);
    list.mBuffers[0].mData = buf;
    UInt32 frames = cap;
    OSStatus st = AudioConverterFillComplexBuffer(
        converter, audioSupply, (__bridge void *)self, &frames, &list, NULL);
    if (readErr || st != noErr) return NO;
    *got = frames;
    return YES;
}

- (void)closeVorbis {
    if (vorbis) isoVorbisChildClose(vorbis);
}

- (CMSampleBufferRef)copyNextSampleBuffer {
    float tmp[WEBM_AUDIO_CHUNK * 2];
    for (unsigned iter = 0; iter < WEBM_MAX_AUDIO_SKIP_ITERS; ++iter) {
        if (ended || cancelActive(cancelId) || [self failed]) {
            [self closeVorbis];
            return NULL;
        }
        UInt32 frames = 0;
        if (![self fill:tmp capacity:WEBM_AUDIO_CHUNK gotFrames:&frames]) {
            [self closeVorbis];
            if (!cancelActive(cancelId)) atomic_store_explicit(&didFail, 1, memory_order_release);
            return NULL;
        }
        if (frames == 0) {
            ended = YES;
            [self closeVorbis];
            return NULL;
        }
        uint64_t off = 0;
        uint64_t kept = frames;
        if (skip > 0) {
            uint64_t drop = skip < kept ? skip : kept;
            skip -= drop;
            off += drop;
            kept -= drop;
            if (kept == 0) continue;
        }
        int64_t base = hasStart ? startSample : 0;
        int64_t at = satAddI64(base, (int64_t)(returned > (uint64_t)INT64_MAX ? INT64_MAX : returned));
        if (at < 0) {
            uint64_t neg = (uint64_t)(-(at + 1)) + 1u;
            uint64_t drop = neg < kept ? neg : kept;
            off += drop;
            kept -= drop;
            returned += drop;
            at += (int64_t)drop;
            if (kept == 0) continue;
        }
        if (hasEnd) {
            if (at >= endSample) {
                ended = YES;
                [self closeVorbis];
                return NULL;
            }
            uint64_t left = (uint64_t)(endSample - at);
            if (left <= kept) {
                // Final duration-trimmed chunk: release any Vorbis child slot
                // now rather than waiting for another read or source dealloc.
                kept = left;
                ended = YES;
                [self closeVorbis];
            }
        }
        returned += kept;

        // clip.m expects 48 kHz interleaved stereo float32 PCM (matching
        // audioOutputSettings); mono tracks duplicate to both channels at unity.
        size_t bytes = (size_t)kept * 2u * sizeof(float);
        float *stereo = malloc(bytes);
        if (!stereo) {
            [self closeVorbis];
            atomic_store_explicit(&didFail, 1, memory_order_release);
            return NULL;
        }
        const float *src = tmp + off * channels;
        if (channels == 1) {
            for (size_t i = 0; i < (size_t)kept; ++i) {
                float v = src[i];
                if (!isfinite(v)) v = 0.0f;
                stereo[i * 2u] = v;
                stereo[i * 2u + 1u] = v;
            }
        } else {
            for (size_t i = 0; i < (size_t)kept; ++i) {
                float l = src[i * 2u];
                float r = src[i * 2u + 1u];
                stereo[i * 2u] = isfinite(l) ? l : 0.0f;
                stereo[i * 2u + 1u] = isfinite(r) ? r : 0.0f;
            }
        }
        CMBlockBufferRef bb = NULL;
        if (CMBlockBufferCreateWithMemoryBlock(NULL, stereo, bytes, kCFAllocatorMalloc,
                                               NULL, 0, bytes, 0, &bb) != kCMBlockBufferNoErr || !bb) {
            free(stereo);
            [self closeVorbis];
            atomic_store_explicit(&didFail, 1, memory_order_release);
            return NULL;
        }
        CMSampleBufferRef sb = NULL;
        OSStatus st = CMAudioSampleBufferCreateReadyWithPacketDescriptions(
            NULL, bb, outFmt, (CMItemCount)kept, CMTimeMake(at, WEBM_SAMPLE_RATE), NULL, &sb);
        CFRelease(bb);
        if (st != noErr || !sb) {
            [self closeVorbis];
            atomic_store_explicit(&didFail, 1, memory_order_release);
            return NULL;
        }
        return sb;
    }
    [self closeVorbis];
    atomic_store_explicit(&didFail, 1, memory_order_release);
    return NULL;
}
@end

static IsoMkvAudioSource *openAudioSource(int srcFd, off_t fileSize, uint64_t demux,
                                          const MkvMeta *meta, int64_t knownLength,
                                          bool isRestart, volatile int *extCancel,
                                          bool *tookDemux, BOOL *busyOut) {
    *tookDemux = false;
    if (busyOut) *busyOut = NO;
    if (!meta->has_audio || !meta->audio_valid || meta->audio_encoded) return nil;
    if (meta->audio_channels < 1 || meta->audio_channels > 2) return nil;

    uint32_t cid = cancelAlloc(extCancel);
    if (cid == 0) return nil;
    int dupFd = fcntl(srcFd, F_DUPFD_CLOEXEC, 0);
    if (dupFd < 0) { cancelFree(cid); return nil; }

    IsoMkvAudioSource *s = [IsoMkvAudioSource new];
    s->fd = dupFd;
    s->fileSize = fileSize;
    s->cancelId = cid;
    s->demux = demux;
    *tookDemux = true;
    s->track = meta->audio_track;
    s->channels = meta->audio_channels;
    s->inChannels = meta->audio_in_channels ? meta->audio_in_channels : meta->audio_channels;
    s->skip = meta->audio_skip_frames;
    s->offsetNs = meta->audio_offset_ns;
    // Always bound Vorbis to knownLength (even without a stated Info/Duration)
    // because clip.m never plays past c->length, so the child slot is released
    // at logical EOF instead of staying pinned by trailing packets.
    if ((meta->has_stated_duration || meta->audio_codec == MKV_ACODEC_VORBIS) && knownLength > 0) {
        s->hasEnd = YES;
        s->endSample = knownLength;
    }

    MkvPacket mp;
    if (iso_mkv_next_packet(s->demux, s->fd, s->cancelId, s->track, &mp) != 1) return nil;
    uint64_t maxFirst = (meta->audio_codec == MKV_ACODEC_VORBIS)
        ? (uint64_t)ISO_VORBIS_MAX_PACKET_BYTES : WEBM_MAX_AUDIO_PACKET_BYTES;
    if (mp.data_len == 0 || mp.data_len > maxFirst) return nil;
    uint8_t *fp = malloc((size_t)mp.data_len);
    if (!fp || !readFileRange(s->fd, fileSize, s->cancelId, mp.data_off, mp.data_len, fp)) {
        free(fp);
        return nil;
    }
    s->first = (AudioPkt){ fp, (size_t)mp.data_len, mp.time_ns, true };

    uint8_t *cookie = NULL;
    size_t cookieLen = meta->audio_cookie_len;
    if (cookieLen > 0) {
        cookie = malloc(cookieLen);
        if (!cookie || iso_mkv_copy_blob(s->demux, 1, cookie, cookieLen) != cookieLen) {
            free(cookie);
            return nil;
        }
    }

    AudioStreamBasicDescription inDesc = {0};
    uint32_t opusExpected = 0;
    BOOL setCookie = NO;
    if (meta->audio_codec == MKV_ACODEC_OPUS) {
        opusExpected = iso_mkv_opus_samples(fp, (size_t)mp.data_len);
        if (opusExpected == 0) { free(cookie); return nil; }
        inDesc.mSampleRate = 48000.0;
        inDesc.mFormatID = kAudioFormatOpus;
        inDesc.mFramesPerPacket = opusExpected;
        inDesc.mChannelsPerFrame = s->channels;
    } else if (meta->audio_codec == MKV_ACODEC_AAC) {
        if (!cookie || cookieLen == 0) { free(cookie); return nil; }
        inDesc.mSampleRate = meta->audio_sample_rate;
        inDesc.mFormatID = kAudioFormatMPEG4AAC;
        inDesc.mFramesPerPacket = 1024;
        inDesc.mChannelsPerFrame = s->inChannels;
        setCookie = YES;
    } else if (meta->audio_codec == MKV_ACODEC_VORBIS) {
        uint32_t vorbisRate = 0;
        bool vbBusy = false;
        s->vorbis = openVorbisChild(cookie, cookieLen, s->channels, isRestart,
                                    s->cancelId, &vorbisRate, &vbBusy);
        free(cookie);
        cookie = NULL;
        if (!s->vorbis || vorbisRate == 0) {
            if (busyOut && vbBusy) *busyOut = YES;
            return nil;
        }
        inDesc.mSampleRate = (double)vorbisRate;
        inDesc.mFormatID = kAudioFormatLinearPCM;
        inDesc.mFormatFlags = kAudioFormatFlagIsFloat | kAudioFormatFlagIsPacked;
        inDesc.mBytesPerPacket = 4u * s->channels;
        inDesc.mFramesPerPacket = 1;
        inDesc.mBytesPerFrame = 4u * s->channels;
        inDesc.mChannelsPerFrame = s->channels;
        inDesc.mBitsPerChannel = 32;
    } else {
        free(cookie);
        return nil;
    }

    AudioStreamBasicDescription outDesc = {
        .mSampleRate = (double)WEBM_SAMPLE_RATE,
        .mFormatID = kAudioFormatLinearPCM,
        .mFormatFlags = kAudioFormatFlagIsFloat | kAudioFormatFlagIsPacked,
        .mBytesPerPacket = 4u * s->channels,
        .mFramesPerPacket = 1,
        .mBytesPerFrame = 4u * s->channels,
        .mChannelsPerFrame = s->channels,
        .mBitsPerChannel = 32,
    };
    if (AudioConverterNew(&inDesc, &outDesc, &s->converter) != noErr || !s->converter) {
        free(cookie);
        return nil;
    }
    if (setCookie) {
        OSStatus cst = AudioConverterSetProperty(
            s->converter, kAudioConverterDecompressionMagicCookie, (UInt32)cookieLen, cookie);
        free(cookie);
        cookie = NULL;
        if (cst != noErr) return nil;
    } else {
        free(cookie);
    }

    if (opusExpected > 0) {
        // Measure Apple's internal Opus leading trim on the first packet alone,
        // then recreate a fresh converter (a reset one does not trim again).
        const UInt32 probeCap = 4u * 5760u;
        float *probeBuf = malloc((size_t)probeCap * s->channels * sizeof(float));
        if (!probeBuf) return nil;
        s->probing = YES;
        UInt32 got = 0;
        BOOL pok = [s fill:probeBuf capacity:probeCap gotFrames:&got];
        s->probing = NO;
        free(probeBuf);
        if (!pok) return nil;
        AudioConverterRef fresh = NULL;
        if (AudioConverterNew(&inDesc, &outDesc, &fresh) != noErr || !fresh) return nil;
        AudioConverterDispose(s->converter);
        s->converter = fresh;
        audioPktFree(&s->first);
        s->first = s->lent;
        memset(&s->lent, 0, sizeof s->lent);
        s->hasStart = NO;
        s->startSample = 0;
        uint32_t trimmed = opusExpected > got ? (opusExpected - got) : 0u;
        s->skip = s->skip > trimmed ? (s->skip - trimmed) : 0u;
    }

    AudioStreamBasicDescription stereoDesc = {
        .mSampleRate = (double)WEBM_SAMPLE_RATE,
        .mFormatID = kAudioFormatLinearPCM,
        .mFormatFlags = kAudioFormatFlagIsFloat | kAudioFormatFlagIsPacked,
        .mBytesPerPacket = 8u,
        .mFramesPerPacket = 1,
        .mBytesPerFrame = 8u,
        .mChannelsPerFrame = 2,
        .mBitsPerChannel = 32,
    };
    if (CMAudioFormatDescriptionCreate(NULL, &stereoDesc, 0, NULL, 0, NULL, NULL, &s->outFmt) != noErr || !s->outFmt) {
        return nil;
    }
    return s;
}

// --- Public entry points called from clip.m ---

static int64_t minFrameDurSamples(uint64_t durNs) {
    if (durNs == 0 || durNs > 10000000000ULL) return 0;
    return (int64_t)(((__int128)durNs * WEBM_SAMPLE_RATE) / 1000000000);
}

unsigned isoWebmConfigureAhead(id<IsoSampleSource> src, unsigned wantAhead) {
    if (!src || ![src isKindOfClass:[IsoMkvVideoSource class]]) {
        return wantAhead > 0 ? wantAhead : 1u;
    }
    IsoMkvVideoSource *s = (IsoMkvVideoSource *)src;
    pthread_mutex_lock(&s->memMu);
    unsigned cur = s->ringSlots > 0 ? s->ringSlots : 1u;
    uint64_t bgra = bgraFrameBytes(s->colorW, s->colorH);
    pthread_mutex_unlock(&s->memMu);
    if (bgra > (uint64_t)WEBM_LARGE_FRAME_BYTES) return cur;
    if (wantAhead <= cur) return cur;
    for (unsigned target = wantAhead; target > cur; --target) {
        if ([s ensureBudgetColorW:0 colorH:0 colorBits:0 colorChroma:0
                           alphaW:0 alphaH:0 alphaBits:0
                        ringSlots:target markOom:NO]) {
            return target;
        }
    }
    return cur;
}

size_t isoWebmTakeImageBytes(id<IsoSampleSource> src, size_t want) {
    if (!src || want == 0 || ![src isKindOfClass:[IsoMkvVideoSource class]]) return 0;
    IsoMkvVideoSource *s = (IsoMkvVideoSource *)src;
    pthread_mutex_lock(&s->memMu);
    size_t take = want < s->extraImageBytes ? want : s->extraImageBytes;
    if (take > s->reservedBytes) take = s->reservedBytes;
    s->extraImageBytes -= take;
    s->reservedBytes -= take;
    s->baseImageBytes += take;
    pthread_mutex_unlock(&s->memMu);
    return take;
}

IsoWebmOpenResult isoWebmOpen(int fd, off_t size, BOOL wantAudio,
                              volatile int *cancelFlag,
                              IsoVideoBudget budget) {
    IsoWebmOpenResult res = {0};
    if (fd < 0 || size <= 0) return res;
    if (cancelFlag && __atomic_load_n(cancelFlag, __ATOMIC_ACQUIRE)) return res;

    struct stat st;
    bool haveStat = (fstat(fd, &st) == 0);
    uint64_t cachedDur = 0;
    bool haveCached = haveStat && durCacheGet(&st, &cachedDur);

    uint32_t openCid = cancelAlloc(cancelFlag);
    if (openCid == 0) return res;
    MkvMeta meta;
    memset(&meta, 0, sizeof meta);
    uint64_t demux = iso_mkv_open(fd, openCid, (uint64_t)size, !haveCached, &meta);
    cancelFree(openCid);
    if (!demux) return res;

    uint64_t durNs = haveCached ? cachedDur : meta.duration_ns;
    if (!haveCached && haveStat && durNs > 0) durCachePut(&st, durNs);
    int64_t length = (durNs > 0 && durNs <= (uint64_t)WEBM_MAX_DURATION_NS)
        ? nsToSamplesRound((int64_t)durNs) : 0;
    if (length <= 0 || length > INT64_MAX / 2 || (!meta.has_video && !meta.has_audio)) {
        iso_mkv_close(demux);
        return res;
    }

    IsoMkvVideoSource *v = nil;
    CMSampleBufferRef firstV = NULL;
    bool demuxUsed = false;
    if (meta.has_video) {
        if (!validDims(meta.video_width, meta.video_height)) {
            iso_mkv_close(demux);
            return res;
        }
        BOOL vOom = NO;
        v = openVideoSource(fd, size, demux, &meta, 0, budget, cancelFlag, &demuxUsed, &vOom);
        if (!v) {
            res.oom = vOom;
            if (!demuxUsed) iso_mkv_close(demux);
            return res;
        }
        firstV = [v copyNextSampleBuffer];
        cancelSetExt(v->cancelId, NULL);
        // Reject a video track that fails or hits EOF before its first visible sample.
        if (!firstV) {
            if ([v oom]) res.oom = YES;
            return res;
        }
    }

    IsoMkvAudioSource *a = nil;
    CMSampleBufferRef firstA = NULL;
    BOOL fileHasAudio = NO;
    if (meta.has_audio) {
        if (wantAudio && meta.audio_valid) {
            uint64_t aDemux = 0;
            bool aTook = false;
            if (!demuxUsed) {
                aDemux = demux;
                demuxUsed = true;
            } else {
                uint32_t aCid = cancelAlloc(cancelFlag);
                if (aCid != 0) {
                    MkvMeta aMeta;
                    aDemux = iso_mkv_open(fd, aCid, (uint64_t)size, false, &aMeta);
                    cancelFree(aCid);
                }
            }
            if (aDemux) {
                a = openAudioSource(fd, size, aDemux, &meta, length, false, cancelFlag, &aTook, NULL);
                if (!a && !aTook) iso_mkv_close(aDemux);
            }
            if (a) {
                firstA = [a copyNextSampleBuffer];
                cancelSetExt(a->cancelId, NULL);
                // Drop an audio track that fails or hits EOF before its first sample.
                if (!firstA) {
                    a = nil;
                } else {
                    fileHasAudio = YES;
                }
            }
            if (!a && !v) {
                if (firstV) CFRelease(firstV);
                return res;
            }
            if (!a && v && !(cancelFlag && __atomic_load_n(cancelFlag, __ATOMIC_ACQUIRE))) {
                fprintf(stderr, "isocastd media: unsupported or unreadable audio in %s; playing video without sound\n",
                        meta.is_webm ? "WebM" : "MKV");
            }
        } else if (!wantAudio) {
            fileHasAudio = (meta.audio_valid != 0);
            if (!v && !fileHasAudio) {
                if (!demuxUsed) iso_mkv_close(demux);
                return res;
            }
        } else if (!v) {
            // Audio-only file with unsupported audio codec.
            if (!demuxUsed) iso_mkv_close(demux);
            return res;
        } else {
            fprintf(stderr, "isocastd media: unsupported audio codec in %s; playing video without sound\n",
                    meta.is_webm ? "WebM" : "MKV");
        }
    }
    if (!demuxUsed) iso_mkv_close(demux);

    if (cancelFlag && __atomic_load_n(cancelFlag, __ATOMIC_ACQUIRE)) {
        if (firstV) CFRelease(firstV);
        if (firstA) CFRelease(firstA);
        return res;
    }

    res.ok = YES;
    res.fileHasAudio = fileHasAudio;
    res.length = length;
    res.minFrameDur = v ? minFrameDurSamples(meta.video_default_dur_ns) : 0;
    if (v) res.videoBytes = isoWebmTakeImageBytes(v, SIZE_MAX);
    res.video = v;
    res.audio = a;
    res.firstVideo = firstV;
    res.firstAudio = firstA;
    return res;
}

id<IsoSampleSource> isoWebmRestart(int fd, off_t size, BOOL restartAudio,
                                   int64_t knownLength, size_t heldImageBytes,
                                   volatile int *cancelFlag,
                                   IsoVideoBudget budget,
                                   CMSampleBufferRef *firstOut,
                                   int64_t *minFrameDurOut,
                                   BOOL *oomOut,
                                   BOOL *busyOut) {
    if (firstOut) *firstOut = NULL;
    if (minFrameDurOut) *minFrameDurOut = 0;
    if (oomOut) *oomOut = NO;
    if (busyOut) *busyOut = NO;
    if (fd < 0 || size <= 0) return nil;
    if (cancelFlag && __atomic_load_n(cancelFlag, __ATOMIC_ACQUIRE)) return nil;

    uint32_t cid = cancelAlloc(cancelFlag);
    if (cid == 0) return nil;
    MkvMeta meta;
    memset(&meta, 0, sizeof meta);
    uint64_t demux = iso_mkv_open(fd, cid, (uint64_t)size, false, &meta);
    cancelFree(cid);
    if (!demux) return nil;

    bool took = false;
    if (restartAudio) {
        IsoMkvAudioSource *a = openAudioSource(fd, size, demux, &meta, knownLength, true, cancelFlag, &took, busyOut);
        if (!a) { if (!took) iso_mkv_close(demux); return nil; }
        CMSampleBufferRef sb = [a copyNextSampleBuffer];
        cancelSetExt(a->cancelId, NULL);
        if (!sb || (cancelFlag && __atomic_load_n(cancelFlag, __ATOMIC_ACQUIRE))) {
            if (sb) CFRelease(sb);
            return nil;
        }
        if (firstOut) *firstOut = sb;
        else if (sb) CFRelease(sb);
        return a;
    }
    IsoMkvVideoSource *v = openVideoSource(fd, size, demux, &meta, heldImageBytes,
                                           budget, cancelFlag, &took, oomOut);
    if (!v) { if (!took) iso_mkv_close(demux); return nil; }
    CMSampleBufferRef sb = [v copyNextSampleBuffer];
    cancelSetExt(v->cancelId, NULL);
    if (!sb || (cancelFlag && __atomic_load_n(cancelFlag, __ATOMIC_ACQUIRE))) {
        if (sb) CFRelease(sb);
        if (oomOut && [v oom]) *oomOut = YES;
        return nil;
    }
    if (firstOut) *firstOut = sb;
    else if (sb) CFRelease(sb);
    if (minFrameDurOut) *minFrameDurOut = minFrameDurSamples(meta.video_default_dur_ns);
    return v;
}
