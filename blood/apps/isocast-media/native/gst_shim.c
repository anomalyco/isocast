#define _GNU_SOURCE
#include "sys.h"

#include <gst/app/gstappsink.h>
#include <gst/gst.h>
#include <gst/pbutils/missing-plugins.h>
#include <gst/video/video.h>
#include <limits.h>
#include <pthread.h>
#include <stdbool.h>
#include <stddef.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

// ClockTime::MAX in GStreamer is UINT64_MAX - 1 (UINT64_MAX is GST_CLOCK_TIME_NONE).
#define ISOM_CLOCK_TIME_MAX ((GstClockTime)(UINT64_MAX - 1u))

static pthread_mutex_t g_init_lock = PTHREAD_MUTEX_INITIALIZER;
static int g_init_state = 0; // 0 = not tried, 1 = ok, -1 = failed
static char g_init_err[512];

static pthread_once_t g_dec_once = PTHREAD_ONCE_INIT;
static GList *g_video_decoders = NULL;
static GList *g_audio_decoders = NULL;

static pthread_once_t g_harden_once = PTHREAD_ONCE_INIT;

static void init_part_decoders(void) {
    g_video_decoders = gst_element_factory_list_get_elements(
        GST_ELEMENT_FACTORY_TYPE_DECODER | GST_ELEMENT_FACTORY_TYPE_MEDIA_VIDEO,
        GST_RANK_MARGINAL);
    g_audio_decoders = gst_element_factory_list_get_elements(
        GST_ELEMENT_FACTORY_TYPE_DECODER | GST_ELEMENT_FACTORY_TYPE_MEDIA_AUDIO,
        GST_RANK_MARGINAL);
}

static bool is_refused_element_name(const char *name) {
    static const char *const k_refused[] = {
        "hlsdemux", "hlsdemux2",
        "dashdemux", "dashdemux2",
        "mssdemux", "mssdemux2",
        "sdpdemux",
        "uridecodebin", "uridecodebin3", "urisourcebin",
        "souphttpsrc", "curlhttpsrc", "neonhttpsrc",
        "giosrc", "giostreamsrc",
        "rtspsrc", "rtmpsrc", "rtmp2src",
        "udpsrc", "tcpclientsrc", "dataurisrc",
        "multifilesrc", "splitmuxsrc",
        "asxdemux", "plsparse",
    };
    if (!name) return false;
    for (size_t i = 0; i < sizeof(k_refused) / sizeof(k_refused[0]); ++i) {
        if (strcmp(name, k_refused[i]) == 0) return true;
    }
    return false;
}

static bool is_refused_factory(GstElementFactory *f) {
    if (!f) return false;
    const char *name = GST_OBJECT_NAME(f);
    if (is_refused_element_name(name)) return true;
    const char *klass = gst_element_factory_get_metadata(f, GST_ELEMENT_METADATA_KLASS);
    if (klass) {
        if (strstr(klass, "Adaptive") != NULL) return true;
        if (strstr(klass, "Network") != NULL) return true;
        if (strstr(klass, "Source") != NULL) return true;
    }
    return false;
}

static bool caps_is_refused_playlist(const char *name) {
    static const char *const k_playlists[] = {
        "application/x-hls",
        "application/dash+xml",
        "application/vnd.ms-sstr+xml",
        "application/sdp",
        "application/smil",
        "text/uri-list",
        "audio/x-scpls",
        "audio/mpegurl",
        "audio/x-mpegurl",
        "application/x-mpegurl",
        "application/vnd.apple.mpegurl",
        "application/xspf+xml",
        "application/x-asx",
        "application/x-ms-asx",
        "application/x-b4s",
    };
    if (!name) return false;
    for (size_t i = 0; i < sizeof(k_playlists) / sizeof(k_playlists[0]); ++i) {
        if (strcmp(name, k_playlists[i]) == 0) return true;
    }
    return false;
}

// Restrict file operations strictly to the caller-supplied local file: remove
// all network, URI, adaptive, and non-filesrc source factories from this
// process's GstRegistry, and zero-rank filesrc so URI autoplugging cannot open
// a second local path (explicit gst_element_factory_make("filesrc") still works).
// Never called during `check`.
static void harden_registry_for_file_ops(void) {
    GstRegistry *reg = gst_registry_get();
    if (!reg) return;
    GList *srcs = gst_element_factory_list_get_elements(
        GST_ELEMENT_FACTORY_TYPE_SRC, GST_RANK_NONE);
    for (GList *it = srcs; it; it = it->next) {
        GstPluginFeature *pf = GST_PLUGIN_FEATURE(it->data);
        const char *name = GST_OBJECT_NAME(pf);
        if (!name) continue;
        if (strcmp(name, "filesrc") == 0) {
            gst_plugin_feature_set_rank(pf, GST_RANK_NONE);
        } else {
            gst_registry_remove_feature(reg, pf);
        }
    }
    gst_plugin_feature_list_free(srcs);

    static const char *const k_extra[] = {
        "hlsdemux", "hlsdemux2",
        "dashdemux", "dashdemux2",
        "mssdemux", "mssdemux2",
        "sdpdemux",
        "uridecodebin", "uridecodebin3", "urisourcebin",
        "asxdemux", "plsparse",
    };
    for (size_t i = 0; i < sizeof(k_extra) / sizeof(k_extra[0]); ++i) {
        GstPluginFeature *pf = gst_registry_lookup_feature(reg, k_extra[i]);
        if (pf) {
            gst_registry_remove_feature(reg, pf);
            gst_object_unref(pf);
        }
    }
}

int32_t isom_gst_init(uint8_t *err, size_t err_cap) {
    pthread_mutex_lock(&g_init_lock);
    if (g_init_state == 0) {
        GError *gerr = NULL;
        if (gst_init_check(NULL, NULL, &gerr)) {
            g_init_state = 1;
        } else {
            snprintf(g_init_err, sizeof g_init_err, "%s",
                     (gerr && gerr->message) ? gerr->message : "gst_init_check failed");
            if (gerr) g_error_free(gerr);
            g_init_state = -1;
        }
    }
    int state = g_init_state;
    int32_t out_len = 0;
    if (state < 0 && err && err_cap > 0) {
        size_t n = strlen(g_init_err);
        if (n > err_cap) n = err_cap;
        memcpy(err, g_init_err, n);
        out_len = (int32_t)n;
    }
    pthread_mutex_unlock(&g_init_lock);
    return state == 1 ? 0 : (out_len > 0 ? out_len : -1);
}

void isom_gst_version(uint32_t *maj, uint32_t *min, uint32_t *mic) {
    guint a = 0, b = 0, c = 0, d = 0;
    if (g_init_state == 1) {
        gst_version(&a, &b, &c, &d);
    }
    if (maj) *maj = (uint32_t)a;
    if (min) *min = (uint32_t)b;
    if (mic) *mic = (uint32_t)c;
}

void isom_gst_print_probe(void) {
    if (g_init_state == 1) {
        g_print("%s", "isocast-media: decoded sample stdout probe\n");
    }
}

static char *dup_cstr(const uint8_t *s, size_t len) {
    if (!s || len == 0 || memchr(s, 0, len) != NULL) return NULL;
    char *out = malloc(len + 1u);
    if (!out) return NULL;
    memcpy(out, s, len);
    out[len] = '\0';
    return out;
}

bool isom_gst_has_decoder(const uint8_t *caps_bytes, size_t caps_len) {
    if (g_init_state != 1) return false;
    char *cs = dup_cstr(caps_bytes, caps_len);
    if (!cs) return false;
    GstCaps *caps = gst_caps_from_string(cs);
    free(cs);
    if (!caps) return false;
    GList *list = gst_element_factory_list_get_elements(
        GST_ELEMENT_FACTORY_TYPE_DECODER, GST_RANK_MARGINAL);
    bool found = false;
    for (GList *it = list; it; it = it->next) {
        if (gst_element_factory_can_sink_any_caps(GST_ELEMENT_FACTORY(it->data), caps)) {
            found = true;
            break;
        }
    }
    gst_plugin_feature_list_free(list);
    gst_caps_unref(caps);
    return found;
}

static int32_t factories_for(GstElementFactoryListType kind,
                             const uint8_t *caps_bytes, size_t caps_len,
                             uint8_t *out, size_t out_cap) {
    if (g_init_state != 1 || !out || out_cap == 0) return 0;
    char *cs = dup_cstr(caps_bytes, caps_len);
    if (!cs) return 0;
    GstCaps *caps = gst_caps_from_string(cs);
    free(cs);
    if (!caps) return 0;
    GList *list = gst_element_factory_list_get_elements(kind, GST_RANK_MARGINAL);
    size_t pos = 0;
    bool first = true;
    for (GList *it = list; it; it = it->next) {
        GstElementFactory *f = GST_ELEMENT_FACTORY(it->data);
        if (!gst_element_factory_can_sink_any_caps(f, caps)) continue;
        const char *name = GST_OBJECT_NAME(f);
        if (!name) continue;
        const char *klass = gst_element_factory_get_metadata(f, GST_ELEMENT_METADATA_KLASS);
        bool hw = klass && strstr(klass, "Hardware") != NULL;
        const char *sep = first ? "" : ", ";
        const char *sfx = hw ? " (hardware)" : "";
        int wrote = snprintf((char *)out + pos, out_cap - pos, "%s%s%s", sep, name, sfx);
        if (wrote > 0) {
            size_t add = (size_t)wrote;
            if (pos + add >= out_cap) {
                pos = out_cap - 1u;
                break;
            }
            pos += add;
            first = false;
        }
    }
    gst_plugin_feature_list_free(list);
    gst_caps_unref(caps);
    return (int32_t)pos;
}

int32_t isom_gst_decoders_for(const uint8_t *caps_bytes, size_t caps_len,
                              uint8_t *out, size_t out_cap) {
    return factories_for(GST_ELEMENT_FACTORY_TYPE_DECODER, caps_bytes, caps_len, out, out_cap);
}

int32_t isom_gst_demuxers_for(const uint8_t *caps_bytes, size_t caps_len,
                              uint8_t *out, size_t out_cap) {
    return factories_for(GST_ELEMENT_FACTORY_TYPE_DEMUXER, caps_bytes, caps_len, out, out_cap);
}

enum {
    MODE_INFO = 0,
    MODE_VIDEO = 1,
    MODE_AUDIO = 2,
    MODE_SCAN = 3,
    MAX_HANDLES = 8,
    CONVERT_THREADS = 4,
    MAX_SIDE = 8192,
};
static const uint64_t STALL_NS = 10000000000ULL;
static const uint64_t PULL_STEP_NS = 100000000ULL;

typedef struct {
    bool in_use;
    uint32_t mode;
    GstElement *pipeline;
    GstElement *decode;
    GstBus *bus;
    gulong pad_added_id;
    gulong autoplug_id;
    gulong autoplug_select_id;

    pthread_mutex_t lock;
    bool sealed;
    bool has_video;
    uint32_t video_w;
    uint32_t video_h;
    bool has_audio;
    GstAppSink *sink;

    int cb_err_kind; // 0 = none, 2 = missing element, 3 = general, 4 = policy refusal
    char cb_err[512];

    bool ended;
    GstSample *held_sample;
    bool has_vframe;
    GstVideoFrame vframe;
    bool has_amap;
    GstBuffer *abuf;
    GstMapInfo amap;

    uint8_t *video_scratch;
    size_t video_scratch_cap;
} GstHandle;

static GstHandle *g_handles[MAX_HANDLES];

static GstHandle *lookup_handle(uint64_t id) {
    if (id == 0 || id > MAX_HANDLES) return NULL;
    return g_handles[id - 1u];
}

static void record_cb_err(GstHandle *h, int kind, const char *msg) {
    pthread_mutex_lock(&h->lock);
    if (h->cb_err_kind == 0 || (kind == 4 && h->cb_err_kind != 4)) {
        h->cb_err_kind = kind;
        snprintf(h->cb_err, sizeof h->cb_err, "%s", msg ? msg : "unknown error");
    }
    pthread_mutex_unlock(&h->lock);
}

static const char *pad_link_err_name(GstPadLinkReturn rc) {
    switch (rc) {
    case GST_PAD_LINK_WRONG_HIERARCHY: return "WrongHierarchy";
    case GST_PAD_LINK_WAS_LINKED: return "WasLinked";
    case GST_PAD_LINK_WRONG_DIRECTION: return "WrongDirection";
    case GST_PAD_LINK_NOFORMAT: return "Noformat";
    case GST_PAD_LINK_NOSCHED: return "Nosched";
    case GST_PAD_LINK_REFUSED: return "Refused";
    default: return "PadLinkError";
    }
}

static GstElement *make_elem(GstHandle *h, const char *name) {
    GstElement *e = gst_element_factory_make(name, NULL);
    if (!e && h) {
        record_cb_err(h, 2, name);
    }
    return e;
}

static void drop_floating(GstElement *e) {
    if (!e) return;
    gst_object_ref_sink(e);
    gst_object_unref(e);
}

static bool link_chain(GstHandle *h, GstPad *pad, GstElement **elems, size_t count) {
    if (count == 0) {
        record_cb_err(h, 3, "empty chain");
        return false;
    }
    size_t added = 0;
    bool ok = true;
    for (size_t i = 0; i < count; ++i) {
        if (!gst_bin_add(GST_BIN(h->pipeline), elems[i])) {
            record_cb_err(h, 3, "failed to add element to pipeline");
            ok = false;
            break;
        }
        added++;
    }
    if (ok) {
        for (size_t i = 0; i + 1u < count; ++i) {
            if (!gst_element_link(elems[i], elems[i + 1u])) {
                record_cb_err(h, 3, "failed to link GStreamer elements");
                ok = false;
                break;
            }
        }
    }
    if (ok) {
        // Sync downstream-to-upstream before linking source pad so buffers
        // cannot arrive at a NULL element.
        for (size_t i = count; i > 0; --i) {
            if (!gst_element_sync_state_with_parent(elems[i - 1u])) {
                record_cb_err(h, 3, "failed to sync GStreamer element state");
                ok = false;
                break;
            }
        }
    }
    if (ok) {
        GstPad *sink_pad = gst_element_get_static_pad(elems[0], "sink");
        if (!sink_pad) {
            record_cb_err(h, 3, "chain has no sink pad");
            ok = false;
        } else {
            GstPadLinkReturn rc = gst_pad_link(pad, sink_pad);
            gst_object_unref(sink_pad);
            if (rc != GST_PAD_LINK_OK) {
                record_cb_err(h, 3, pad_link_err_name(rc));
                ok = false;
            }
        }
    }
    if (!ok) {
        for (size_t i = added; i > 0; --i) {
            (void)gst_element_set_state(elems[i - 1u], GST_STATE_NULL);
            (void)gst_bin_remove(GST_BIN(h->pipeline), elems[i - 1u]);
        }
        for (size_t i = added; i < count; ++i) {
            drop_floating(elems[i]);
        }
    }
    return ok;
}

static bool link_discard(GstHandle *h, GstPad *pad) {
    GstElement *fs = make_elem(h, "fakesink");
    if (!fs) return false;
    g_object_set(fs, "sync", (gboolean)FALSE, "async", (gboolean)FALSE, (void *)NULL);
    GstElement *chain[1] = { fs };
    return link_chain(h, pad, chain, 1u);
}

static gboolean on_autoplug_continue(GstElement *bin, GstPad *pad, GstCaps *caps, gpointer user_data) {
    (void)bin;
    (void)pad;
    GstHandle *h = (GstHandle *)user_data;
    if (!caps || !h) return TRUE;
    GstStructure *st = gst_caps_get_structure(caps, 0);
    if (st) {
        const char *name = gst_structure_get_name(st);
        if (caps_is_refused_playlist(name)) {
            char msg[256];
            snprintf(msg, sizeof msg,
                     "refusing playlist or external-reference media type (%s)", name);
            record_cb_err(h, 4, msg);
            return FALSE;
        }
    }
    if (h->mode == MODE_VIDEO || h->mode == MODE_AUDIO) {
        pthread_once(&g_dec_once, init_part_decoders);
        GList *others = (h->mode == MODE_VIDEO) ? g_audio_decoders : g_video_decoders;
        for (GList *it = others; it; it = it->next) {
            if (gst_element_factory_can_sink_any_caps(GST_ELEMENT_FACTORY(it->data), caps)) {
                return FALSE; // Leave unwanted part encoded (will be discarded).
            }
        }
    }
    return TRUE;
}

// GstAutoplugSelectResult values from decodebin: TRY = 0, EXPOSE = 1, SKIP = 2.
static gint on_autoplug_select(GstElement *bin, GstPad *pad, GstCaps *caps,
                               GstElementFactory *factory, gpointer user_data) {
    (void)bin;
    (void)pad;
    (void)caps;
    GstHandle *h = (GstHandle *)user_data;
    if (h && is_refused_factory(factory)) {
        char msg[256];
        snprintf(msg, sizeof msg, "refusing external-reference element (%s)",
                 GST_OBJECT_NAME(factory) ? GST_OBJECT_NAME(factory) : "unknown");
        record_cb_err(h, 4, msg);
        return 2; // GST_AUTOPLUG_SELECT_SKIP
    }
    return 0; // GST_AUTOPLUG_SELECT_TRY
}

static void on_pad_added(GstElement *src, GstPad *pad, gpointer user_data) {
    (void)src;
    GstHandle *h = (GstHandle *)user_data;
    if (!h || !pad) return;
    if (h->mode == MODE_SCAN) {
        (void)link_discard(h, pad);
        return;
    }
    GstCaps *caps = gst_pad_get_current_caps(pad);
    if (!caps) caps = gst_pad_query_caps(pad, NULL);
    if (!caps) return;
    GstStructure *st = gst_caps_get_structure(caps, 0);
    if (!st) {
        gst_caps_unref(caps);
        return;
    }
    const char *name = gst_structure_get_name(st);
    enum { CLAIM_DISCARD = 0, CLAIM_VIDEO = 1, CLAIM_AUDIO = 2 } claim = CLAIM_DISCARD;
    bool parse_err = false;

    pthread_mutex_lock(&h->lock);
    if (!h->sealed && name) {
        if (strcmp(name, "video/x-raw") == 0 && !h->has_video) {
            GstVideoInfo vi;
            gst_video_info_init(&vi);
            if (!gst_video_info_from_caps(&vi, caps) || vi.width <= 0 || vi.height <= 0) {
                parse_err = true;
            } else {
                h->has_video = true;
                h->video_w = (uint32_t)vi.width;
                h->video_h = (uint32_t)vi.height;
                if (h->mode == MODE_VIDEO) claim = CLAIM_VIDEO;
            }
        } else if (strcmp(name, "audio/x-raw") == 0 && !h->has_audio) {
            h->has_audio = true;
            if (h->mode == MODE_AUDIO) claim = CLAIM_AUDIO;
        }
    }
    pthread_mutex_unlock(&h->lock);
    gst_caps_unref(caps);

    if (parse_err) {
        record_cb_err(h, 3, "invalid video caps");
        return;
    }
    if (claim == CLAIM_DISCARD) {
        (void)link_discard(h, pad);
        return;
    }

    GstElement *chain[3] = { NULL, NULL, NULL };
    size_t count = 0;
    GstAppSink *sink = NULL;

    if (claim == CLAIM_VIDEO) {
        GstElement *conv = make_elem(h, "videoconvert");
        if (!conv) return;
        uint32_t threads = isom_cpu_count();
        if (threads > CONVERT_THREADS) threads = CONVERT_THREADS;
        g_object_set(conv, "n-threads", (guint)threads, (void *)NULL);
        GstElement *as = make_elem(h, "appsink");
        if (!as) {
            drop_floating(conv);
            return;
        }
        GstCaps *vc = gst_caps_from_string("video/x-raw, format=(string)BGRA");
        gst_app_sink_set_caps(GST_APP_SINK(as), vc);
        gst_caps_unref(vc);
        g_object_set(as, "sync", (gboolean)FALSE, (void *)NULL);
        gst_app_sink_set_max_buffers(GST_APP_SINK(as), 2u);
        gst_app_sink_set_drop(GST_APP_SINK(as), FALSE);
        sink = GST_APP_SINK(as);
        chain[0] = conv;
        chain[1] = as;
        count = 2u;
    } else {
        GstElement *ac = make_elem(h, "audioconvert");
        if (!ac) return;
        GstElement *ar = make_elem(h, "audioresample");
        if (!ar) {
            drop_floating(ac);
            return;
        }
        GstElement *as = make_elem(h, "appsink");
        if (!as) {
            drop_floating(ac);
            drop_floating(ar);
            return;
        }
        GstCaps *acaps = gst_caps_from_string(
            "audio/x-raw, format=(string)F32LE, layout=(string)interleaved, rate=(int)48000, channels=(int)2");
        gst_app_sink_set_caps(GST_APP_SINK(as), acaps);
        gst_caps_unref(acaps);
        g_object_set(as, "sync", (gboolean)FALSE, (void *)NULL);
        gst_app_sink_set_max_buffers(GST_APP_SINK(as), 8u);
        gst_app_sink_set_drop(GST_APP_SINK(as), FALSE);
        sink = GST_APP_SINK(as);
        chain[0] = ac;
        chain[1] = ar;
        chain[2] = as;
        count = 3u;
    }

    // Hold a dedicated ref on sink before adding to pipeline.
    gst_object_ref_sink(sink);
    pthread_mutex_lock(&h->lock);
    if (h->sealed) {
        pthread_mutex_unlock(&h->lock);
        for (size_t i = 0; i + 1u < count; ++i) drop_floating(chain[i]);
        gst_object_unref(sink);
        (void)link_discard(h, pad);
        return;
    }
    h->sink = sink;
    pthread_mutex_unlock(&h->lock);

    if (!link_chain(h, pad, chain, count)) {
        pthread_mutex_lock(&h->lock);
        if (h->sink == sink) {
            h->sink = NULL;
            gst_object_unref(sink);
        }
        pthread_mutex_unlock(&h->lock);
    }
}

static void write_text(uint8_t *dst, size_t cap, uint32_t *out_len, const char *s) {
    if (!dst || cap == 0 || !s) {
        if (out_len) *out_len = 0;
        return;
    }
    size_t n = strlen(s);
    if (n > cap) n = cap;
    memcpy(dst, s, n);
    if (out_len) *out_len = (uint32_t)n;
}

static const char *extract_missing_caps(const char *detail) {
    if (!detail) return "";
    const char *bar = strrchr(detail, '|');
    const char *what = bar ? (bar + 1) : detail;
    if (strncmp(what, "decoder-", 8) == 0) return what + 8;
    if (strncmp(what, "element-", 8) == 0) return what + 8;
    return what;
}

static bool caps_is_media(const char *caps) {
    return strncmp(caps, "video/", 6) == 0 || strncmp(caps, "audio/", 6) == 0;
}

void isom_gst_release_sample(uint64_t handle) {
    GstHandle *h = lookup_handle(handle);
    if (!h) return;
    if (h->has_vframe) {
        gst_video_frame_unmap(&h->vframe);
        h->has_vframe = false;
    }
    if (h->has_amap) {
        gst_buffer_unmap(h->abuf, &h->amap);
        h->has_amap = false;
        h->abuf = NULL;
    }
    if (h->held_sample) {
        gst_sample_unref(h->held_sample);
        h->held_sample = NULL;
    }
}

static void destroy_handle(GstHandle *h) {
    if (!h) return;
    if (h->has_vframe) {
        gst_video_frame_unmap(&h->vframe);
        h->has_vframe = false;
    }
    if (h->has_amap) {
        gst_buffer_unmap(h->abuf, &h->amap);
        h->has_amap = false;
        h->abuf = NULL;
    }
    if (h->held_sample) {
        gst_sample_unref(h->held_sample);
        h->held_sample = NULL;
    }
    if (h->pipeline) {
        (void)gst_element_set_state(h->pipeline, GST_STATE_NULL);
    }
    if (h->decode) {
        if (h->pad_added_id) g_signal_handler_disconnect(h->decode, h->pad_added_id);
        if (h->autoplug_id) g_signal_handler_disconnect(h->decode, h->autoplug_id);
        if (h->autoplug_select_id) g_signal_handler_disconnect(h->decode, h->autoplug_select_id);
        gst_object_unref(h->decode);
        h->decode = NULL;
    }
    if (h->sink) {
        gst_object_unref(h->sink);
        h->sink = NULL;
    }
    if (h->bus) {
        gst_object_unref(h->bus);
        h->bus = NULL;
    }
    if (h->pipeline) {
        gst_object_unref(h->pipeline);
        h->pipeline = NULL;
    }
    free(h->video_scratch);
    pthread_mutex_destroy(&h->lock);
    free(h);
}

void isom_gst_close(uint64_t handle) {
    if (handle == 0 || handle > MAX_HANDLES) return;
    GstHandle *h = g_handles[handle - 1u];
    g_handles[handle - 1u] = NULL;
    destroy_handle(h);
}

int32_t isom_gst_open(const uint8_t *path, size_t path_len, uint32_t mode,
                      const uint8_t *sink_caps, size_t sink_caps_len,
                      uint64_t deadline_ns,
                      uint64_t *out_info, size_t out_info_len,
                      uint8_t *out_text, size_t out_text_cap, uint32_t *out_text_len) {
    if (out_info && out_info_len >= 8u) {
        memset(out_info, 0, 8u * sizeof(uint64_t));
    }
    if (out_text_len) *out_text_len = 0;
    if (g_init_state != 1 || !out_info || out_info_len < 8u) {
        if (out_info && out_info_len >= 8u) out_info[7] = 3;
        write_text(out_text, out_text_cap, out_text_len, "GStreamer is not initialized");
        return -1;
    }
    pthread_once(&g_harden_once, harden_registry_for_file_ops);

    int media_fd = isom_open_media_fd(path, path_len);
    if (media_fd < 0) {
        out_info[7] = 3;
        write_text(out_text, out_text_cap, out_text_len, "cannot open regular media file");
        return -1;
    }
    char fd_path[64];
    int fd_n = snprintf(fd_path, sizeof fd_path, "/proc/self/fd/%d", media_fd);
    if (fd_n <= 0 || (size_t)fd_n >= sizeof fd_path) {
        out_info[7] = 3;
        write_text(out_text, out_text_cap, out_text_len, "invalid media descriptor");
        return -1;
    }

    size_t slot = MAX_HANDLES;
    for (size_t i = 0; i < MAX_HANDLES; ++i) {
        if (!g_handles[i]) { slot = i; break; }
    }
    if (slot == MAX_HANDLES) {
        out_info[7] = 3;
        write_text(out_text, out_text_cap, out_text_len, "too many open GStreamer pipelines");
        return -1;
    }

    GstHandle *h = calloc(1, sizeof *h);
    if (!h) {
        out_info[7] = 3;
        write_text(out_text, out_text_cap, out_text_len, "out of memory");
        return -1;
    }
    pthread_mutex_init(&h->lock, NULL);
    h->in_use = true;
    h->mode = mode;

    h->pipeline = gst_pipeline_new(NULL);
    if (!h->pipeline) {
        destroy_handle(h);
        out_info[7] = 3;
        write_text(out_text, out_text_cap, out_text_len, "failed to create GStreamer pipeline");
        return -1;
    }
    gst_object_ref_sink(h->pipeline);

    GstElement *source = gst_element_factory_make("filesrc", NULL);
    if (!source) {
        destroy_handle(h);
        out_info[7] = 2;
        write_text(out_text, out_text_cap, out_text_len, "filesrc");
        return -1;
    }
    g_object_set(source, "location", fd_path, (void *)NULL);

    const char *dec_name = (mode == MODE_SCAN) ? "matroskademux" : "decodebin";
    GstElement *decode = gst_element_factory_make(dec_name, NULL);
    if (!decode) {
        drop_floating(source);
        destroy_handle(h);
        out_info[7] = 2;
        write_text(out_text, out_text_cap, out_text_len, dec_name);
        return -1;
    }
    gst_object_ref_sink(decode);
    h->decode = decode;
    if (mode != MODE_SCAN && sink_caps && sink_caps_len > 0 && sink_caps_len < 64u &&
        memchr(sink_caps, 0, sink_caps_len) == NULL) {
        char caps_buf[64];
        memcpy(caps_buf, sink_caps, sink_caps_len);
        caps_buf[sink_caps_len] = '\0';
        GstCaps *forced = gst_caps_from_string(caps_buf);
        if (forced) {
            g_object_set(decode, "sink-caps", forced, (void *)NULL);
            gst_caps_unref(forced);
        }
    }

    if (!gst_bin_add(GST_BIN(h->pipeline), source)) {
        drop_floating(source);
        destroy_handle(h);
        out_info[7] = 3;
        write_text(out_text, out_text_cap, out_text_len, "failed to add filesrc to pipeline");
        return -1;
    }
    if (!gst_bin_add(GST_BIN(h->pipeline), decode)) {
        destroy_handle(h);
        out_info[7] = 3;
        write_text(out_text, out_text_cap, out_text_len, "failed to add decoder to pipeline");
        return -1;
    }
    if (!gst_element_link(source, decode)) {
        destroy_handle(h);
        out_info[7] = 3;
        write_text(out_text, out_text_cap, out_text_len, "failed to link filesrc to decoder");
        return -1;
    }

    bool scanning = (mode == MODE_SCAN);
    if (!scanning) {
        h->autoplug_id = g_signal_connect(
            decode, "autoplug-continue", G_CALLBACK(on_autoplug_continue), h);
        h->autoplug_select_id = g_signal_connect(
            decode, "autoplug-select", G_CALLBACK(on_autoplug_select), h);
    }
    h->pad_added_id = g_signal_connect(
        decode, "pad-added", G_CALLBACK(on_pad_added), h);

    h->bus = gst_pipeline_get_bus(GST_PIPELINE(h->pipeline));
    if (!h->bus) {
        destroy_handle(h);
        out_info[7] = 3;
        write_text(out_text, out_text_cap, out_text_len, "GStreamer pipeline without a bus");
        return -1;
    }

    GstState target_state = scanning ? GST_STATE_PLAYING : GST_STATE_PAUSED;
    bool has_error = false;
    int err_kind = 0;
    char err_msg[512];
    err_msg[0] = '\0';

    bool has_missing_media = false;
    char missing_desc[256];
    char missing_caps[256];
    missing_desc[0] = '\0';
    missing_caps[0] = '\0';
    bool duration_changed = false;

    if (isom_now_ns() < deadline_ns) {
        if (gst_element_set_state(h->pipeline, target_state) == GST_STATE_CHANGE_FAILURE) {
            has_error = true;
            err_kind = 3;
            snprintf(err_msg, sizeof err_msg, "the pipeline would not start");
        }
    }

    while (!has_error) {
        uint64_t now = isom_now_ns();
        if (now >= deadline_ns) {
            has_error = true;
            err_kind = 3;
            snprintf(err_msg, sizeof err_msg, "%s",
                     scanning ? "timed out scanning the whole file"
                              : "no picture or sound within 5s");
            break;
        }
        uint64_t left = deadline_ns - now;
        GstMessage *msg = gst_bus_timed_pop(h->bus, (GstClockTime)left);
        if (!msg) continue;
        bool done = false;
        switch (GST_MESSAGE_TYPE(msg)) {
        case GST_MESSAGE_ASYNC_DONE:
            if (!scanning) done = true;
            break;
        case GST_MESSAGE_EOS:
            if (scanning) done = true;
            break;
        case GST_MESSAGE_DURATION_CHANGED:
            duration_changed = true;
            break;
        case GST_MESSAGE_ERROR: {
            GError *gerr = NULL;
            char *dbg = NULL;
            gst_message_parse_error(msg, &gerr, &dbg);
            has_error = true;
            err_kind = 3;
            snprintf(err_msg, sizeof err_msg, "%s",
                     (gerr && gerr->message) ? gerr->message : "GStreamer error");
            if (gerr) g_error_free(gerr);
            if (dbg) g_free(dbg);
            break;
        }
        case GST_MESSAGE_ELEMENT: {
            const GstStructure *st = gst_message_get_structure(msg);
            if (st && gst_structure_has_name(st, "redirect")) {
                record_cb_err(h, 4, "refusing external-reference redirect");
                has_error = true;
                err_kind = 3;
                snprintf(err_msg, sizeof err_msg, "refusing external-reference redirect");
            } else if (!has_missing_media && gst_is_missing_plugin_message(msg)) {
                char *detail = gst_missing_plugin_message_get_installer_detail(msg);
                char *desc = gst_missing_plugin_message_get_description(msg);
                const char *mcaps = extract_missing_caps(detail);
                if (caps_is_media(mcaps)) {
                    has_missing_media = true;
                    snprintf(missing_desc, sizeof missing_desc, "%s", desc ? desc : "unknown codec");
                    snprintf(missing_caps, sizeof missing_caps, "%s", mcaps);
                }
                if (detail) g_free(detail);
                if (desc) g_free(desc);
            }
            break;
        }
        default:
            break;
        }
        gst_message_unref(msg);
        if (done) break;
    }

    pthread_mutex_lock(&h->lock);
    h->sealed = true;
    bool has_video = h->has_video;
    uint32_t video_w = h->video_w;
    uint32_t video_h = h->video_h;
    bool has_audio = h->has_audio;
    bool has_sink = (h->sink != NULL);
    int cb_kind = h->cb_err_kind;
    char cb_msg[512];
    memcpy(cb_msg, h->cb_err, sizeof cb_msg);
    pthread_mutex_unlock(&h->lock);

    // Policy refusal (playlist / external-reference element) overrides downstream
    // missing-plugin or bus stream errors.
    if (cb_kind == 4) {
        destroy_handle(h);
        out_info[7] = 3;
        write_text(out_text, out_text_cap, out_text_len, cb_msg);
        return -1;
    }

    if (!has_error && cb_kind != 0) {
        has_error = true;
        err_kind = cb_kind;
        snprintf(err_msg, sizeof err_msg, "%s", cb_msg);
    }

    // Missing media decoder takes precedence over generic bus errors.
    if (has_missing_media) {
        destroy_handle(h);
        out_info[7] = 1;
        size_t dlen = strlen(missing_desc);
        size_t clen = strlen(missing_caps);
        if (out_text && out_text_cap > 0) {
            size_t total = dlen + 1u + clen;
            if (total > out_text_cap) {
                if (dlen + 1u >= out_text_cap) {
                    dlen = out_text_cap - 1u;
                    clen = 0;
                } else {
                    clen = out_text_cap - dlen - 1u;
                }
                total = dlen + 1u + clen;
            }
            memcpy(out_text, missing_desc, dlen);
            out_text[dlen] = '\0';
            if (clen > 0) memcpy(out_text + dlen + 1u, missing_caps, clen);
            if (out_text_len) *out_text_len = (uint32_t)total;
        }
        return -1;
    }

    if (has_error) {
        destroy_handle(h);
        out_info[7] = (uint64_t)err_kind;
        write_text(out_text, out_text_cap, out_text_len, err_msg);
        return -1;
    }

    g_handles[slot] = h;
    out_info[0] = (uint64_t)(slot + 1u);
    out_info[1] = has_video ? 1u : 0u;
    out_info[2] = video_w;
    out_info[3] = video_h;
    out_info[4] = has_audio ? 1u : 0u;
    out_info[5] = has_sink ? 1u : 0u;
    out_info[6] = duration_changed ? 1u : 0u;
    out_info[7] = 0u;
    return 0;
}

uint64_t isom_gst_query_duration(uint64_t handle) {
    GstHandle *h = lookup_handle(handle);
    if (!h || !h->pipeline) return 0;
    gint64 dur = -1;
    if (!gst_element_query_duration(h->pipeline, GST_FORMAT_TIME, &dur)) return 0;
    return dur > 0 ? (uint64_t)dur : 0u;
}

bool isom_gst_set_playing(uint64_t handle) {
    GstHandle *h = lookup_handle(handle);
    if (!h || !h->pipeline) return false;
    return gst_element_set_state(h->pipeline, GST_STATE_PLAYING) != GST_STATE_CHANGE_FAILURE;
}

void isom_gst_set_null(uint64_t handle) {
    GstHandle *h = lookup_handle(handle);
    if (!h || !h->pipeline) return;
    (void)gst_element_set_state(h->pipeline, GST_STATE_NULL);
}

bool isom_gst_contains_factory(uint64_t handle, const uint8_t *name, size_t name_len) {
    GstHandle *h = lookup_handle(handle);
    if (!h || !h->pipeline) return false;
    char *target = dup_cstr(name, name_len);
    if (!target) return false;
    GstIterator *it = gst_bin_iterate_recurse(GST_BIN(h->pipeline));
    if (!it) {
        free(target);
        return false;
    }
    bool found = false;
    GValue val = G_VALUE_INIT;
    for (;;) {
        GstIteratorResult rc = gst_iterator_next(it, &val);
        if (rc == GST_ITERATOR_OK) {
            GstElement *elem = GST_ELEMENT(g_value_get_object(&val));
            if (elem) {
                GstElementFactory *f = gst_element_get_factory(elem);
                if (f) {
                    const char *fname = GST_OBJECT_NAME(f);
                    if (fname && strcmp(fname, target) == 0) {
                        found = true;
                        g_value_unset(&val);
                        break;
                    }
                }
            }
            g_value_unset(&val);
        } else if (rc == GST_ITERATOR_RESYNC) {
            gst_iterator_resync(it);
        } else {
            if (G_IS_VALUE(&val)) g_value_unset(&val);
            break;
        }
    }
    gst_iterator_free(it);
    free(target);
    return found;
}

static bool drain_bus_error(GstHandle *h, uint8_t *err, size_t err_cap, uint32_t *err_len) {
    if (!h->bus) return false;
    GstMessage *msg = gst_bus_pop_filtered(h->bus, GST_MESSAGE_ERROR);
    if (!msg) return false;
    GError *gerr = NULL;
    char *dbg = NULL;
    gst_message_parse_error(msg, &gerr, &dbg);
    write_text(err, err_cap, err_len,
               (gerr && gerr->message) ? gerr->message : "GStreamer error");
    if (gerr) g_error_free(gerr);
    if (dbg) g_free(dbg);
    gst_message_unref(msg);
    h->ended = true;
    return true;
}

typedef struct {
    bool has_pts;
    uint64_t pts_ns;
    uint64_t trim_start_ns;
    uint64_t trim_end_ns;
} ClippedTime;

static bool clip_sample_time(GstClockTime pts, GstClockTime dur, const GstSegment *seg, ClippedTime *out) {
    if (pts == GST_CLOCK_TIME_NONE) {
        out->has_pts = false;
        out->pts_ns = 0;
        out->trim_start_ns = 0;
        out->trim_end_ns = 0;
        return true;
    }
    if (!seg || seg->format != GST_FORMAT_TIME) {
        out->has_pts = true;
        out->pts_ns = pts;
        out->trim_start_ns = 0;
        out->trim_end_ns = 0;
        return true;
    }
    if (dur != GST_CLOCK_TIME_NONE && dur > 0) {
        uint64_t end = (dur > ISOM_CLOCK_TIME_MAX - pts) ? ISOM_CLOCK_TIME_MAX : (pts + dur);
        uint64_t cstart = GST_CLOCK_TIME_NONE;
        uint64_t cstop = GST_CLOCK_TIME_NONE;
        if (!gst_segment_clip(seg, GST_FORMAT_TIME, pts, end, &cstart, &cstop)) {
            return false;
        }
        if (cstart == GST_CLOCK_TIME_NONE) cstart = pts;
        if (cstop == GST_CLOCK_TIME_NONE) cstop = end;
        if (cstop <= cstart) return false;
        uint64_t at = gst_segment_to_running_time(seg, GST_FORMAT_TIME, cstart);
        if (at == GST_CLOCK_TIME_NONE) return false;
        out->has_pts = true;
        out->pts_ns = at;
        out->trim_start_ns = (cstart > pts) ? (cstart - pts) : 0u;
        out->trim_end_ns = (end > cstop) ? (end - cstop) : 0u;
        return true;
    }
    if (seg->stop != GST_CLOCK_TIME_NONE && pts >= seg->stop) {
        return false;
    }
    uint64_t at = gst_segment_to_running_time(seg, GST_FORMAT_TIME, pts);
    if (at == GST_CLOCK_TIME_NONE) return false;
    out->has_pts = true;
    out->pts_ns = at;
    out->trim_start_ns = 0;
    out->trim_end_ns = 0;
    return true;
}

static int32_t pull_clipped_sample_wait(GstHandle *h, uint64_t max_wait_ns,
                                        GstSample **out_sample, ClippedTime *out_time,
                                        uint8_t *err, size_t err_cap, uint32_t *err_len) {
    if (h->ended || !h->sink) return 0;
    uint64_t started = isom_now_ns();
    uint64_t deadline = (max_wait_ns > 0 && started <= UINT64_MAX - max_wait_ns)
        ? (started + max_wait_ns) : UINT64_MAX;
    for (;;) {
        GstClockTime step = PULL_STEP_NS;
        if (max_wait_ns > 0) {
            uint64_t now = isom_now_ns();
            if (now >= deadline) return 2;
            uint64_t rem = deadline - now;
            if (rem < step) step = rem;
        }
        GstSample *sample = gst_app_sink_try_pull_sample(h->sink, step);
        if (sample) {
            if (drain_bus_error(h, err, err_cap, err_len)) {
                gst_sample_unref(sample);
                return -1;
            }
            if (max_wait_ns == 0) started = isom_now_ns();
            GstBuffer *buf = gst_sample_get_buffer(sample);
            GstSegment *seg = gst_sample_get_segment(sample);
            GstClockTime pts = buf ? GST_BUFFER_PTS(buf) : GST_CLOCK_TIME_NONE;
            GstClockTime dur = buf ? GST_BUFFER_DURATION(buf) : GST_CLOCK_TIME_NONE;
            if (!clip_sample_time(pts, dur, seg, out_time)) {
                gst_sample_unref(sample);
                if (max_wait_ns > 0 && isom_now_ns() >= deadline) return 2;
                continue;
            }
            *out_sample = sample;
            return 1;
        }
        if (drain_bus_error(h, err, err_cap, err_len)) {
            return -1;
        }
        if (gst_app_sink_is_eos(h->sink)) {
            h->ended = true;
            return 0;
        }
        if (max_wait_ns > 0) {
            if (isom_now_ns() >= deadline) return 2;
        } else if (isom_now_ns() - started > STALL_NS) {
            write_text(err, err_cap, err_len, "the decoder stalled");
            return -1;
        }
    }
}

static int32_t pull_clipped_sample(GstHandle *h, GstSample **out_sample, ClippedTime *out_time,
                                   uint8_t *err, size_t err_cap, uint32_t *err_len) {
    return pull_clipped_sample_wait(h, 0u, out_sample, out_time, err, err_cap, err_len);
}

int32_t isom_gst_pull_video(uint64_t handle, uint64_t *meta, size_t meta_len,
                            uint8_t *err, size_t err_cap, uint32_t *err_len) {
    if (err_len) *err_len = 0;
    GstHandle *h = lookup_handle(handle);
    if (!h || !meta || meta_len < 8u) {
        write_text(err, err_cap, err_len, "invalid video handle");
        return -1;
    }
    isom_gst_release_sample(handle);

    GstSample *sample = NULL;
    ClippedTime ct;
    int32_t rc = pull_clipped_sample(h, &sample, &ct, err, err_cap, err_len);
    if (rc <= 0) return rc;

    GstCaps *caps = gst_sample_get_caps(sample);
    if (!caps) {
        gst_sample_unref(sample);
        write_text(err, err_cap, err_len, "decoded picture without caps");
        return -1;
    }
    GstVideoInfo vi;
    gst_video_info_init(&vi);
    if (!gst_video_info_from_caps(&vi, caps)) {
        gst_sample_unref(sample);
        write_text(err, err_cap, err_len, "invalid decoded video caps");
        return -1;
    }
    GstBuffer *buf = gst_sample_get_buffer(sample);
    if (!buf) {
        gst_sample_unref(sample);
        write_text(err, err_cap, err_len, "decoded picture without data");
        return -1;
    }
    memset(&h->vframe, 0, sizeof h->vframe);
    if (!gst_video_frame_map(&h->vframe, &vi, buf, GST_MAP_READ)) {
        gst_sample_unref(sample);
        write_text(err, err_cap, err_len, "could not map a decoded picture");
        return -1;
    }

    int32_t iw = (int32_t)GST_VIDEO_FRAME_WIDTH(&h->vframe);
    int32_t ih = (int32_t)GST_VIDEO_FRAME_HEIGHT(&h->vframe);
    int32_t istride = GST_VIDEO_FRAME_PLANE_STRIDE(&h->vframe, 0);
    if (iw < 1 || iw > MAX_SIDE || ih < 1 || ih > MAX_SIDE) {
        gst_video_frame_unmap(&h->vframe);
        gst_sample_unref(sample);
        write_text(err, err_cap, err_len, "media dimensions exceed frame limits");
        return -1;
    }
    uint32_t w = (uint32_t)iw;
    uint32_t hh = (uint32_t)ih;
    size_t row = (size_t)w * 4u;
    const uint8_t *plane0 = (const uint8_t *)GST_VIDEO_FRAME_PLANE_DATA(&h->vframe, 0);
    const uint8_t *map_base = h->vframe.map[0].data;
    size_t map_size = h->vframe.map[0].size;
    bool bounds_ok = false;
    if (istride > 0 && plane0 && map_base && plane0 >= map_base) {
        size_t off = (size_t)(plane0 - map_base);
        if (off <= map_size) {
            size_t avail = map_size - off;
            size_t stride = (size_t)istride;
            if (stride >= row && (size_t)(hh - 1u) <= (SIZE_MAX - row) / stride) {
                size_t end = (size_t)(hh - 1u) * stride + row;
                if (end <= avail) bounds_ok = true;
            }
        }
    }
    if (!bounds_ok) {
        gst_video_frame_unmap(&h->vframe);
        gst_sample_unref(sample);
        write_text(err, err_cap, err_len, "invalid decoded BGRA stride or length");
        return -1;
    }

    uint64_t buf_dur = (GST_BUFFER_DURATION(buf) != GST_CLOCK_TIME_NONE) ? GST_BUFFER_DURATION(buf) : 0u;
    h->held_sample = sample;
    h->has_vframe = true;

    meta[0] = ct.has_pts ? 1u : 0u;
    meta[1] = ct.pts_ns;
    meta[2] = buf_dur;
    meta[3] = ct.trim_start_ns;
    meta[4] = ct.trim_end_ns;
    meta[5] = w;
    meta[6] = hh;
    meta[7] = (uint64_t)istride;
    return 1;
}

int32_t isom_gst_write_video_frame(uint64_t handle, const uint8_t *head, size_t head_len) {
    GstHandle *h = lookup_handle(handle);
    if (!h || !h->has_vframe) return -1;
    uint32_t w = (uint32_t)GST_VIDEO_FRAME_WIDTH(&h->vframe);
    uint32_t hh = (uint32_t)GST_VIDEO_FRAME_HEIGHT(&h->vframe);
    size_t row = (size_t)w * 4u;
    size_t stride = (size_t)GST_VIDEO_FRAME_PLANE_STRIDE(&h->vframe, 0);
    size_t total = row * (size_t)hh;
    const uint8_t *src = (const uint8_t *)GST_VIDEO_FRAME_PLANE_DATA(&h->vframe, 0);
    const uint8_t *pixels = src;
    if (stride != row) {
        if (total > h->video_scratch_cap) {
            uint8_t *nb = realloc(h->video_scratch, total);
            if (!nb) {
                isom_gst_release_sample(handle);
                return -1;
            }
            h->video_scratch = nb;
            h->video_scratch_cap = total;
        }
        for (uint32_t y = 0; y < hh; ++y) {
            memcpy(h->video_scratch + (size_t)y * row, src + (size_t)y * stride, row);
        }
        pixels = h->video_scratch;
    }
    int32_t rc = isom_write_rec(head, head_len, pixels, total);
    isom_gst_release_sample(handle);
    return rc;
}

int32_t isom_gst_pull_audio(uint64_t handle, uint64_t max_wait_ns, uint64_t *meta, size_t meta_len,
                            uint8_t *err, size_t err_cap, uint32_t *err_len) {
    if (err_len) *err_len = 0;
    GstHandle *h = lookup_handle(handle);
    if (!h || !meta || meta_len < 5u) {
        write_text(err, err_cap, err_len, "invalid audio handle");
        return -1;
    }
    isom_gst_release_sample(handle);

    GstSample *sample = NULL;
    ClippedTime ct;
    int32_t rc = pull_clipped_sample_wait(h, max_wait_ns, &sample, &ct, err, err_cap, err_len);
    if (rc <= 0 || rc == 2) return rc;

    GstBuffer *buf = gst_sample_get_buffer(sample);
    if (!buf) {
        gst_sample_unref(sample);
        write_text(err, err_cap, err_len, "decoded audio without data");
        return -1;
    }
    memset(&h->amap, 0, sizeof h->amap);
    if (!gst_buffer_map(buf, &h->amap, GST_MAP_READ)) {
        gst_sample_unref(sample);
        write_text(err, err_cap, err_len, "could not map decoded audio");
        return -1;
    }
    h->held_sample = sample;
    h->abuf = buf;
    h->has_amap = true;

    meta[0] = ct.has_pts ? 1u : 0u;
    meta[1] = ct.pts_ns;
    meta[2] = ct.trim_start_ns;
    meta[3] = ct.trim_end_ns;
    meta[4] = (uint64_t)h->amap.size;
    return 1;
}

int32_t isom_gst_write_audio_slice(uint64_t handle, const uint8_t *head, size_t head_len,
                                   uint64_t offset, uint64_t len) {
    GstHandle *h = lookup_handle(handle);
    if (!h || !h->has_amap) return -1;
    if (offset > h->amap.size || len > h->amap.size - offset) return -1;
    return isom_write_rec(head, head_len, h->amap.data + offset, (size_t)len);
}

int32_t isom_gst_copy_audio_slice(uint64_t handle, uint64_t offset, uint8_t *dst, size_t len) {
    GstHandle *h = lookup_handle(handle);
    if (!h || !h->has_amap || (!dst && len > 0)) return -1;
    if (offset > h->amap.size || len > h->amap.size - offset) return -1;
    if (len > 0) memcpy(dst, h->amap.data + offset, len);
    return 0;
}
