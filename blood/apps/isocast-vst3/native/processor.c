// VST3 calls and borrowed process buffers. The main thread owns the component
// lifecycle. The audio thread tries the DSP lock once; it never waits for an
// editor, a state stream, or a reconfiguration.
#include "bridge.h"
#include <math.h>
#include <stdarg.h>
#include <stdio.h>
#include <stdlib.h>

static void *factory, *v2, *v3, *component, *processor, *controller;
static bool initialized, split, active, running, sidechain;
static FactoryInfo vendor;
static ClassInfo2 narrow;
static ClassInfoW wide;
static bool unicode;
static ParameterInfo param;
static Text display;
static char reason[1024];

bool problem(const char *fmt, ...) {
    va_list args;
    va_start(args, fmt);
    vsnprintf(reason, sizeof reason, fmt, args);
    va_end(args);
    return false;
}

bool v3_load(const uint8_t *path, size_t n) {
    factory = module_open(path, n);
    if (!factory) return false;
    v3 = query(factory, IPluginFactory3);
    v2 = query(factory, IPluginFactory2);
    if (v3) VT(Factory,v3)->context(v3, host_application());
    if (VT(Factory,factory)->info(factory, &vendor)) memset(&vendor, 0, sizeof vendor);
    return true;
}
int32_t v3_count(void) { return VT(Factory,factory)->count(factory); }
bool v3_describe(int32_t i, uint8_t *id, size_t n) {
    if (n != sizeof(UID)) return false;
    memset(&wide, 0, sizeof wide);
    memset(&narrow, 0, sizeof narrow);
    unicode = v3 && !VT(Factory,v3)->unicode(v3, i, &wide);
    if (!unicode && (!v2 || VT(Factory,v2)->extended(v2, i, &narrow))) {
        memset(&narrow, 0, sizeof narrow);
        if (VT(Factory,factory)->basic(factory, i, &narrow.basic)) return false;
    }
    const uint8_t *src = unicode ? wide.cid : narrow.basic.cid;
#ifdef _WIN32
    // Canonical big-endian FUID::toString order (matches crates/isocast-vst3-protocol).
    static const uint8_t map[16] = { 3, 2, 1, 0, 5, 4, 7, 6, 8, 9, 10, 11, 12, 13, 14, 15 };
    for (size_t k = 0; k < 16; ++k) id[k] = src[map[k]];
#else
    memcpy(id, src, n);
#endif
    return true;
}

// Signed byte count: negative for UTF-16. Never scan past a fixed ABI array.
int32_t v3_field(uint32_t index, uint8_t *dst, size_t capacity) {
#define COPY(field) do { \
    size_t n = 0, unit = sizeof (field)[0]; \
    while (n + unit <= sizeof(field) && n + unit <= capacity && (field)[n / unit]) n += unit; \
    if (n) memcpy(dst, field, n); \
    return unit == 2 ? -(int32_t)n : (int32_t)n; \
} while (0)
    switch (index) {
        case 0: COPY(reason);
        case 1: if (unicode) COPY(wide.name); COPY(narrow.basic.name);
        case 2: if (unicode) COPY(wide.vendor); COPY(narrow.vendor);
        case 3: if (unicode) COPY(wide.version); COPY(narrow.version);
        case 4: if (unicode) COPY(wide.categories); COPY(narrow.categories);
        case 5: COPY(vendor.vendor);
        case 6: if (unicode) COPY(wide.category); COPY(narrow.basic.category);
        case 7: COPY(param.title);
        case 8: COPY(param.short_title);
        case 9: COPY(param.units);
        case 10: COPY(display);
        default: return 0;
    }
#undef COPY
}

static bool create(const UID cid, const UID iid, void **out) {
    void *obj = NULL;
    Result r = VT(Factory,factory)->create(factory, cid, iid, &obj);
    if (r) return problem("VST3 createInstance failed (%d)", r);
    if (!obj) return problem("VST3 createInstance returned null");
    *out = obj;
    return true;
}
bool v3_create(void) {
    if (!create(unicode ? wide.cid : narrow.basic.cid, IComponent, &component)) return false;
    Result r = VT(ComponentVt,component)->initialize(component, host_application());
    if (r) return problem("VST3 component.initialize failed (%d)", r);
    initialized = true;
    processor = query(component, IAudioProcessor);
    if (!processor) return problem("missing VST3 IAudioProcessor");
    if (VT(Processor,processor)->supports(processor, 0)) return problem("VST3 effect does not support 32-bit samples");
    return true;
}
int32_t v3_controller(void) {
    controller = query(component, IEditController);
    if (!controller) {
        UID cid = {0}, zero = {0};
        if (VT(ComponentVt,component)->controller_id(component, cid) || same(cid, zero)) return 0;
        if (!create(cid, IEditController, &controller)) return -1;
        Result r = VT(Controller,controller)->initialize(controller, host_application());
        if (r) {
            problem("VST3 controller.initialize failed (%d)", r);
            drop(controller);
            controller = NULL;
            return -1;
        }
        split = true;
    }
    Result r = VT(Controller,controller)->handler(controller, component_handler());
    if (r) { problem("VST3 setComponentHandler failed (%d)", r); return -1; }
    if (split && !connect_pair(component, controller)) return -1;
    return split ? 2 : 1;
}
bool has_controller(void) { return controller != NULL; }
void *editor_view(void) { return controller ? VT(Controller,controller)->view(controller, "editor") : NULL; }

int32_t v3_get_state(bool other, uint8_t *out, size_t limit) {
    void *stream = stream_new(NULL, 0, limit);
    if (!stream) { problem("cannot allocate VST3 stream"); return -1; }
    Result r = other ? VT(Controller,controller)->get_state(controller, stream)
                     : VT(ComponentVt,component)->get_state(component, stream);
    int32_t n = stream_copy(stream, out);
    drop(stream);
    if (n < 0) { problem("VST3 state exceeds %zu bytes", limit); return -1; }
    if (r == UNIMPLEMENTED) return 0;
    if (r) { problem("VST3 getState failed (%d)", r); return -1; }
    return n;
}
Result v3_set_state(uint32_t target, const uint8_t *data, size_t size, uint64_t limit) {
    void *stream = stream_new(data, size, limit);
    if (!stream) return NO_MEMORY;
    Result r;
    if (target == 0) r = VT(ComponentVt,component)->set_state(component, stream);
    else if (target == 1) r = VT(Controller,controller)->component_state(controller, stream);
    else r = VT(Controller,controller)->set_state(controller, stream);
    drop(stream);
    return r == UNIMPLEMENTED ? OK : r;
}
int32_t v3_param_count(void) { return controller ? VT(Controller,controller)->count(controller) : 0; }
bool v3_param(int32_t i, uint32_t *info, size_t n) {
    memset(&param, 0, sizeof param);
    if (n != 3 || VT(Controller,controller)->info(controller, i, &param)) return false;
    info[0] = param.id;
    info[1] = (uint32_t)param.step_count;
    info[2] = (uint32_t)param.flags;
    return true;
}
double v3_value(uint32_t id) { return VT(Controller,controller)->get(controller, id); }
double v3_default(void) { return param.initial; }
void v3_display(uint32_t id, double value) {
    memset(display, 0, sizeof display);
    if (VT(Controller,controller)->display(controller, id, value, display)) display[0] = 0;
}
Result v3_set_param(uint32_t id, double v) { return VT(Controller,controller)->set(controller, id, v); }

// Audio processor parameter queues and callbacks. The same bounded set
// coalesces incoming editor changes and outgoing automation by parameter ID.
enum { MAX_PARAMS = 4096, MAX_BUSES = 64, MAX_CHANNELS = 64 };
typedef struct { uint32_t id; double value; } Value;
typedef struct { int32_t count; Value entries[MAX_PARAMS]; } Values;
static Values pending, output, applying, editing;
static Lock values = LOCK_INIT;
static _Atomic uint32_t flags;
static _Atomic bool dirty;
static bool insert(Values *v, uint32_t id, double value) {
    int32_t i = 0;
    while (i < v->count && v->entries[i].id != id) ++i;
    if (i == MAX_PARAMS) return false;
    if (i == v->count) ++v->count;
    v->entries[i] = (Value){ id, value };
    return true;
}
bool v3_enqueue(uint32_t id, double v) {
    lock(&values);
    bool ok = insert(&pending, id, v);
    unlock(&values);
    return ok;
}
void v3_clear_values(void) {
    lock(&values);
    pending.count = output.count = 0;
    unlock(&values);
}
bool v3_apply_output(void) {
    lock(&values);
    applying.count = output.count;
    memcpy(applying.entries, output.entries, output.count * sizeof(Value));
    output.count = 0;
    unlock(&values);
    if (controller) for (int32_t i = 0; i < applying.count; i++)
        v3_set_param(applying.entries[i].id, applying.entries[i].value);
    return applying.count != 0;
}
uint32_t v3_callbacks(void) {
    deliver_messages();
    return atomic_exchange(&flags, 0);
}
bool v3_dirty(void) { return atomic_exchange(&dirty, false); }
bool v3_editing(void) {
    lock(&values);
    bool on = editing.count != 0;
    unlock(&values);
    return on;
}
static Result begin_edit(void *p, uint32_t id) {
    (void)p;
    lock(&values);
    bool ok = insert(&editing, id, 0);
    unlock(&values);
    return ok ? OK : NO_MEMORY;
}
static Result perform_edit(void *p, uint32_t id, double value) {
    (void)p;
    if (!isfinite(value)) return INVALID;
    if (!v3_enqueue(id, fmin(1, fmax(0, value)))) return NO_MEMORY;
    dirty = true;
    wake_main();
    return OK;
}
static Result end_edit(void *p, uint32_t id) {
    (void)p;
    lock(&values);
    for (int32_t i = 0; i < editing.count; i++) if (editing.entries[i].id == id) {
        editing.entries[i] = editing.entries[--editing.count];
        break;
    }
    unlock(&values);
    dirty = true;
    wake_main();
    return OK;
}
static Result restart(void *p, int32_t what) {
    (void)p;
    atomic_fetch_or(&flags, (uint32_t)what);
    wake_main();
    return OK;
}
static Result mark(void *p, uint8_t value) {
    (void)p;
    if (value) { dirty = true; wake_main(); }
    return OK;
}
static Result request_view(void *p, const char *name) { (void)p; (void)name; return UNIMPLEMENTED; }
static Result group(void *p) { (void)p; return OK; }
void *component_handler(void) {
    static const Handler first = { UNKNOWN, begin_edit, perform_edit, end_edit, restart };
    static const Handler2 second = { UNKNOWN, mark, request_view, group, group };
    static Object a = OBJECT(first, IComponentHandler), b = OBJECT(second, IComponentHandler2);
    a.peer = &b;
    b.peer = &a;
    return &a;
}

typedef struct { int32_t offset; double value; } Point;
typedef struct {
    Object object;
    uint32_t id;
    int32_t count, capacity;
    Point first, *points;
} Points;
typedef struct { Object object; int32_t count; Points slots[MAX_PARAMS]; } Pool;
// A plugin can use its own workers during process(). Serialize just the
// borrowed COM accessors. Preparation and collection are outside that call,
// when the host alone owns the pools. An exposed queue's ID is immutable.
static Lock queues = LOCK_INIT;
static uint32_t point_id(void *p) { return ((Points *)p)->id; }
static int32_t point_count(void *p) {
    lock(&queues);
    int32_t n = ((Points *)p)->count;
    unlock(&queues);
    return n;
}
static Result point_get(void *p, int32_t i, int32_t *off, double *value) {
    Points *q = p;
    if (!off || !value) return INVALID;
    lock(&queues);
    bool valid = i >= 0 && i < q->count;
    if (valid) {
        *off = q->points[i].offset;
        *value = q->points[i].value;
    }
    unlock(&queues);
    return valid ? OK : REFUSED;
}
static Setup setup;
static Result insert_point(void *p, int32_t off, double v, int32_t *index) {
    Points *q = p;
    if (off < 0 || off > setup.frames || !isfinite(v)) return INVALID;
    int32_t i = q->count;
    while (i && q->points[i - 1].offset >= off) --i;
    if (i == q->count || q->points[i].offset != off) {
        if (q->count == q->capacity) {
            int32_t cap = q->capacity * 2;
            if (cap > setup.frames + 1) cap = setup.frames + 1;
            Point *next = malloc(cap * sizeof(Point));
            if (!next) return NO_MEMORY;
            memcpy(next, q->points, q->count * sizeof(Point));
            if (q->points != &q->first) free(q->points);
            q->points = next;
            q->capacity = cap;
        }
        memmove(q->points + i + 1, q->points + i, (q->count - i) * sizeof(Point));
        q->count++;
    }
    q->points[i] = (Point){off, v};
    if (index) *index = i;
    return OK;
}
static Result point_add(void *p, int32_t off, double v, int32_t *index) {
    lock(&queues);
    Result r = insert_point(p, off, v, index);
    unlock(&queues);
    return r;
}
static int32_t queue_count(void *p) {
    lock(&queues);
    int32_t n = ((Pool *)p)->count;
    unlock(&queues);
    return n;
}
static void *queue_at(void *p, int32_t i) {
    Pool *pool = p;
    lock(&queues);
    Points *q = i >= 0 && i < pool->count ? &pool->slots[i] : NULL;
    unlock(&queues);
    return q;
}
static Points *append_queue(Pool *pool, uint32_t id) {
    static const Queue vt = { UNKNOWN, point_id, point_count, point_get, point_add };
    if (pool->count == MAX_PARAMS) return NULL;
    Points *q = &pool->slots[pool->count++];
    if (!q->points) {
        q->object = (Object)OBJECT(vt, IParamValueQueue);
        q->points = &q->first;
        q->capacity = 1;
    }
    q->id = id;
    q->count = 0;
    return q;
}
static void *queue_add(void *p, const uint32_t *id, int32_t *index) {
    Pool *pool = p;
    if (!id) return NULL;
    lock(&queues);
    int32_t i = 0;
    while (i < pool->count && pool->slots[i].id != *id) ++i;
    Points *q = i < pool->count ? &pool->slots[i] : append_queue(pool, *id);
    if (q && index) *index = i;
    unlock(&queues);
    return q;
}
static int32_t event_count(void *p) { (void)p; return 0; }
static Result event_get(void *p, int32_t i, void *e) { (void)p; (void)i; (void)e; return REFUSED; }
static Result event_add(void *p, void *e) { (void)p; (void)e; return OK; }

static const Changes changes = { UNKNOWN, queue_count, queue_at, queue_add };
static const Events empty = { UNKNOWN, event_count, event_get, event_add };
static Pool in = { .object = OBJECT(changes, IParameterChanges) };
static Pool out = { .object = OBJECT(changes, IParameterChanges) };
static Object events = OBJECT(empty, IEventList);

typedef struct {
    int32_t count, main, aux;
    int32_t channels[MAX_BUSES];
    Bus bus[MAX_BUSES];
    float *planes[MAX_BUSES][MAX_CHANNELS];
    float *samples;
    size_t size;
} Buffers;
static Buffers inputs, outputs;
static int64_t position;
static _Atomic uint32_t latency;
static _Atomic bool paused;
static Lock dsp = LOCK_INIT;

void v3_pause(void) { paused = true; lock(&dsp); }
void v3_resume(void) { unlock(&dsp); paused = false; }
uint32_t v3_latency(void) { return latency; }
bool v3_update_latency(uint32_t limit) {
    uint32_t n = VT(Processor,processor)->latency(processor);
    if (n > limit) n = limit;
    return atomic_exchange(&latency, n) != n;
}
int32_t v3_buses(int32_t media, int32_t dir) {
    return VT(ComponentVt,component)->bus_count(component, media, dir);
}
Result v3_bus(int32_t dir, int32_t i, int32_t *values, size_t n) {
    if (n != 2) return INVALID;
    BusInfo b = {0};
    Result r = VT(ComponentVt,component)->bus_info(component, 0, dir, i, &b);
    values[0] = b.channels;
    values[1] = b.type;
    return r;
}
uint64_t v3_arrangement(int32_t dir, int32_t i, uint64_t fallback) {
    uint64_t a = 0;
    return VT(Processor,processor)->arrangement(processor, dir, i, &a) ? fallback : a;
}
bool v3_arrange(uint64_t *a, size_t n, uint64_t *b, size_t m) {
    return !VT(Processor,processor)->arrange(processor, a, (int32_t)n, b, (int32_t)m);
}
Result v3_activate(int32_t media, int32_t dir, int32_t i, bool on) {
    return VT(ComponentVt,component)->activate(component, media, dir, i, on);
}
void v3_sidechain(bool on) { sidechain = on; }
Result v3_active(bool on) {
    if (on == active) return OK;
    Result r = VT(ComponentVt,component)->active(component, on);
    if (!r) active = on;
    return r;
}
static Result processing(bool on) {
    Result r = VT(Processor,processor)->processing(processor, on);
    return r == UNIMPLEMENTED ? OK : r;
}
Result v3_running(bool on) {
    if (running == on) return OK;
    Result r = processing(on);
    if (!r) running = on;
    return r;
}
static bool buffers(Buffers *b, const int32_t *channels, size_t n, int32_t main, int32_t aux) {
    if (n > MAX_BUSES || main < 0 || (size_t)main >= n || aux >= (int32_t)n) return false;
    size_t total = 0;
    for (size_t i = 0; i < n; i++) {
        if (channels[i] < 0 || channels[i] > MAX_CHANNELS) return false;
        total += channels[i];
    }
    float *samples = calloc(total * setup.frames, sizeof(float));
    if (!samples) return false;
    free(b->samples);
    b->samples = samples;
    b->size = total * setup.frames * sizeof(float);
    b->count = (int32_t)n;
    b->main = main;
    b->aux = aux;
    memcpy(b->channels, channels, n * sizeof *channels);
    return true;
}
Result v3_setup(const int32_t *a, size_t n, const int32_t *b, size_t m, int32_t input, int32_t output,
                int32_t aux, uint32_t rate, uint32_t frames) {
    setup = (Setup){ 0, 0, (int32_t)frames, rate };
    if (!buffers(&inputs, a, n, input, aux) || !buffers(&outputs, b, m, output, -1)) return NO_MEMORY;
    Setup copy = setup;
    return VT(Processor,processor)->setup(processor, &copy);
}
static void clear(Buffers *b) {
    float *at = b->samples;
    memset(at, 0, b->size);
    for (int i = 0; i < b->count; i++) {
        int n = b->channels[i];
        for (int j = 0; j < n; j++, at += setup.frames) b->planes[i][j] = at;
        b->bus[i] = (Bus){ n, n == 64 ? UINT64_MAX : (UINT64_C(1) << n) - 1, b->planes[i] };
    }
}
static void input_block(int i, const uint8_t *data) {
    Bus *b = &inputs.bus[i];
    bool audible = false;
    for (int k = 0; k < setup.frames; ++k) {
        float pair[2];
        memcpy(pair, data + k * sizeof pair, sizeof pair);
        if (b->count == 1) {
            b->channels[0][k] = (pair[0] + pair[1]) * 0.5f;
            audible |= b->channels[0][k] != 0;
        } else {
            b->channels[0][k] = pair[0];
            b->channels[1][k] = pair[1];
            audible |= pair[0] != 0 || pair[1] != 0;
        }
    }
    if (audible) b->silence = 0;
}

static Result process(uint8_t *data, const uint8_t *side) {
    if (!running) return REFUSED;
    lock(&values);
    if (!data && !pending.count) { unlock(&values); return OK; }
    in.count = out.count = 0;
    for (int32_t i = 0; i < pending.count; ++i) {
        Value v = pending.entries[i];
        // Pending IDs are already unique and bounded by MAX_PARAMS.
        Points *q = append_queue(&in, v.id);
        q->points[0] = (Point){ 0, v.value };
        q->count = 1;
    }
    pending.count = 0;
    unlock(&values);
    clear(&inputs);
    clear(&outputs);
    outputs.bus[outputs.main].silence = 0;
    if (data) input_block(inputs.main, data);
    if (sidechain && side && inputs.aux >= 0) input_block(inputs.aux, side);
    Context ctx = { .flags = 2 | 131072 | 1024 | 8192, .rate = setup.rate, .position = position,
                    .continuous = position, .tempo = 120, .numerator = 4, .denominator = 4 };
    Process block = { 0, 0, data ? setup.frames : 0, inputs.count, outputs.count, inputs.bus, outputs.bus,
                      &in, &out, &events, &events, &ctx };
    Result r = VT(Processor,processor)->process(processor, &block);
    if (data) position += setup.frames;
    if (r) return r;
    if (out.count) {
        lock(&values);
        bool empty_before = !output.count;
        for (int32_t i = 0; i < out.count; i++) {
            Points *q = &out.slots[i];
            if (q->count) insert(&output, q->id, fmin(1, fmax(0, q->points[q->count - 1].value)));
        }
        bool notify = empty_before && output.count;
        unlock(&values);
        if (notify) wake_main();
    }
    if (data) {
        float **planes = outputs.planes[outputs.main];
        int right = outputs.channels[outputs.main] == 1 ? 0 : 1;
        for (int k = 0; k < setup.frames; k++) {
            float pair[] = { planes[0][k], planes[right][k] };
            memcpy(data + k * sizeof pair, pair, sizeof pair);
        }
    }
    return OK;
}
Result v3_flush(void) { return process(NULL, NULL); }
int32_t v3_process(uint8_t *samples, size_t n, const uint8_t *side, size_t m, bool reset) {
    if (paused || !try_lock(&dsp)) return -1;
    int32_t code = -1;
    if (running && n == setup.frames * 2 * sizeof(float) && (!m || n == m) &&
        (!reset || (!processing(false) && !processing(true)))) {
        code = process(samples, m ? side : NULL) == OK ? 0 : 1;
    }
    unlock(&dsp);
    return code;
}

void v3_release(void) {
    v3_close_editor();
    if (running) v3_running(false);
    if (active) v3_active(false);
    disconnect_pair();
    if (controller) {
        VT(Controller,controller)->handler(controller, NULL);
        if (split) VT(Controller,controller)->terminate(controller);
        drop(controller);
    }
    if (initialized) VT(ComponentVt,component)->terminate(component);
    drop(processor);
    drop(component);
    controller = processor = component = NULL;
    initialized = split = active = running = false;
}
void shutdown_plugin(void) {
    v3_release();
    if (v3) VT(Factory,v3)->context(v3, NULL);
    drop(v3);
    drop(v2);
    drop(factory);
    module_close();
}
