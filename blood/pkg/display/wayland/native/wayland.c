#define _GNU_SOURCE
#include "../../../frame/dmabuf/include/blood_dmabuf.h"
#include <dlfcn.h>
#include <errno.h>
#include <limits.h>
#include <poll.h>
#include <pthread.h>
#include <stdlib.h>
#include <string.h>
#include <sys/mman.h>
#include <sys/socket.h>
#include <sys/un.h>
#include <time.h>
#include <unistd.h>
#include "protocol.h"

enum { INVALID = -1, BAD_CONFIG = -2, MISSING = -3, DISABLED = -4, OVERFLOW = -5 };
enum { WINDOWS = 16, OUTPUTS = 64, EVENTS = 64, LEASES = 64, FORMATS = 256, BUFFERS = 3 };
enum { ADDED = 1, REMOVED = 2, CHANGED = 3, CLOSED = 5, RELEASED = 6 };
enum { LIVE, BLACKOUT, CLEAR, FREEZE };
enum { PAUSE, RUN, RUN_WHILE_CAPTURED };
enum { DRM_XR24 = 0x34325258 };
#define IMPLICIT_MODIFIER UINT64_C(0x00ffffffffffffff)
#define SECOND UINT64_C(1000000000)

static Wayland api;
static pthread_once_t once = PTHREAD_ONCE_INIT;
static pthread_mutex_t mutex = PTHREAD_MUTEX_INITIALIZER;

static void load(void) {
    void *lib = dlopen("libwayland-client.so.0", RTLD_LAZY | RTLD_LOCAL);
    if (!lib) return;
    Wayland a = {0};
#define GET(member, symbol) do { \
    void *addr = dlsym(lib, "wl_" #symbol); \
    if (!addr) { dlclose(lib); return; } \
    memcpy(&a.member, &addr, sizeof(addr)); \
} while (0)
    GET(connect_fd, display_connect_to_fd);
    GET(disconnect, display_disconnect);
    GET(fd, display_get_fd);
    GET(dispatch, display_dispatch_pending);
    GET(prepare, display_prepare_read);
    GET(read, display_read_events);
    GET(cancel, display_cancel_read);
    GET(flush, display_flush);
    GET(marshal, proxy_marshal_flags);
    GET(listen, proxy_add_listener);
    GET(destroy, proxy_destroy);
    GET(version, proxy_get_version);
    GET(registry, registry_interface);
    GET(callback, callback_interface);
    GET(compositor, compositor_interface);
    GET(surface, surface_interface);
    GET(output, output_interface);
    GET(shm, shm_interface);
    GET(pool, shm_pool_interface);
    GET(buffer, buffer_interface);
#undef GET
    surface_types[1] = a.surface;
    output_types[0] = a.output;
    buffer_types[0] = a.buffer;
    api = a;
}

typedef struct {
    uint32_t id, mirror, width, height, num, den, scale, flags, length;
    int32_t x, y;
    uint8_t name[256];
} Screen;
typedef struct { uint64_t token; uint32_t kind, flags; Screen screen; } Event;
typedef struct Window Window;
typedef struct {
    Window *window;
    Proxy *proxy;
    Screen data;
    bool announced, named;
} Monitor;
typedef struct { uint32_t code; uint64_t modifier; } Format;
typedef struct {
    Proxy *proxy;
    uint8_t *map;
    size_t bytes;
    uint32_t width, height, format;
    bool busy;
} Shm;
typedef struct {
    Window *window;
    const BloodDmaSurface *source;
    Proxy *params, *buffer;
    uint64_t token, epoch, sequence;
    unsigned color;
    bool ready;
} Lease;

struct Window {
    Display *display;
    Proxy *registry, *compositor, *wm, *shm, *dma, *surface, *shell, *top, *sync, *frame;
    uint64_t key, minimum, front_epoch, period, deadline, serial, committed;
    uint32_t width, height, policy, mode;
    bool configured, captured, alpha, active, front, closed, notified, dead, blocked, overflow;
    Monitor monitors[OUTPUTS];
    Format formats[FORMATS];
    unsigned format_count, head, count, importing;
    Event events[EVENTS];
    Lease leases[LEASES];
    Shm buffers[BUFFERS], solids[2];
};

static Window *windows[WINDOWS];
static uint32_t generation;

static uint64_t now(void) {
    struct timespec t;
    clock_gettime(CLOCK_MONOTONIC, &t);
    return (uint64_t)t.tv_sec * SECOND + (uint64_t)t.tv_nsec;
}

static int rate(Window *w, uint64_t num, uint64_t den) {
    if ((!num) != (!den) || den > UINT64_MAX / SECOND) return BAD_CONFIG;
    uint64_t span = den * SECOND;
    w->period = num ? span / num + (span % num != 0) : 0;
    w->deadline = 0;
    return 0;
}

static void local_drop(Proxy *p) { if (p) api.destroy(p); }

static void destroy(Proxy *p, uint32_t opcode) {
    api.marshal(p, opcode, NULL, api.version(p), DESTROY_PROXY);
}

static bool observe(Proxy *p, Listener *callbacks, void *data) {
    return p && api.listen(p, callbacks, data) == 0;
}

/* Each output has a private display and one reader. Avoid blocking connect
 * when a stopped server's accept queue fills. Respect absolute socket names. */
static Display *connect_socket(void) {
    const char *name = getenv("WAYLAND_DISPLAY");
    if (!name || !*name) name = "wayland-0";
    struct sockaddr_un addr = {.sun_family = AF_UNIX};
    size_t at = 0;
    if (*name != '/') {
        const char *dir = getenv("XDG_RUNTIME_DIR");
        if (!dir || *dir != '/') return NULL;
        at = strlen(dir);
        if (at + 1 >= sizeof(addr.sun_path)) return NULL;
        memcpy(addr.sun_path, dir, at);
        addr.sun_path[at++] = '/';
    }
    size_t n = strlen(name);
    if (n >= sizeof(addr.sun_path) - at) return NULL;
    memcpy(addr.sun_path + at, name, n + 1);
    int fd = socket(AF_UNIX, SOCK_NONBLOCK | SOCK_CLOEXEC | SOCK_STREAM, 0);
    if (fd < 0) return NULL;
    if (connect(fd, (struct sockaddr *)&addr, sizeof(addr))) { close(fd); return NULL; }
    return api.connect_fd(fd);
}

static void flush(Window *w) {
    if (w->dead) return;
    w->blocked = api.flush(w->display) < 0;
    if (w->blocked && errno != EAGAIN && errno != EINTR) w->closed = w->dead = true;
}

/* No dispatch/roundtrip calls that can wait indefinitely. Every successful
 * prepare is paired with read or cancel, including timeout and signal paths. */
static void pump(Window *w, int timeout) {
    if (w->dead) return;
    Display *d = w->display;
    if (api.dispatch(d) < 0) goto error;
    flush(w);
    if (w->dead || api.prepare(d) < 0) return;
    struct pollfd fd = {api.fd(d), POLLIN | (w->blocked ? POLLOUT : 0), 0};
    int rc = poll(&fd, 1, timeout);
    if (rc > 0 && (fd.revents & POLLIN)) {
        if (api.read(d) < 0 || api.dispatch(d) < 0) goto error;
    } else {
        int e = errno;
        api.cancel(d);
        if (rc < 0 && e != EINTR) goto error;
    }
    if (fd.revents & (POLLERR | POLLHUP | POLLNVAL)) goto error;
    flush(w);
    return;
error:
    w->closed = w->dead = true;
}

static void done(void *data, Proxy *p, uint32_t serial) {
    (void)serial;
    Window *w = data;
    if (p == w->sync) w->sync = NULL;
    if (p == w->frame) w->frame = NULL;
    api.destroy(p);
}
static Listener callback[] = {(Listener)done};

/* Initial globals and configure are the only waits on the open path. */
static bool wait_until(Window *w, bool configure, uint64_t limit) {
    if (!configure) {
        w->sync = api.marshal((Proxy *)w->display, DISPLAY_SYNC, api.callback, 1, 0, NULL);
        if (!observe(w->sync, callback, w)) return false;
    }
    while (!w->closed && (configure ? !w->configured : w->sync != NULL)) {
        uint64_t t = now();
        if (t >= limit) return false;
        pump(w, (int)((limit - t) / 1000000 + 1));
    }
    return !w->closed;
}

static void emit(Window *w, unsigned kind, Screen row) {
    if (!w->active) return;
    if (w->count == EVENTS) { w->overflow = true; return; }
    w->events[(w->head + w->count++) % EVENTS] = (Event){.kind = kind, .screen = row};
}

static void monitor_done(void *data, Proxy *p) {
    (void)p;
    Monitor *m = data;
    if (!m->data.width || !m->data.height) return;
    emit(m->window, m->announced ? CHANGED : ADDED, m->data);
    m->announced = true;
}

static void label(Monitor *m, const char *name) {
    if (!name || !*name) return;
    size_t n = strnlen(name, sizeof(m->data.name));
    memcpy(m->data.name, name, n);
    m->data.length = (uint32_t)n;
}

static void geometry(void *data, Proxy *p, int32_t x, int32_t y, int32_t mm_w, int32_t mm_h,
                     int32_t subpixel, const char *make, const char *model, int32_t transform) {
    (void)mm_w; (void)mm_h; (void)subpixel; (void)make; (void)transform;
    Monitor *m = data;
    m->data.x = x;
    m->data.y = y;
    if (!m->named) label(m, model);
    if (api.version(p) == 1) monitor_done(data, p);
}

static void mode(void *data, Proxy *p, uint32_t flags, int32_t x, int32_t y, int32_t hz) {
    Monitor *m = data;
    if (!(flags & MODE_CURRENT) || x <= 0 || y <= 0) return;
    m->data.width = (uint32_t)x;
    m->data.height = (uint32_t)y;
    m->data.num = hz > 0 ? (uint32_t)hz : 60000;
    m->data.den = 1000;
    if (api.version(p) == 1) monitor_done(data, p);
}

static void scale(void *data, Proxy *p, int32_t factor) {
    (void)p;
    Monitor *m = data;
    if (factor > 0 && factor <= INT_MAX / 1000) m->data.scale = (uint32_t)factor * 1000;
}

static void name(void *data, Proxy *p, const char *text) {
    (void)p;
    Monitor *m = data;
    label(m, text);
    m->named = true;
}

static void description(void *data, Proxy *p, const char *text) {
    (void)data; (void)p; (void)text;
}

static Listener output_events[] = {
    (Listener)geometry, (Listener)mode, (Listener)monitor_done,
    (Listener)scale, (Listener)name, (Listener)description
};

static void ping(void *data, Proxy *p, uint32_t serial) {
    (void)data;
    api.marshal(p, WM_PONG, NULL, 1, 0, serial);
}
static Listener ping_events[] = {(Listener)ping};

static void modifier(void *data, Proxy *p, uint32_t code, uint32_t hi, uint32_t lo) {
    (void)p;
    Window *w = data;
    if (code != BLOOD_DRM_AR24 && code != DRM_XR24 && code != BLOOD_DRM_NV12) return;
    if (w->format_count < FORMATS)
        w->formats[w->format_count++] = (Format){code, ((uint64_t)hi << 32) | lo};
}

static void format(void *data, Proxy *p, uint32_t code) {
    modifier(data, p, code, (uint32_t)(IMPLICIT_MODIFIER >> 32), (uint32_t)IMPLICIT_MODIFIER);
}
static Listener formats[] = {(Listener)format, (Listener)modifier};

static Proxy *bind_global(Proxy *registry, uint32_t id, const Interface *type, uint32_t v) {
    return api.marshal(registry, REGISTRY_BIND, type, v, 0, id, type->name, v, NULL);
}

static void global(void *data, Proxy *registry, uint32_t id, const char *type, uint32_t v) {
    Window *w = data;
    if (!strcmp(type, "wl_compositor") && !w->compositor)
        w->compositor = bind_global(registry, id, api.compositor, 1);
    else if (!strcmp(type, "wl_shm") && !w->shm)
        w->shm = bind_global(registry, id, api.shm, 1);
    else if (!strcmp(type, wm_base.name) && !w->wm) {
        w->wm = bind_global(registry, id, &wm_base, 1);
        if (!observe(w->wm, ping_events, w)) w->closed = true;
    } else if (!strcmp(type, dmabuf.name) && !w->dma) {
        w->dma = bind_global(registry, id, &dmabuf, v > 3 ? 3 : v);
        if (!observe(w->dma, formats, w)) w->closed = true;
    } else if (!strcmp(type, "wl_output")) {
        for (unsigned i = 0; i < OUTPUTS; ++i) {
            Monitor *m = &w->monitors[i];
            if (m->proxy) continue;
            m->window = w;
            m->data = (Screen){.id = id, .scale = 1000};
            m->proxy = bind_global(registry, id, api.output, v > 4 ? 4 : v);
            if (!observe(m->proxy, output_events, m)) w->closed = true;
            return;
        }
        w->overflow = true;
    }
}

static void removed(void *data, Proxy *registry, uint32_t id) {
    (void)registry;
    Window *w = data;
    for (unsigned i = 0; i < OUTPUTS; ++i) {
        Monitor *m = &w->monitors[i];
        if (!m->proxy || m->data.id != id) continue;
        if (m->announced) emit(w, REMOVED, m->data);
        if (api.version(m->proxy) >= 3) destroy(m->proxy, 0);
        else api.destroy(m->proxy);
        *m = (Monitor){0};
        return;
    }
}
static Listener registry_events[] = {(Listener)global, (Listener)removed};

static void configure(void *data, Proxy *p, uint32_t serial) {
    Window *w = data;
    api.marshal(p, ACK_CONFIGURE, NULL, 1, 0, serial);
    w->configured = true;
}
static Listener configure_events[] = {(Listener)configure};

static void resize(void *data, Proxy *p, int32_t x, int32_t y, void *states) {
    (void)p; (void)states;
    Window *w = data;
    if (x > 0 && x <= 16384) w->width = (uint32_t)x;
    if (y > 0 && y <= 16384) w->height = (uint32_t)y;
}

static void closing(void *data, Proxy *p) {
    (void)p;
    Window *w = data;
    w->closed = true;
}
static Listener window_events[] = {(Listener)resize, (Listener)closing};

static int discover(Window *w, uint64_t limit) {
    pthread_once(&once, load);
    if (!api.connect_fd || !(w->display = connect_socket())) return DISABLED;
    w->registry = api.marshal((Proxy *)w->display, DISPLAY_REGISTRY, api.registry, 1, 0, NULL);
    if (!observe(w->registry, registry_events, w) ||
        !wait_until(w, false, limit) || !wait_until(w, false, limit)) return DISABLED;
    return w->overflow ? OVERFLOW : 0;
}

static int create_window(Window *w, uint32_t target, bool fullscreen, const char *title, uint64_t limit) {
    if (!w->compositor || !w->wm || !w->shm) return DISABLED;
    Proxy *output = NULL;
    if (target) {
        for (unsigned i = 0; i < OUTPUTS; ++i)
            if (w->monitors[i].data.id == target) output = w->monitors[i].proxy;
        if (!output) return MISSING;
    }
    w->surface = api.marshal(w->compositor, CREATE_SURFACE, api.surface, 1, 0, NULL);
    if (!w->surface) return DISABLED;
    w->shell = api.marshal(w->wm, WM_GET_SURFACE, &xdg_surface, 1, 0, NULL, w->surface);
    if (!observe(w->shell, configure_events, w)) return DISABLED;
    w->top = api.marshal(w->shell, GET_TOPLEVEL, &toplevel, 1, 0, NULL);
    if (!observe(w->top, window_events, w)) return DISABLED;
    api.marshal(w->top, TOP_TITLE, NULL, 1, 0, title);
    if (fullscreen) api.marshal(w->top, TOP_FULLSCREEN, NULL, 1, 0, output);
    w->active = true;
    api.marshal(w->surface, SURFACE_COMMIT, NULL, 1, 0);
    return wait_until(w, true, limit) ? 0 : DISABLED;
}

static bool throttled(const Window *w) {
    return w->policy == PAUSE || (w->policy == RUN_WHILE_CAPTURED && !w->captured);
}

static void cancel_frame(Window *w) {
    local_drop(w->frame);
    w->frame = NULL;
}

static bool attach(Window *w, Proxy *buffer, bool picture, uint64_t epoch, uint64_t sequence) {
    if (picture && throttled(w)) {
        if (w->frame) return false;
        w->frame = api.marshal(w->surface, SURFACE_FRAME, api.callback, 1, 0, NULL);
        if (!observe(w->frame, callback, w)) { cancel_frame(w); return false; }
    }
    api.marshal(w->surface, SURFACE_ATTACH, NULL, 1, 0, buffer, 0, 0);
    api.marshal(w->surface, SURFACE_DAMAGE, NULL, 1, 0, 0, 0, INT_MAX, INT_MAX);
    api.marshal(w->surface, SURFACE_COMMIT, NULL, 1, 0);
    w->committed = sequence;
    w->front = picture;
    w->front_epoch = epoch;
    flush(w);
    return true;
}

static void available(void *data, Proxy *p) {
    Shm *b = data;
    if (p == b->proxy) b->busy = false;
}
static Listener shm_events[] = {(Listener)available};

static void dispose(Shm *b, bool disconnecting) {
    if (b->proxy) {
        if (disconnecting) local_drop(b->proxy);
        else destroy(b->proxy, 0);
    }
    if (b->map) munmap(b->map, b->bytes);
    *b = (Shm){0};
}

static bool allocate(Window *w, Shm *b, uint32_t x, uint32_t y, uint32_t format, bool solid) {
    if (b->proxy && b->width == x && b->height == y && b->format == format) return true;
    dispose(b, false);
    size_t bytes = (size_t)x * y * 4;
    if (!bytes || bytes > INT_MAX) return false;
    int fd = memfd_create("wayland-frame", MFD_CLOEXEC);
    if (fd < 0) return false;
    if (ftruncate(fd, (off_t)bytes)) { close(fd); return false; }
    if (!solid) {
        void *p = mmap(NULL, bytes, PROT_READ | PROT_WRITE, MAP_SHARED, fd, 0);
        if (p == MAP_FAILED) { close(fd); return false; }
        b->map = p;
        b->bytes = bytes;
    }
    Proxy *pool = api.marshal(w->shm, SHM_CREATE_POOL, api.pool, 1, 0, NULL, fd, (int)bytes);
    close(fd);
    if (!pool) { dispose(b, false); return false; }
    b->proxy = api.marshal(pool, POOL_CREATE_BUFFER, api.buffer, 1, 0,
                           NULL, 0, (int)x, (int)y, (int)(x * 4), format);
    destroy(pool, POOL_DESTROY);
    if (!observe(b->proxy, shm_events, b)) { dispose(b, false); return false; }
    b->width = x;
    b->height = y;
    b->format = format;
    return true;
}

/* Zero-filled immutable memfds: opaque black with XRGB, transparent black
 * with ARGB. Never wait behind a busy video buffer for a privacy cut. */
static int solid(Window *w, bool clear) {
    Shm *b = &w->solids[clear ? 1 : 0];
    if (!allocate(w, b, w->width, w->height, clear ? ARGB8888 : XRGB8888, true)) return OVERFLOW;
    cancel_frame(w);
    if (!attach(w, b->proxy, false, 0, ++w->serial)) return DISABLED;
    b->busy = true;
    return w->dead ? DISABLED : 0;
}

static uint8_t clamp8(int v) { return (uint8_t)(v < 0 ? 0 : v > 255 ? 255 : v); }

/* Limited/full 8-bit NV12, selected matrix. Only linear planes can be read
 * on the CPU; never reinterpret tiled modifiers or opaque GPU handles. */
static bool copy_image(const BloodDmaSurface *v, uint8_t *dst, unsigned color) {
    const BloodDmaImport *im = &v->image;
    const uint8_t *a = blood_dmabuf_map_read(v, 0);
    if (!a) return false;
    const uint8_t *b = NULL;
    bool ok = true;
    if (im->fourcc == BLOOD_DRM_NV12) {
        b = blood_dmabuf_map_read(v, 1);
        if (!b) ok = false;
    }
    static const int coeff[][4] = {
        {459, 55, 136, 541}, {403, 48, 120, 475},
        {409, 100, 208, 516}, {359, 88, 183, 454},
        {430, 48, 167, 548}, {377, 42, 146, 482}
    };
    const int *k = coeff[color];
    for (uint32_t y = 0; ok && y < im->height; ++y) {
        const uint8_t *src = a + im->planes[0].offset + (size_t)y * im->planes[0].stride;
        if (!b) {
            memcpy(dst, src, im->width * 4);
            dst += im->width * 4;
            continue;
        }
        const uint8_t *uv = b + im->planes[1].offset + (size_t)(y / 2) * im->planes[1].stride;
        for (uint32_t x = 0; x < im->width; ++x) {
            int luma = ((color & 1) ? 256 * src[x] : 298 * (src[x] - 16)) + 128;
            int u = uv[x & ~1u] - 128, r = uv[x | 1u] - 128;
            *dst++ = clamp8((luma + k[3] * u) >> 8);
            *dst++ = clamp8((luma - k[1] * u - k[2] * r) >> 8);
            *dst++ = clamp8((luma + k[0] * r) >> 8);
            *dst++ = 255;
        }
    }
    if (b && blood_dmabuf_unmap_read(v, 1, b)) ok = false;
    if (blood_dmabuf_unmap_read(v, 0, a)) ok = false;
    return ok;
}

static void complete(Lease *l) {
    if (l->source) blood_dmabuf_release(l->source);
    l->source = NULL;
    l->ready = true;
}

static int copy_and_attach(Lease *l) {
    Window *w = l->window;
    const BloodDmaImport *im = &l->source->image;
    for (unsigned i = 0; i < BUFFERS; ++i) {
        Shm *b = &w->buffers[i];
        if (b->busy) continue;
        if (!allocate(w, b, im->width, im->height, w->alpha ? ARGB8888 : XRGB8888, false)) return OVERFLOW;
        if (!copy_image(l->source, b->map, l->color)) return BAD_CONFIG;
        if (!attach(w, b->proxy, true, l->epoch, l->sequence)) return 0;
        b->busy = true;
        /* This buffer owns its pixels. Only its wl_buffer.release permits
         * a subsequent write; the source token can be returned immediately. */
        complete(l);
        return 1;
    }
    return 0;
}

static void released(void *data, Proxy *p) {
    Lease *l = data;
    destroy(p, 0);
    l->buffer = NULL;
    complete(l);
}
static Listener dma_release[] = {(Listener)released};

static bool current(Lease *l) {
    Window *w = l->window;
    return !w->closed && w->mode == LIVE && l->sequence > w->committed && l->epoch >= w->minimum;
}

static void created(void *data, Proxy *p, Proxy *buffer) {
    Lease *l = data;
    Window *w = l->window;
    destroy(p, 0);
    l->params = NULL;
    --w->importing;
    if (current(l) && observe(buffer, dma_release, l) &&
        attach(w, buffer, true, l->epoch, l->sequence)) {
        l->buffer = buffer;
        return;
    }
    if (buffer) destroy(buffer, 0);
    complete(l);
}

static void failed(void *data, Proxy *p) {
    Lease *l = data;
    destroy(p, 0);
    l->params = NULL;
    --l->window->importing;
    if (!current(l) || copy_and_attach(l) != 1) complete(l);
}
static Listener import_events[] = {(Listener)created, (Listener)failed};

static bool supports(const Window *w, uint32_t code, uint64_t mod) {
    for (unsigned i = 0; i < w->format_count; ++i)
        if (w->formats[i].code == code && w->formats[i].modifier == mod) return true;
    return false;
}

/* Use asynchronous create, never create_immed: import failure is recoverable
 * and a late reply must not replace a newer picture or cross a privacy cut. */
static bool import(Lease *l) {
    Window *w = l->window;
    const BloodDmaImport *im = &l->source->image;
    if (!w->dma || l->source->mapping || !im->count || im->count > 4) return false;
    uint32_t code = im->fourcc;
    uint64_t mod = im->planes[0].modifier;
    for (unsigned i = 0; i < im->count; ++i)
        if (im->planes[i].opaque_size || im->planes[i].modifier != mod) return false;
    /* Prefer XRGB for opaque BGRA storage. Compositors sometimes advertise
     * only ARGB; its bytes already contain the producer's alpha channel. */
    if (code == BLOOD_DRM_AR24 && !w->alpha &&
        (supports(w, DRM_XR24, mod) || (!mod && supports(w, DRM_XR24, IMPLICIT_MODIFIER))))
        code = DRM_XR24;
    if (!supports(w, code, mod)) {
        if (mod || !supports(w, code, IMPLICIT_MODIFIER)) return false;
        mod = IMPLICIT_MODIFIER;
    }
    uint32_t version = api.version(w->dma);
    Proxy *p = api.marshal(w->dma, DMA_PARAMS, &params, version, 0, NULL);
    if (!observe(p, import_events, l)) {
        if (p) destroy(p, 0);
        return false;
    }
    for (unsigned i = 0; i < im->count; ++i) {
        BloodDmaPlane plane = im->planes[i];
        api.marshal(p, PARAMS_ADD, NULL, version, 0, plane.fd, i, plane.offset, plane.stride,
                    (uint32_t)(mod >> 32), (uint32_t)mod);
    }
    api.marshal(p, PARAMS_CREATE, NULL, version, 0, (int)im->width, (int)im->height, code, 0u);
    ++w->importing;
    l->params = p;
    flush(w);
    return true;
}

static bool attached_dma(Window *w) {
    for (unsigned i = 0; i < LEASES; ++i) if (w->leases[i].buffer) return true;
    return false;
}

static void disconnect_window(Window *w) {
    if (!w->display) { free(w); return; }
    w->closed = true;
    if (!w->dead && w->surface && attached_dma(w)) {
        attach(w, NULL, false, 0, ++w->serial);
        uint64_t limit = now() + SECOND / 4;
        while (!w->dead && attached_dma(w) && now() < limit) pump(w, 5);
    }
    /* Close the role before its wl_surface, even when the client can
     * terminate the private connection immediately afterwards. */
    if (!w->dead) {
        if (w->top) { destroy(w->top, 0); w->top = NULL; }
        if (w->shell) { destroy(w->shell, 0); w->shell = NULL; }
        if (w->surface) { destroy(w->surface, 0); w->surface = NULL; }
        if (w->wm) { destroy(w->wm, 0); w->wm = NULL; }
        flush(w);
    }
    local_drop(w->frame);
    local_drop(w->sync);
    for (unsigned i = 0; i < LEASES; ++i) {
        local_drop(w->leases[i].params);
        local_drop(w->leases[i].buffer);
    }
    for (unsigned i = 0; i < BUFFERS; ++i) dispose(&w->buffers[i], true);
    for (unsigned i = 0; i < 2; ++i) dispose(&w->solids[i], true);
    for (unsigned i = 0; i < OUTPUTS; ++i) local_drop(w->monitors[i].proxy);
    local_drop(w->top);
    local_drop(w->shell);
    local_drop(w->surface);
    local_drop(w->wm);
    local_drop(w->dma);
    local_drop(w->shm);
    local_drop(w->compositor);
    local_drop(w->registry);
    api.disconnect(w->display);
    for (unsigned i = 0; i < LEASES; ++i) complete(&w->leases[i]);
    free(w);
}

int32_t blood_wl_list_screens(Screen *out, size_t cap) {
    Window *w = calloc(1, sizeof(*w));
    if (!w) return OVERFLOW;
    int rc = discover(w, now() + SECOND);
    if (!rc) {
        for (unsigned i = 0; i < OUTPUTS; ++i) {
            Monitor *m = &w->monitors[i];
            if (!m->announced) continue;
            if (!out || (size_t)rc == cap) { rc = OVERFLOW; break; }
            out[rc++] = m->data;
        }
    }
    disconnect_window(w);
    return rc;
}

int32_t blood_wl_open(uint32_t target, uint32_t width, uint32_t height, uint32_t flags, uint32_t policy,
                      uint64_t minimum, uint64_t num, uint64_t den, const uint8_t *title, size_t bytes,
                      uint64_t *key) {
    if (!width || !height || width > 16384 || height > 16384 || (flags & ~5u) ||
        policy > RUN_WHILE_CAPTURED || !key || bytes > 1024 ||
        (bytes && (!title || memchr(title, 0, bytes)))) return BAD_CONFIG;
    Window *w = calloc(1, sizeof(*w));
    if (!w) return OVERFLOW;
    w->width = width;
    w->height = height;
    w->alpha = (flags & 4) != 0;
    w->minimum = minimum;
    w->policy = policy;
    char text[1025] = {0};
    if (bytes) memcpy(text, title, bytes);
    uint64_t limit = now() + SECOND;
    int rc = rate(w, num, den);
    if (!rc) rc = discover(w, limit);
    if (!rc) rc = create_window(w, target, (flags & 1) != 0, text, limit);
    if (!rc) {
        rc = OVERFLOW;
        pthread_mutex_lock(&mutex);
        for (unsigned i = 0; i < WINDOWS && generation != UINT32_MAX; ++i) {
            if (windows[i]) continue;
            *key = w->key = ((uint64_t)++generation << 32) | i;
            windows[i] = w;
            rc = 0;
            break;
        }
        pthread_mutex_unlock(&mutex);
    }
    if (rc) disconnect_window(w);
    return rc;
}

static Window *lookup(uint64_t key) {
    unsigned i = (uint32_t)key;
    return i < WINDOWS && windows[i] && windows[i]->key == key ? windows[i] : NULL;
}

static Window *active(uint64_t key) {
    Window *w = lookup(key);
    if (!w) return NULL;
    pump(w, 0);
    return w->closed ? NULL : w;
}

static int present(Window *w, uint64_t token, uint64_t epoch, uint32_t width, uint32_t height,
                   uint32_t fourcc, uint32_t color) {
    if (!w) return INVALID;
    if (w->mode != LIVE || epoch < w->minimum || w->blocked ||
        (throttled(w) && (w->frame || w->importing))) return 0;
    if (!token || color > 5 || (fourcc != BLOOD_DRM_AR24 && fourcc != BLOOD_DRM_NV12 &&
        fourcc != DRM_XR24) || (w->alpha && fourcc != BLOOD_DRM_AR24)) return BAD_CONFIG;
    uint64_t t = now();
    if (t < w->deadline) return 0;
    Lease *l = NULL;
    for (unsigned i = 0; i < LEASES; ++i) {
        if (w->leases[i].token == token) return 0;
        if (!l && !w->leases[i].token) l = &w->leases[i];
    }
    if (!l) return 0;
    const BloodDmaSurface *v = blood_dmabuf_acquire(token);
    if (!v) return BAD_CONFIG;
    if (v->image.width != width || v->image.height != height || v->image.fourcc != fourcc) {
        blood_dmabuf_release(v);
        return BAD_CONFIG;
    }
    *l = (Lease){.window = w, .token = token, .source = v, .sequence = ++w->serial,
                 .epoch = epoch, .color = color};
    int rc = import(l) ? 1 : copy_and_attach(l);
    if (rc != 1) {
        complete(l);
        *l = (Lease){0};
    } else if (w->period) {
        uint64_t base = w->deadline && t - w->deadline < w->period ? w->deadline : t;
        w->deadline = base > UINT64_MAX - w->period ? UINT64_MAX : base + w->period;
    }
    return rc;
}

int32_t blood_wl_present(uint64_t key, uint64_t token, uint64_t epoch, uint32_t width, uint32_t height,
                         uint32_t fourcc, uint32_t color) {
    pthread_mutex_lock(&mutex);
    int rc = present(active(key), token, epoch, width, height, fourcc, color);
    pthread_mutex_unlock(&mutex);
    return rc;
}

int32_t blood_wl_set_mode(uint64_t key, uint32_t mode_id) {
    pthread_mutex_lock(&mutex);
    Window *w = active(key);
    int rc = INVALID;
    if (w) {
        rc = mode_id > FREEZE ? BAD_CONFIG : 0;
        if (!rc && mode_id != w->mode) {
            if (mode_id == BLACKOUT || mode_id == CLEAR) rc = solid(w, mode_id == CLEAR);
            if (!rc) {
                w->mode = mode_id;
                /* Freeze keeps the last commit, even after the compositor
                 * releases its storage. Invalidate earlier pending imports. */
                w->committed = ++w->serial;
                w->deadline = 0;
            }
        }
    }
    pthread_mutex_unlock(&mutex);
    return rc;
}

int32_t blood_wl_set_occlusion(uint64_t key, uint32_t policy) {
    pthread_mutex_lock(&mutex);
    Window *w = active(key);
    int rc = !w ? INVALID : policy > RUN_WHILE_CAPTURED ? BAD_CONFIG : 0;
    if (!rc) {
        w->policy = policy;
        if (!throttled(w)) cancel_frame(w);
    }
    pthread_mutex_unlock(&mutex);
    return rc;
}

int32_t blood_wl_set_captured(uint64_t key, uint32_t captured) {
    pthread_mutex_lock(&mutex);
    Window *w = active(key);
    int rc = !w ? INVALID : captured > 1 ? BAD_CONFIG : 0;
    if (!rc) {
        w->captured = captured != 0;
        if (!throttled(w)) cancel_frame(w);
    }
    pthread_mutex_unlock(&mutex);
    return rc;
}

int32_t blood_wl_set_max_rate(uint64_t key, uint64_t num, uint64_t den) {
    pthread_mutex_lock(&mutex);
    Window *w = active(key);
    int rc = w ? rate(w, num, den) : INVALID;
    pthread_mutex_unlock(&mutex);
    return rc;
}

int32_t blood_wl_set_min_epoch(uint64_t key, uint64_t minimum) {
    pthread_mutex_lock(&mutex);
    Window *w = active(key);
    int rc = w ? 0 : INVALID;
    if (w && minimum > w->minimum) {
        if (w->front && w->front_epoch < minimum) rc = solid(w, false);
        if (!rc) {
            w->minimum = minimum;
            w->deadline = 0;
        }
    }
    pthread_mutex_unlock(&mutex);
    return rc;
}

static int next(Window *w, Event *out) {
    if (!w || !out) return INVALID;
    pump(w, 0);
    for (unsigned i = 0; i < LEASES; ++i) {
        Lease *l = &w->leases[i];
        if (!l->ready) continue;
        *out = (Event){.kind = RELEASED, .token = l->token};
        *l = (Lease){0};
        return 1;
    }
    if (w->closed && !w->notified) {
        w->notified = true;
        *out = (Event){.kind = CLOSED};
        return 1;
    }
    if (w->overflow) { w->overflow = false; return OVERFLOW; }
    if (!w->count) return 0;
    *out = w->events[w->head];
    w->head = (w->head + 1) % EVENTS;
    --w->count;
    return 1;
}

int32_t blood_wl_poll_event(uint64_t key, Event *out) {
    pthread_mutex_lock(&mutex);
    int rc = next(lookup(key), out);
    pthread_mutex_unlock(&mutex);
    return rc;
}

void blood_wl_pump_events(void) {
    pthread_mutex_lock(&mutex);
    for (unsigned i = 0; i < WINDOWS; ++i) if (windows[i]) pump(windows[i], 0);
    pthread_mutex_unlock(&mutex);
}

int32_t blood_wl_close(uint64_t key, uint64_t *tokens, size_t cap) {
    pthread_mutex_lock(&mutex);
    Window *w = lookup(key);
    if (!w) { pthread_mutex_unlock(&mutex); return INVALID; }
    int n = 0;
    for (unsigned i = 0; i < LEASES; ++i) {
        if (!w->leases[i].token) continue;
        if (!tokens || (size_t)n == cap) { pthread_mutex_unlock(&mutex); return OVERFLOW; }
        tokens[n++] = w->leases[i].token;
    }
    windows[(uint32_t)key] = NULL;
    pthread_mutex_unlock(&mutex);
    disconnect_window(w);
    return n;
}
