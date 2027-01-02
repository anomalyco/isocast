#define _GNU_SOURCE

#include <gst/app/gstappsink.h>
#include <gst/app/gstappsrc.h>
#include <gst/gst.h>
#include <stdbool.h>
#include <stddef.h>
#include <stdint.h>
#include <string.h>

// Fixed, non-autoplugging ADTS AAC -> 48 kHz stereo F32LE pipeline for live
// network ingress. Only explicit AAC decoder factories are ever instantiated.
static GstElement *g_aac_pipe = NULL;
static GstAppSrc *g_aac_src = NULL;
static GstAppSink *g_aac_sink = NULL;
static GstBus *g_aac_bus = NULL;
static uint64_t g_aac_last_pts = 0;

static const uint64_t AAC_MAX_IN = 65536u;
static const uint64_t AAC_MAX_BYTES = 262144u;

void isom_gst_aac_close(void) {
    if (g_aac_pipe) {
        (void)gst_element_set_state(g_aac_pipe, GST_STATE_NULL);
    }
    if (g_aac_bus) {
        gst_object_unref(g_aac_bus);
        g_aac_bus = NULL;
    }
    if (g_aac_src) {
        gst_object_unref(g_aac_src);
        g_aac_src = NULL;
    }
    if (g_aac_sink) {
        gst_object_unref(g_aac_sink);
        g_aac_sink = NULL;
    }
    if (g_aac_pipe) {
        gst_object_unref(g_aac_pipe);
        g_aac_pipe = NULL;
    }
    g_aac_last_pts = 0;
}

static GstElement *make_aac_decoder(void) {
    static const char *const names[] = {
        "avdec_aac",
        "fdkaacdec",
        "faad",
        "avdec_aac_fixed",
    };
    for (size_t i = 0; i < sizeof names / sizeof names[0]; ++i) {
        GstElement *el = gst_element_factory_make(names[i], "dec");
        if (el) return el;
    }
    return NULL;
}

int32_t isom_gst_aac_open(void) {
    isom_gst_aac_close();
    GstElement *pipe = gst_pipeline_new("isocast-aac");
    GstElement *src = gst_element_factory_make("appsrc", "src");
    GstElement *parse = gst_element_factory_make("aacparse", "parse");
    GstElement *dec = make_aac_decoder();
    GstElement *conv = gst_element_factory_make("audioconvert", "conv");
    GstElement *res = gst_element_factory_make("audioresample", "res");
    GstElement *filt = gst_element_factory_make("capsfilter", "filt");
    GstElement *sink = gst_element_factory_make("appsink", "sink");
    if (!pipe || !src || !parse || !dec || !conv || !res || !filt || !sink) {
        if (pipe) gst_object_unref(pipe);
        if (src) gst_object_unref(src);
        if (parse) gst_object_unref(parse);
        if (dec) gst_object_unref(dec);
        if (conv) gst_object_unref(conv);
        if (res) gst_object_unref(res);
        if (filt) gst_object_unref(filt);
        if (sink) gst_object_unref(sink);
        return -1;
    }

    GstCaps *in_caps = gst_caps_new_simple(
        "audio/mpeg",
        "mpegversion", G_TYPE_INT, 4,
        "stream-format", G_TYPE_STRING, "adts",
        NULL);
    GstCaps *out_caps = gst_caps_new_simple(
        "audio/x-raw",
        "format", G_TYPE_STRING, "F32LE",
        "rate", G_TYPE_INT, 48000,
        "channels", G_TYPE_INT, 2,
        "layout", G_TYPE_STRING, "interleaved",
        NULL);
    if (!in_caps || !out_caps) {
        if (in_caps) gst_caps_unref(in_caps);
        if (out_caps) gst_caps_unref(out_caps);
        gst_object_unref(pipe);
        gst_object_unref(src);
        gst_object_unref(parse);
        gst_object_unref(dec);
        gst_object_unref(conv);
        gst_object_unref(res);
        gst_object_unref(filt);
        gst_object_unref(sink);
        return -1;
    }

    g_object_set(G_OBJECT(src),
        "caps", in_caps,
        "format", GST_FORMAT_TIME,
        "is-live", FALSE,
        "block", FALSE,
        "max-bytes", (guint64)AAC_MAX_BYTES,
        "do-timestamp", FALSE,
        NULL);
    g_object_set(G_OBJECT(filt), "caps", out_caps, NULL);
    g_object_set(G_OBJECT(sink),
        "sync", FALSE,
        "async", FALSE,
        "max-buffers", (guint)64,
        "drop", TRUE,
        "emit-signals", FALSE,
        NULL);
    gst_caps_unref(in_caps);
    gst_caps_unref(out_caps);

    gst_bin_add_many(GST_BIN(pipe), src, parse, dec, conv, res, filt, sink, NULL);
    if (!gst_element_link_many(src, parse, dec, conv, res, filt, sink, NULL)) {
        gst_object_unref(pipe);
        return -1;
    }

    g_aac_pipe = pipe;
    g_aac_src = GST_APP_SRC(gst_object_ref(src));
    g_aac_sink = GST_APP_SINK(gst_object_ref(sink));
    g_aac_bus = gst_element_get_bus(pipe);
    if (gst_element_set_state(pipe, GST_STATE_PLAYING) == GST_STATE_CHANGE_FAILURE) {
        isom_gst_aac_close();
        return -1;
    }
    return 0;
}

static bool aac_has_error(void) {
    if (!g_aac_bus) return true;
    GstMessage *msg = gst_bus_pop_filtered(g_aac_bus, GST_MESSAGE_ERROR);
    if (msg) {
        gst_message_unref(msg);
        return true;
    }
    return false;
}

int32_t isom_gst_aac_push(uint64_t pts_ns, const uint8_t *data, size_t len) {
    if (!g_aac_src || !data || len < 7u || (uint64_t)len > AAC_MAX_IN) return -1;
    if (aac_has_error()) return -1;
    if (gst_app_src_get_current_level_bytes(g_aac_src) + (guint64)len > (guint64)AAC_MAX_BYTES) {
        return 0;
    }
    GstBuffer *buf = gst_buffer_new_allocate(NULL, len, NULL);
    if (!buf) return -1;
    if (gst_buffer_fill(buf, 0, data, len) != len) {
        gst_buffer_unref(buf);
        return -1;
    }
    GST_BUFFER_PTS(buf) = (GstClockTime)pts_ns;
    GST_BUFFER_DTS(buf) = (GstClockTime)pts_ns;
    g_aac_last_pts = pts_ns;
    GstFlowReturn ret = gst_app_src_push_buffer(g_aac_src, buf);
    if (ret != GST_FLOW_OK && ret != GST_FLOW_FLUSHING) return -1;
    return 1;
}

int32_t isom_gst_aac_pull(uint32_t wait_ms, uint64_t *pts_ns, uint8_t *out, size_t out_cap) {
    if (!g_aac_sink || !pts_ns || !out || out_cap < 8u) return -1;
    if (aac_has_error()) return -1;
    GstClockTime timeout = (GstClockTime)wait_ms * GST_MSECOND;
    GstSample *sample = gst_app_sink_try_pull_sample(g_aac_sink, timeout);
    if (!sample) {
        if (gst_app_sink_is_eos(g_aac_sink) || aac_has_error()) return -1;
        return 0;
    }
    GstBuffer *buf = gst_sample_get_buffer(sample);
    if (!buf) {
        gst_sample_unref(sample);
        return 0;
    }
    GstMapInfo map;
    memset(&map, 0, sizeof map);
    if (!gst_buffer_map(buf, &map, GST_MAP_READ)) {
        gst_sample_unref(sample);
        return -1;
    }
    size_t n = map.size & ~(size_t)7u;
    if (n == 0u || n > out_cap) {
        gst_buffer_unmap(buf, &map);
        gst_sample_unref(sample);
        return 0;
    }
    memcpy(out, map.data, n);
    GstClockTime pts = GST_BUFFER_PTS(buf);
    *pts_ns = GST_CLOCK_TIME_IS_VALID(pts) ? (uint64_t)pts : g_aac_last_pts;
    gst_buffer_unmap(buf, &map);
    gst_sample_unref(sample);
    return (int32_t)n;
}
