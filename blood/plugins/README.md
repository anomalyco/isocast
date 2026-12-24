# `blood/plugins`

Optional Blood `v0.0.21` plugins for Isocast (nothing in `Cargo.toml` depends
on Blood):

- [`deck/`](deck/) — native, single-threaded, Seatbelt-sandboxed `deck-blood`
  process plugin replacing `examples/plugins/deck/deck.py` on top of
  [`blood/sdk`](../sdk/).
- [`gain-wasm/`](gain-wasm/) — flat-WASM (`wasm32-unknown-unknown --emit cdylib`)
  audio-filter spike (gain + Cytomic TPT SVF + soft-limiter, `caps: []`, zero
  host imports, zero allocations in `process`).
