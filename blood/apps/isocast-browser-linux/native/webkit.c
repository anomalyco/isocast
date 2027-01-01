// GTK/WebKitGTK 6 bridge. Signals retain their arguments until the Blood
// event loop consumes them. Only the GTK thread owns these objects.
#define _GNU_SOURCE
#define GDK_VERSION_MIN_REQUIRED GDK_VERSION_4_8
#define GDK_VERSION_MAX_ALLOWED GDK_VERSION_4_8
#include <webkit/webkit.h>
#include <gio/gunixinputstream.h>
#include <errno.h>
#include <stdbool.h>
#include <stdint.h>
#include <string.h>
#include <sys/stat.h>
#include <unistd.h>

extern int br_output;
extern const char *br_display_socket(void);
static const char script[] = {
#include "audio.inc"
    0
};
static const char scheme[] = "isocast-file";
static GtkWindow *window;
static WebKitWebView *view;
static GMainContext *context;
static GPollFD *polls;
static int capacity;
static uint32_t width, height;
static uint8_t *scratch;
static size_t scratch_capacity;

// Keep in sync with the switch in handle_event.
enum Kind { PICTURE = 1, SNAPSHOT_ERROR, STARTED, TERMINATED, NAVIGATION, FILE_REQUEST, AUDIO, PAGE };
typedef struct {
    enum Kind kind;
    GObject *object;
    GBytes *text;
} Event;
static GQueue pending = G_QUEUE_INIT;
static Event *current;

static void send_event(enum Kind kind, gpointer object, const char *text) {
    Event *e = g_new0(Event, 1);
    e->kind = kind;
    if (object) e->object = g_object_ref(object);
    if (text) e->text = g_bytes_new(text, strlen(text));
    g_queue_push_tail(&pending, e);
}

static void message(WebKitUserContentManager *manager, JSCValue *value, gpointer data) {
    (void)manager;
    if (!jsc_value_is_string(value)) return;
    // A single GLib dispatch can enqueue a whole batch before Blood runs.
    GBytes *text = jsc_value_to_string_as_bytes(value);
    if (!text) return;
    int kind = GPOINTER_TO_INT(data);
    size_t limit = kind == PAGE ? 4096u : (2u << 20);
    if (g_bytes_get_size(text) > limit) {
        g_bytes_unref(text);
        return;
    }
    Event *e = g_new0(Event, 1);
    e->kind = kind;
    e->text = text;
    g_queue_push_tail(&pending, e);
}

static gboolean policy(WebKitWebView *web, WebKitPolicyDecision *d,
                       WebKitPolicyDecisionType type, gpointer data) {
    (void)web; (void)data;
    if (type == WEBKIT_POLICY_DECISION_TYPE_NAVIGATION_ACTION) {
        WebKitNavigationAction *action = webkit_navigation_policy_decision_get_navigation_action(
            WEBKIT_NAVIGATION_POLICY_DECISION(d));
        WebKitURIRequest *request = action ? webkit_navigation_action_get_request(action) : NULL;
        const char *uri = request ? webkit_uri_request_get_uri(request) : NULL;
        if (uri) {
            send_event(NAVIGATION, d, uri);
            return TRUE;
        }
    } else if (type == WEBKIT_POLICY_DECISION_TYPE_RESPONSE &&
               webkit_response_policy_decision_is_mime_type_supported(WEBKIT_RESPONSE_POLICY_DECISION(d))) {
        return FALSE;
    }
    // No new windows, unsupported responses or malformed decisions.
    webkit_policy_decision_ignore(d);
    return TRUE;
}

static void local_request(WebKitURISchemeRequest *r, gpointer data) {
    (void)data;
    send_event(FILE_REQUEST, r, webkit_uri_scheme_request_get_uri(r));
}

static gboolean deny(WebKitWebView *web, WebKitPermissionRequest *request, gpointer data) {
    (void)web; (void)data;
    webkit_permission_request_deny(request);
    return TRUE;
}

static gboolean deny_file(WebKitWebView *web, WebKitFileChooserRequest *request, gpointer data) {
    (void)web; (void)data;
    webkit_file_chooser_request_cancel(request);
    return TRUE;
}

static gboolean auth(WebKitWebView *web, WebKitAuthenticationRequest *request, gpointer data) {
    (void)web; (void)data;
    webkit_authentication_request_cancel(request);
    return TRUE;
}

static gboolean dismiss(WebKitWebView *web, WebKitScriptDialog *dialog, gpointer data) {
    (void)web; (void)dialog; (void)data;
    return TRUE;
}

static gboolean deny_print(WebKitWebView *web, WebKitPrintOperation *op, gpointer data) {
    (void)web; (void)op; (void)data;
    return TRUE;
}

static void cancel_download(WebKitNetworkSession *session, WebKitDownload *download, gpointer data) {
    (void)session; (void)data;
    webkit_download_cancel(download);
}

static void changed(WebKitWebView *web, WebKitLoadEvent event, gpointer data) {
    (void)web; (void)data;
    if (event == WEBKIT_LOAD_STARTED) send_event(STARTED, NULL, NULL);
}

static void terminated(WebKitWebView *web, WebKitWebProcessTerminationReason reason, gpointer data) {
    (void)web; (void)data;
    send_event(TERMINATED, NULL, reason == WEBKIT_WEB_PROCESS_CRASHED ? "crashed" :
        reason == WEBKIT_WEB_PROCESS_EXCEEDED_MEMORY_LIMIT ? "exceeded WebKit's memory limit" : "was terminated");
}

int32_t br_init(uint32_t w, uint32_t h, bool local, bool audio, bool own,
                const uint8_t *css, size_t size) {
    if (!gtk_init_check()) return 1;
    context = g_main_context_default();
    if (!g_main_context_acquire(context)) { context = NULL; return 1; }
    width = w;
    height = h;
    WebKitWebContext *ctx = webkit_web_context_new();
    WebKitNetworkSession *session = webkit_network_session_new_ephemeral();
    if (!ctx || !session) {
        g_clear_object(&ctx);
        g_clear_object(&session);
        return 2;
    }
    // Older WebKitGTK (2.50 on Debian 12) opens GTK in the sandboxed web
    // process. Only bind this helper's verified display socket read-only.
    // Leave the runtime folder and the HTTP control socket private.
    if (webkit_get_major_version() == 2 && webkit_get_minor_version() < 52) {
        const char *display = br_display_socket();
        if (!display) {
            g_object_unref(session);
            g_object_unref(ctx);
            return 1;
        }
        webkit_web_context_add_path_to_sandbox(ctx, display, TRUE);
    }
    if (local) {
        // Secure for worklets, CORS-enabled for sibling fetches. Never mark it
        // "local" or add an allow-origin header. Remote frames cannot embed it.
        WebKitSecurityManager *security = webkit_web_context_get_security_manager(ctx);
        webkit_security_manager_register_uri_scheme_as_secure(security, scheme);
        webkit_security_manager_register_uri_scheme_as_cors_enabled(security, scheme);
        webkit_security_manager_register_uri_scheme_as_display_isolated(security, scheme);
        webkit_web_context_register_uri_scheme(ctx, scheme, local_request, NULL, NULL);
    }
    g_signal_connect(session, "download-started", G_CALLBACK(cancel_download), NULL);
    WebKitWebsitePolicies *policies = g_object_new(WEBKIT_TYPE_WEBSITE_POLICIES,
                                                  "autoplay", WEBKIT_AUTOPLAY_ALLOW, NULL);
    view = g_object_new(WEBKIT_TYPE_WEB_VIEW, "web-context", ctx, "network-session", session,
                        "website-policies", policies, NULL);
    g_object_unref(policies);
    g_object_unref(session);
    g_object_unref(ctx);
    if (!view) return 2;
    g_object_ref_sink(view);
    g_signal_connect(view, "decide-policy", G_CALLBACK(policy), NULL);
    g_signal_connect(view, "permission-request", G_CALLBACK(deny), NULL);
    g_signal_connect(view, "run-file-chooser", G_CALLBACK(deny_file), NULL);
    g_signal_connect(view, "authenticate", G_CALLBACK(auth), NULL);
    g_signal_connect(view, "script-dialog", G_CALLBACK(dismiss), NULL);
    g_signal_connect(view, "print", G_CALLBACK(deny_print), NULL);
    g_signal_connect(view, "load-changed", G_CALLBACK(changed), NULL);
    g_signal_connect(view, "web-process-terminated", G_CALLBACK(terminated), NULL);
    GdkRGBA transparent = {0};
    webkit_web_view_set_background_color(view, &transparent);
    WebKitSettings *settings = webkit_web_view_get_settings(view);
    webkit_settings_set_hardware_acceleration_policy(settings, WEBKIT_HARDWARE_ACCELERATION_POLICY_NEVER);
    webkit_settings_set_media_playback_requires_user_gesture(settings, FALSE);
    webkit_settings_set_allow_file_access_from_file_urls(settings, FALSE);
    webkit_settings_set_allow_universal_access_from_file_urls(settings, FALSE);
    webkit_settings_set_allow_top_navigation_to_data_urls(settings, FALSE);
    webkit_settings_set_javascript_can_open_windows_automatically(settings, FALSE);
    WebKitUserContentManager *m = webkit_web_view_get_user_content_manager(view);
    if (size) {
        char *text = g_strndup((const char *)css, size);
        WebKitUserStyleSheet *sheet = webkit_user_style_sheet_new(text,
            WEBKIT_USER_CONTENT_INJECT_TOP_FRAME, WEBKIT_USER_STYLE_LEVEL_USER, NULL, NULL);
        webkit_user_content_manager_add_style_sheet(m, sheet);
        webkit_user_style_sheet_unref(sheet);
        g_free(text);
    }
    if (audio) {
        g_signal_connect(m, "script-message-received::isocastAudio", G_CALLBACK(message), GINT_TO_POINTER(AUDIO));
        if (!webkit_user_content_manager_register_script_message_handler(m, "isocastAudio", NULL)) return 3;
        WebKitUserScript *s = webkit_user_script_new(script, WEBKIT_USER_CONTENT_INJECT_TOP_FRAME,
            WEBKIT_USER_SCRIPT_INJECT_AT_DOCUMENT_START, NULL, NULL);
        webkit_user_content_manager_add_script(m, s);
        webkit_user_script_unref(s);
    }
    if (own) {
        g_signal_connect(m, "script-message-received::isocastPage", G_CALLBACK(message), GINT_TO_POINTER(PAGE));
        if (!webkit_user_content_manager_register_script_message_handler(m, "isocastPage", NULL)) return 4;
    }
    gtk_widget_set_size_request(GTK_WIDGET(view), (int)w, (int)h);
    window = GTK_WINDOW(gtk_window_new());
    gtk_window_set_default_size(window, (int)w, (int)h);
    gtk_window_set_decorated(window, FALSE);
    gtk_window_set_child(window, GTK_WIDGET(view));
    gtk_window_present(window);
    return 0;
}

void br_load(const uint8_t *uri, size_t n) {
    char *url = g_strndup((const char *)uri, n);
    webkit_web_view_load_uri(view, url);
    g_free(url);
}

void br_reload(void) { webkit_web_view_reload_bypass_cache(view); }
void br_clear(void) { webkit_web_view_load_html(view, "", "about:blank"); }
bool br_loading(void) { return webkit_web_view_is_loading(view); }

static void snapshot_done(GObject *src, GAsyncResult *result, gpointer data) {
    (void)data;
    GError *err = NULL;
    GdkTexture *t = webkit_web_view_get_snapshot_finish(WEBKIT_WEB_VIEW(src), result, &err);
    if (err || !t) send_event(SNAPSHOT_ERROR, NULL, err ? err->message : "WebKit returned a null snapshot");
    else send_event(PICTURE, t, NULL);
    g_clear_object(&t);
    g_clear_error(&err);
}

void br_snapshot(void) {
    webkit_web_view_get_snapshot(view, WEBKIT_SNAPSHOT_REGION_VISIBLE,
        WEBKIT_SNAPSHOT_OPTIONS_TRANSPARENT_BACKGROUND, NULL, snapshot_done, NULL);
}

// One poll for GLib, commands and output backpressure. Don't dispatch more
// WebKit messages until the previous batch has been consumed.
int32_t br_poll(int32_t ms, bool writing) {
    int priority, timeout, n;
    if (!g_queue_is_empty(&pending)) return 0;
    g_main_context_prepare(context, &priority);
    for (;;) {
        n = g_main_context_query(context, priority, &timeout, polls, capacity);
        if (n <= capacity && polls) break;
        capacity = n + 16;
        polls = g_renew(GPollFD, polls, capacity + 2);
    }
    polls[n] = (GPollFD){STDIN_FILENO, G_IO_IN, 0};
    polls[n+1] = (GPollFD){br_output, writing ? G_IO_OUT : 0, 0};
    if (timeout < 0 || ms < timeout) timeout = ms;
    if (g_poll(polls, n+2, timeout) < 0) return errno == EINTR ? 0 : -1;
    if (polls[n+1].revents & (G_IO_ERR | G_IO_HUP | G_IO_NVAL)) return -1;
    int input = polls[n].revents != 0;
    if (g_main_context_check(context, priority, polls, n)) g_main_context_dispatch(context);
    return input;
}

uint32_t br_event(uint64_t *size) {
    current = g_queue_pop_head(&pending);
    *size = current && current->text ? g_bytes_get_size(current->text) : 0;
    return current ? current->kind : 0;
}

void br_text(uint8_t *dst, size_t n) {
    if (n && n == g_bytes_get_size(current->text))
        memcpy(dst, g_bytes_get_data(current->text, NULL), n);
}

int32_t br_method(uint8_t *dst, size_t cap) {
    const char *s = webkit_uri_scheme_request_get_http_method(WEBKIT_URI_SCHEME_REQUEST(current->object));
    if (!s) return 0;
    size_t len = strlen(s);
    if (len > cap) return -1;
    memcpy(dst, s, len);
    return (int32_t)len;
}

void br_decide(bool allow) {
    WebKitPolicyDecision *d = WEBKIT_POLICY_DECISION(current->object);
    if (allow) webkit_policy_decision_use(d);
    else webkit_policy_decision_ignore(d);
}

void br_reply(int32_t fd, bool head, const uint8_t *mime, size_t n) {
    WebKitURISchemeRequest *r = WEBKIT_URI_SCHEME_REQUEST(current->object);
    struct stat st;
    if (fd >= 0 && !fstat(fd, &st)) {
        GInputStream *stream = head ? g_memory_input_stream_new() : g_unix_input_stream_new(fd, TRUE);
        if (head || !stream) close(fd);
        if (stream) {
            char *type = g_strndup((const char *)mime, n);
            webkit_uri_scheme_request_finish(r, stream, st.st_size, type);
            g_free(type);
            g_object_unref(stream);
            return;
        }
        fd = -EIO;
    } else if (fd >= 0) {
        close(fd);
        fd = -EIO;
    }
    GError *error = g_error_new_literal(G_IO_ERROR, g_io_error_from_errno(-fd), g_strerror(-fd));
    webkit_uri_scheme_request_finish_error(r, error);
    g_error_free(error);
}

void br_download(uint8_t *dst, size_t n) {
    GdkTexture *t = GDK_TEXTURE(current->object);
    int tw = gdk_texture_get_width(t), th = gdk_texture_get_height(t);
    if (n != (size_t)width * height * 4) return;
    if (tw == (int)width && th == (int)height) {
        gdk_texture_download(t, dst, (size_t)width * 4);
    } else {
        memset(dst, 0, n);
        if (tw <= 0 || th <= 0) return;
        size_t stride = (size_t)tw * 4;
        if (stride * th > scratch_capacity) {
            scratch_capacity = stride * th;
            scratch = g_realloc(scratch, scratch_capacity);
        }
        gdk_texture_download(t, scratch, stride);
        for (int y = 0; y < MIN(th, (int)height); y++)
            memcpy(dst + (size_t)y * width * 4, scratch + y * stride, MIN(stride, width * 4));
    }
    // Cairo ARGB32 is premultiplied BGRA on both Linux targets.
    for (size_t i = 0; i < n; i += 4) {
        unsigned a = dst[i+3];
        if (!a || a == 255) continue;
        for (size_t k = i; k < i+3; k++)
            dst[k] = dst[k] >= a ? 255 : (dst[k] * 255u + a/2) / a;
    }
}

void br_release(void) {
    if (!current) return;
    g_clear_object(&current->object);
    g_clear_pointer(&current->text, g_bytes_unref);
    g_clear_pointer(&current, g_free);
}

void br_destroy(void) {
    if (view) webkit_web_view_stop_loading(view);
    br_release();
    while ((current = g_queue_pop_head(&pending))) {
        if (current->kind == NAVIGATION) br_decide(false);
        if (current->kind == FILE_REQUEST) br_reply(-ECANCELED, false, NULL, 0);
        br_release();
    }
    if (window) gtk_window_destroy(window);
    window = NULL;
    g_clear_object(&view);
    g_clear_pointer(&scratch, g_free);
    g_clear_pointer(&polls, g_free);
    if (context) g_main_context_release(context);
    context = NULL;
}
