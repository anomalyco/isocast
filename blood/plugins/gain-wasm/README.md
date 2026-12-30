# `blood/plugins/gain-wasm` — Flat-WASM Audio Filter Spike (Blood v0.0.28)

Experimental `wasm32-unknown-unknown --emit cdylib` audio filter (`caps: []`,
zero host imports, zero heap allocations in `process`):

1. Gain (`-60..=+30 dB`)
2. Cytomic TPT state-variable filter (`0` bypass, `1` lowpass, `2` highpass, `3` bandpass)
3. C1-continuous soft-knee limiter (`ceiling_db` in `-24..=0`, or `> 0` to disable)

Uses pure range-reduced/Padé math (`fast_exp2`, `fast_tan_pos`) so no `libm`
imports are emitted, and flushes NaN/Inf/subnormals to `0.0`.

Note: Isocast's existing `examples/plugins/gain/{gain,ducker}.wasm` are
`wasm32-wasip2` WebAssembly **components** targeting `wit/plugin.wit`. This
spike targets a flat core-WASM C ABI (`configure`, `process(ptr, len)`,
`reset`, `latency`, plus multi-instance `configure_state`/`process_state`/`reset_state`
with caller-owned `state_floats()` storage) and does not replace `wit/plugin.wit`
without a host adapter in `isocast-wasm`.

`state.c` holds a single 128-byte zero-initialized BSS slot (`float[32]`)
for the 2-arg `process(ptr, len)` export, avoiding `std.hot` runtime overhead.
If an export traps, discard the instance and create a new one before processing
more audio.

## Build

```sh
BLOOD=blood ./blood/plugins/gain-wasm/build.sh
```

Blood `v0.0.28` defaults to ThinLTO for WebAssembly release builds and
also supports `--lto full`. It exports `memory` without `--export-memory`
in `common.ld_flags` (which would break native `blood test --engine native`).
