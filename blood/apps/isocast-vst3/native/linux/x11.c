// Linux IPlugFrame / IRunLoop and the X11EmbedWindowID parent window.
// XCB has a per-connection error state, so losing the display can close
// the editor without taking down the plugin's audio worker.
#include "bridge.h"
#include <dlfcn.h>
#include <errno.h>
#include <poll.h>
#include <stdlib.h>
#include <sys/eventfd.h>
#include <xcb/xcb.h>

#define XCB_API(X) \
    X(connect) X(connection_has_error) X(disconnect) X(flush) X(get_file_descriptor) \
    X(get_setup) X(setup_roots_iterator) X(screen_next) X(generate_id) \
    X(intern_atom) X(intern_atom_reply) X(create_window_checked) X(request_check) \
    X(change_property) X(configure_window) X(map_window) X(set_input_focus) \
    X(poll_for_event) X(destroy_window)
#define MEMBER(name) __typeof__(&xcb_##name) name;
static struct { XCB_API(MEMBER) } x;
#undef MEMBER

static bool load_xcb(void) {
    static void *lib;
    if (lib) return true;
    void *handle = dlopen("libxcb.so.1", RTLD_NOW | RTLD_LOCAL);
    if (!handle) return problem("VST3 editor requires libxcb.so.1: %s", dlerror());
#define LOAD(name) if (!(x.name = dlsym(handle, "xcb_" #name))) { \
        dlclose(handle); return problem("missing X11 function xcb_" #name); \
    }
    XCB_API(LOAD)
#undef LOAD
    lib = handle;
    return true;
}
#undef XCB_API

typedef struct Registration {
    struct Registration *next;
    _Atomic uint32_t refs;
    _Atomic bool active;
    void *handler;
    int fd; // -1 for timers
    uint64_t interval_ms, due_ns;
} Registration;

typedef struct {
    Object object;
    const RunLoop *loop;
    Registration *handlers;
    bool detached;
    void *view;
    xcb_connection_t *conn;
    xcb_window_t window;
    xcb_atom_t protocols, delete_window;
    int32_t width, height;
    bool attached, resizing, resizable, close;
} Frame;

static Frame *current;
static const char platform[] = "X11EmbedWindowID";

// Both interfaces share the frame's reference count and FUnknown identity.
// A plugin can retain either interface after the window is closed.
static Frame *frame_of(void *loop) {
    return (Frame *)((uint8_t *)loop - offsetof(Frame, loop));
}
static Result frame_query(void *p, const UID iid, void **out) {
    if (!out || !iid) return INVALID;
    if (!same(iid, IRunLoop)) return object_query(p, iid, out);
    *out = &((Frame *)p)->loop;
    object_retain(p);
    return OK;
}
static Result loop_query(void *p, const UID iid, void **out) { return frame_query(frame_of(p), iid, out); }
static uint32_t loop_retain(void *p) { return object_retain(frame_of(p)); }
static uint32_t loop_release(void *p) { return object_release(frame_of(p)); }

// Registration can run on plugin threads. A poll snapshot pins entries
// without calling any plugin method (even addRef or release) under the lock.
static Lock registrations = LOCK_INIT;
static void unpin(Registration *r) {
    if (atomic_fetch_sub(&r->refs, 1) == 1) {
        drop(r->handler);
        free(r);
    }
}

static void release_list(Registration *r) {
    while (r) {
        Registration *next = r->next;
        unpin(r);
        r = next;
    }
}

static uint64_t deadline(uint64_t now, uint64_t ms) {
    return ms > (UINT64_MAX - now) / 1000000 ? UINT64_MAX : now + ms * 1000000;
}

static Result add(Frame *f, void *handler, int fd, uint64_t ms) {
    if (!handler) return INVALID;
    Registration *r = calloc(1, sizeof *r);
    if (!r) return NO_MEMORY;
    r->refs = 1;
    r->active = true;
    r->fd = fd;
    r->interval_ms = ms;
    if (ms) r->due_ns = deadline(monotonic_ns(), ms);
    r->handler = handler;
    VT(Unknown,handler)->retain(handler);
    lock(&registrations);
    Registration **at = &f->handlers;
    while (*at && ((*at)->handler != handler || (*at)->fd != fd)) at = &(*at)->next;
    bool ok = !*at && !f->detached;
    if (ok) *at = r;
    unlock(&registrations);
    if (!ok) { unpin(r); return REFUSED; }
    wake_main();
    return OK;
}

// Unregister all descriptors for a handler, or just the stale registration
// seen by poll (the callback may have already reused its descriptor number).
static Result remove_handlers(Frame *f, void *handler, bool timer, Registration *stale) {
    Registration *removed = NULL;
    lock(&registrations);
    for (Registration **at = &f->handlers; *at;) {
        Registration *r = *at;
        if (stale ? r == stale : r->handler == handler && (r->fd < 0) == timer) {
            *at = r->next;
            r->active = false;
            r->next = removed;
            removed = r;
        } else {
            at = &r->next;
        }
    }
    unlock(&registrations);
    if (!removed) return REFUSED;
    release_list(removed);
    wake_main();
    return OK;
}

static Result register_fd(void *p, void *h, int fd) {
    return fd < 0 ? INVALID : add(frame_of(p), h, fd, 0);
}
static Result unregister_fd(void *p, void *h) { return remove_handlers(frame_of(p), h, false, NULL); }
static Result register_timer(void *p, void *h, uint64_t ms) { return add(frame_of(p), h, -1, ms ? ms : 1); }
static Result unregister_timer(void *p, void *h) { return remove_handlers(frame_of(p), h, true, NULL); }

static xcb_atom_t atom(Frame *f, const char *name) {
    xcb_intern_atom_cookie_t cookie = x.intern_atom(f->conn, 0, strlen(name), name);
    xcb_intern_atom_reply_t *reply = x.intern_atom_reply(f->conn, cookie, NULL);
    if (!reply) return XCB_NONE;
    xcb_atom_t id = reply->atom;
    free(reply);
    return id;
}

static void hints(Frame *f, int32_t w, int32_t h) {
    if (f->resizable) return;
    // ICCCM WM_SIZE_HINTS: PMinSize | PMaxSize, both equal to the view.
    uint32_t data[18] = { [0] = (1 << 4) | (1 << 5), [5] = w, h, w, h };
    x.change_property(f->conn, XCB_PROP_MODE_REPLACE, f->window, XCB_ATOM_WM_NORMAL_HINTS,
                      XCB_ATOM_WM_SIZE_HINTS, 32, 18, data);
}

static bool window_new(Frame *f, const uint8_t *title, size_t len) {
    int screen = 0;
    xcb_connection_t *c = f->conn = x.connect(NULL, &screen);
    if (!c || x.connection_has_error(c)) return problem("cannot open DISPLAY for VST3 editor (X11 or XWayland required)");
    xcb_screen_iterator_t iter = x.setup_roots_iterator(x.get_setup(c));
    while (screen-- > 0 && iter.rem) x.screen_next(&iter);
    if (!iter.rem) return problem("invalid X11 screen for VST3 editor");
    f->protocols = atom(f, "WM_PROTOCOLS");
    f->delete_window = atom(f, "WM_DELETE_WINDOW");
    xcb_atom_t utf8 = atom(f, "UTF8_STRING"), net_name = atom(f, "_NET_WM_NAME");
    if (!f->protocols || !f->delete_window || !utf8 || !net_name) return problem("cannot create VST3 editor atoms");
    xcb_window_t id = x.generate_id(c);
    uint32_t mask = XCB_EVENT_MASK_STRUCTURE_NOTIFY;
    xcb_void_cookie_t create = x.create_window_checked(c, XCB_COPY_FROM_PARENT, id, iter.data->root,
        0, 0, f->width, f->height, 0, XCB_WINDOW_CLASS_INPUT_OUTPUT, iter.data->root_visual, XCB_CW_EVENT_MASK, &mask);
    // The plugin may use a different connection to embed a child immediately.
    xcb_generic_error_t *error = x.request_check(c, create);
    if (error || x.connection_has_error(c)) { free(error); return problem("cannot create X11 parent for VST3 editor"); }
    f->window = id;
    static const char name[] = "isocast-vst3\0Isocast";
    x.change_property(c, XCB_PROP_MODE_REPLACE, id, f->protocols, XCB_ATOM_ATOM, 32, 1, &f->delete_window);
    x.change_property(c, XCB_PROP_MODE_REPLACE, id, XCB_ATOM_WM_NAME, XCB_ATOM_STRING, 8, len, title);
    x.change_property(c, XCB_PROP_MODE_REPLACE, id, net_name, utf8, 8, len, title);
    x.change_property(c, XCB_PROP_MODE_REPLACE, id, XCB_ATOM_WM_CLASS, XCB_ATOM_STRING, 8, sizeof name, name);
    hints(f, f->width, f->height);
    return x.flush(c) > 0 || problem("cannot initialize VST3 editor window");
}

static bool dimensions(ViewRect r, int32_t *w, int32_t *h) {
    int64_t width = (int64_t)r.right - r.left, height = (int64_t)r.bottom - r.top;
    if (width < 1 || width > 8192 || height < 1 || height > 8192) return false;
    *w = (int32_t)width;
    *h = (int32_t)height;
    return true;
}

static Result resize(void *p, void *view, ViewRect *r) {
    Frame *f = p;
    int32_t w, h;
    if (!main_thread() || !r) return INVALID;
    if (f != current) return REFUSED;
    if (view != f->view || !dimensions(*r, &w, &h)) return INVALID;
    if (f->resizing) return REFUSED;
    // setFrame can request a size before the native parent exists.
    if (f->window) {
        hints(f, w, h);
        uint32_t size[] = { w, h };
        x.configure_window(f->conn, f->window, XCB_CONFIG_WINDOW_WIDTH | XCB_CONFIG_WINDOW_HEIGHT, size);
        if (x.flush(f->conn) <= 0) return REFUSED;
    }
    f->width = w;
    f->height = h;
    f->resizing = true;
    Result result = VT(PlugView,view)->on_size(view, r);
    f->resizing = false;
    return result;
}

static bool events(Frame *f) {
    bool handled = false;
    for (int i = 0; i < 128; ++i) {
        xcb_generic_event_t *event = x.poll_for_event(f->conn);
        if (!event) break;
        handled = true;
        switch (event->response_type & 0x7f) {
            case XCB_CLIENT_MESSAGE: {
                xcb_client_message_event_t *e = (void *)event;
                if (e->window == f->window && e->type == f->protocols && e->format == 32 &&
                    e->data.data32[0] == f->delete_window) f->close = true;
                break;
            }
            case XCB_DESTROY_NOTIFY:
                if (((xcb_destroy_notify_event_t *)event)->window == f->window) f->close = true;
                break;
            case XCB_CONFIGURE_NOTIFY: {
                xcb_configure_notify_event_t *e = (void *)event;
                ViewRect r = { 0, 0, e->width, e->height };
                if (e->window == f->window && !f->resizing && (e->width != f->width || e->height != f->height)
                    && dimensions(r, &f->width, &f->height)) {
                    f->resizing = true;
                    VT(PlugView,f->view)->on_size(f->view, &r);
                    f->resizing = false;
                }
                break;
            }
        }
        free(event);
    }
    if (x.connection_has_error(f->conn)) f->close = true;
    return handled || f->close;
}

bool v3_close_requested(void) { return current && current->close; }

void v3_close_editor(void) {
    Frame *f = current;
    if (!f) return;
    if (f->attached) VT(PlugView,f->view)->remove(f->view);
    VT(PlugView,f->view)->frame(f->view, NULL);
    current = NULL;
    lock(&registrations);
    f->detached = true;
    Registration *list = f->handlers;
    f->handlers = NULL;
    unlock(&registrations);
    release_list(list);
    drop(f->view);
    if (f->window) x.destroy_window(f->conn, f->window);
    if (f->conn) x.disconnect(f->conn);
    drop(f);
}

static bool attach(const uint8_t *title, size_t len) {
    static const PlugFrame vt = { { frame_query, object_retain, object_release }, resize };
    static const RunLoop loop = { { loop_query, loop_retain, loop_release },
        register_fd, unregister_fd, register_timer, unregister_timer };
    if (!has_controller()) return problem("this VST3 plugin does not provide a native editor window");
    const char *display = getenv("DISPLAY");
    if (!display || !*display) return problem("VST3 editor requires DISPLAY (X11 or XWayland)");
    void *view = editor_view();
    if (!view) return problem("this VST3 plugin does not provide a native editor window");
    if (VT(PlugView,view)->supported(view, platform)) {
        drop(view);
        return problem("the VST3 editor does not support this window system");
    }
    if (!load_xcb()) { drop(view); return false; }
    Frame *f = calloc(1, sizeof *f);
    if (!f) { drop(view); return problem("cannot allocate VST3 editor"); }
    current = f;
    f->object = (Object)OBJECT(vt, IPlugFrame);
    f->object.destroy = free;
    f->loop = &loop;
    f->view = view;
    f->width = 640;
    f->height = 480;
    f->resizable = VT(PlugView,view)->resizable(view) == OK;
    Result code = VT(PlugView,view)->frame(view, f);
    if (code) return problem("VST3 editor.setFrame failed (%d)", code);
    ViewRect r = {0};
    if (!VT(PlugView,view)->size(view, &r)) dimensions(r, &f->width, &f->height);
    if (!window_new(f, title, len)) return false;
    code = VT(PlugView,view)->attach(view, (void *)(uintptr_t)f->window, platform);
    if (code) return problem("VST3 editor.attached failed (%d)", code);
    f->attached = true;
    return true;
}

bool v3_open_editor(const uint8_t *title, size_t len, int32_t *size, size_t n) {
    if (n != 2) return false;
    bool refocus = current != NULL;
    if (!refocus && !attach(title, len)) { v3_close_editor(); return false; }
    Frame *f = current;
    uint32_t above = XCB_STACK_MODE_ABOVE;
    x.map_window(f->conn, f->window);
    x.configure_window(f->conn, f->window, XCB_CONFIG_WINDOW_STACK_MODE, &above);
    x.set_input_focus(f->conn, XCB_INPUT_FOCUS_PARENT, f->window, XCB_CURRENT_TIME);
    if (x.flush(f->conn) <= 0) {
        // Blood must see a close request for an already open editor so
        // it can send the final state and editor_closed event.
        if (refocus) f->close = true;
        else v3_close_editor();
        return problem("cannot focus VST3 editor window");
    }
    size[0] = f->width;
    size[1] = f->height;
    return true;
}

// Include the control socket even for partial frames. No XCB calls or heap
// allocations on the headless path. Each wait owns a stable handler snapshot.
bool poll_editor(int control, int wake, uint32_t ms) {
    Frame *f = current;
    struct pollfd base[] = { {control, POLLIN, 0}, {wake, POLLIN, 0}, {-1, POLLIN, 0} };
    struct pollfd *fds = base;
    Registration **items = NULL;
    size_t n = 0;
    if (f) {
        // A synchronous X11 reply can have buffered events in the library.
        if (events(f)) ms = 0;
        base[2].fd = x.get_file_descriptor(f->conn);
        lock(&registrations);
        for (Registration *r = f->handlers; r; r = r->next) ++n;
        if (n) {
            fds = calloc(3 + n, sizeof *fds);
            items = calloc(n, sizeof *items);
            if (!fds || !items) {
                unlock(&registrations);
                free(fds);
                free(items);
                return false;
            }
            memcpy(fds, base, sizeof base);
            uint64_t now = monotonic_ns();
            size_t i = 0;
            for (Registration *r = f->handlers; r; r = r->next) {
                atomic_fetch_add(&r->refs, 1);
                items[i] = r;
                fds[3 + i++] = (struct pollfd){ r->fd, POLLIN, 0 };
                if (r->fd < 0) {
                    uint64_t left = r->due_ns > now ? r->due_ns - now : 0;
                    if (left < (uint64_t)ms * 1000000) ms = (left + 999999) / 1000000;
                }
            }
        }
        unlock(&registrations);
    }
    int ready = poll(fds, 3 + n, (int)ms);
    bool ok = ready >= 0 || errno == EINTR;
    if (ready > 0 && fds[1].revents) {
        eventfd_t value;
        while (eventfd_read(wake, &value) && errno == EINTR) {}
    }
    if (ready > 0 && f && fds[2].revents) events(f);
    if (!n) return ok;
    for (size_t i = 0; i < n; ++i) {
        Registration *r = items[i];
        short flags = fds[3 + i].revents;
        if (!r->active || r->fd < 0 || ready <= 0) continue;
        if (flags & POLLIN) VT(EventHandler,r->handler)->on_fd(r->handler, r->fd);
        if (flags & (POLLHUP | POLLERR | POLLNVAL)) remove_handlers(f, NULL, false, r);
    }
    uint64_t now = monotonic_ns();
    for (size_t i = 0; i < n; ++i) {
        Registration *r = items[i];
        if (ok && r->active && r->fd < 0 && r->due_ns <= now) {
            r->due_ns = deadline(now, r->interval_ms);
            VT(TimerHandler,r->handler)->on_timer(r->handler);
        }
        unpin(r);
    }
    free(fds);
    free(items);
    return ok;
}
