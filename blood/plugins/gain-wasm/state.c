// Single-instance BSS storage for the flat 2-arg `configure`/`process(ptr, len)`
// ABI. Blood v0.0.21 has no mutable module-level `static`; keeping 32 floats in
// zero-initialized BSS avoids pulling in `std.hot` or allocating on the heap.
// Multi-instance hosts can instead call `configure_state`/`process_state` with
// their own `state_floats()`-sized buffer.
#include <stdint.h>

static float g_isogain_state[32];

float *isogain_state_slot(void) {
    return g_isogain_state;
}
