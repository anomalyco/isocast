// Only the prefix through processReplacing is used. Layout and opcodes
// follow crates/isocast-daemon/src/bin/isocast-vst2/main.rs.
#include <stdbool.h>
#include <stddef.h>
#include <stdint.h>

typedef struct Effect Effect;
typedef intptr_t (*Callback)(Effect *, int32_t, int32_t, intptr_t, void *, float);
typedef void (*Replace)(Effect *, float **, float **, int32_t);
typedef Effect *(*Entry)(Callback);

struct Effect {
    int32_t magic;
    Callback dispatch;
    void *process_set_get[3];
    int32_t programs, params, inputs, outputs, flags;
    intptr_t reserved[2];
    int32_t delay, qualities[2];
    float ratio;
    void *object, *user;
    int32_t unique_id, version;
    Replace replace;
};

_Static_assert(offsetof(Effect, replace) == 120, "unexpected effect ABI");
extern void *isov2_restricted_entry(int32_t image);

// One module and one active instance per helper. Snapshot the callbacks
// at the same points as the original host, never after a close.
static Entry entry;
static Effect *effect;
static Callback dispatch;
static Replace replace;
static int32_t rate, frames;

static intptr_t host(Effect *self, int32_t op, int32_t index, intptr_t value, void *ptr, float opt) {
    (void)self; (void)index; (void)value; (void)ptr; (void)opt;
    switch (op) {
        case 1: return 2400;
        case 16: return rate;
        case 17: return frames;
        case 23: return 2;
        default: return 0;
    }
}

bool isov2_load(int32_t image, int32_t sample_rate, int32_t block_size) {
    rate = sample_rate;
    frames = block_size;
    entry = (Entry)isov2_restricted_entry(image);
    return entry != NULL;
}

bool isov2_attach(void) {
    effect = entry(host);
    if (!effect || (uintptr_t)effect % _Alignof(Effect) || effect->magic != 0x56737450) return false;
    dispatch = effect->dispatch;
    return dispatch != NULL;
}

void isov2_dispatch(int32_t op, int32_t value, float opt) {
    dispatch(effect, op, 0, value, NULL, opt);
}

uint32_t isov2_flags(void) {
    return (uint32_t)effect->flags;
}

bool isov2_bind(void) {
    replace = effect->replace;
    return replace != NULL;
}

void isov2_layout(int32_t *inputs, int32_t *outputs, int32_t *delay) {
    *inputs = effect->inputs;
    *outputs = effect->outputs;
    *delay = effect->delay;
}

bool isov2_process(float *in, size_t in_len, float *out, size_t out_len) {
    if (in_len != 2 * (size_t)frames || out_len != in_len) return false;
    float *inputs[] = { in, in + frames };
    float *outputs[] = { out, out + frames };
    replace(effect, inputs, outputs, frames);
    return true;
}
