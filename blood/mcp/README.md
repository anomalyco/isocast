# `blood/mcp` — Standalone `isocast-mcp` (Blood v0.0.28)

An optional, standalone sync-stdio MCP server for Isocast written in Blood
`v0.0.28`. macOS and Linux use only Blood `std` (only `libSystem.B.dylib`
on macOS). Windows uses a native pipe client. `cargo build` does not depend
on Blood or anything in this directory.

## Layout

- `package.blood` — package manifest (`isocast_mcp`, entry `isocast_mcp.main`).
- `gen_openrpc.py` — stdlib-only Python generator reading `docs/openrpc.json`,
  `docs/scene-design.md`, `Cargo.toml`, `crates/isocast-cli/src/mcp/compact.rs`,
  and `crates/isocast-cli/src/mcp.rs`. The same generator writes and
  checks the complete offline reference in `../ctl/gen_openrpc.blood`
  when that package is present.
- `gen_index.blood` — generated read-only packed index (136 methods, 77 `Setup`
  fields, 549 TypeScript types, scene design guide, compact and chat tool
  schemas, `PERSON_ONLY`, streaming, `by`-strip, and `ChatOnly` tables).
- `main.blood` — CLI flags and blocking newline-delimited JSON-RPC 2.0 stdio
  loop (4 MiB line cap with drain-and-recover, UTF-8/depth/surrogate checks,
  `initialize` version negotiation, `ping`, `tools/list`, `tools/call`,
  `resources/list`, `resources/read`, graceful EOF and broken-pipe exit).
- `ipc.blood` — lazy, reconnecting JSON-RPC 2.0 client over `isocastd`'s local
  Unix socket (`ISOCAST_SOCKET` or `isocast_protocol::api::socket_path()`
  default), 32 MiB response cap, stale-socket probe before sending, and buffer
  shrinking after large replies.
- `native/win.c` — Windows-only path normalization, SID lookup, peer
  authentication and named pipe I/O for `ipc.blood`.
- `tools.blood` — the 7 compact tools (`overview`, `apply`, `snapshot`,
  `history`, `search`, `call`, `run`) and `--tools chat` (`read_chat`).
- `history.blood` — `history` action routing and `history_undo` ownership guard
  across `steps`, `restored_from`, and the active collection.
- `search.blood` — zero-startup-allocation scan over the packed `.rodata`
  OpenRPC blobs (stemmer, stopwords, domain/field synonyms, 32-token query cap,
  scene-design guide routing).
- `format.blood` — streaming compact `status`, `history_list` `mine` tags,
  `apply` guide hints, and bounded PNG/JPEG magic-validated image extraction.
- `policy.blood` — `PERSON_ONLY` and conditional method guards, `std.SecureMap`
  duplicate-key rejection, caller `by` formatting, and canvas/image checks.
- `scrub.blood` — bounded `std.SecureMap`-deduplicated secret store (env-pinned
  `ISOCAST_STREAM_KEY` / `ISOCAST_WEBSOCKET_PASSWORD`, zeroized on exit) and
  URL/assignment/`live_` error scrubbing. Nothing is logged to disk or stderr
  during normal operation.
- `delegate.blood` — resolves `isocast` (`ISOCAST_CLI`, sibling binary, then
  `PATH`); delegates `run` to a short-lived `isocast mcp` child with a hard
  timeout and 16 MiB stdout cap (keeping QuickJS-NG out of idle memory), and
  delegates `--tools all`, non-local `--engine` / `ISOCAST_ENGINE`, and
  `install`/`uninstall` via `std.sys.run_raw_inherit`.

## Regenerate the index

```sh
python3 blood/mcp/gen_openrpc.py
python3 blood/mcp/gen_openrpc.py --check
```

## Build, lint, and test (Blood v0.0.28)

```sh
cd blood/mcp
MACOSX_DEPLOYMENT_TARGET=14.4 blood --db <store> --all-errors load .
blood --db <store> lint --dead --entry isocast_mcp.main
BLOOD_RT_SCRUB=1 BLOOD_RT_NOCACHE=1 MACOSX_DEPLOYMENT_TARGET=14.4 \
  blood --db <store> test --engine native .
MACOSX_DEPLOYMENT_TARGET=14.4 blood --db <store> build \
  --release --opt z --lto full isocast_mcp.main -o out/isocast-mcp
strip out/isocast-mcp
codesign --force --sign - out/isocast-mcp
```

## Usage & runtime notes

```sh
isocast-mcp [--tools compact|chat|all] [--engine NAME]
```

- Connects to `isocastd` only when a daemon-backed tool is called. Policy
  checks run before connecting. If `isocastd` is stopped, returns a clean error
  without launching it (`shutdown_if_idle` returns `{"stopped":true}`).
- `run` delegates to `isocast --engine local mcp`, so QuickJS scripts enforce the
  host `isocast` binary's `call_engine_for_mcp` policy. The explicit engine
  prevents an inherited remote selection from changing the script target.
  Daemon-side enforcement
  remains required for `snapshot` `hidden_apps`/cover, `apply`
  `recording.folder` and `stream.server`, `history_restore`, and
  `hotkeys_input`.
- Windows: an empty `ISOCAST_SOCKET` is unset. The default logical path is
  `%LOCALAPPDATA%\Isocast\isocastd.sock`, falling back to the user profile's
  `AppData\Local`. The local server derives the pipe name from the current
  user's SID and the canonical, case-folded logical path, just like `isocast-ctl`.
  An explicit `\\.\pipe\NAME` skips hashing. Both forms verify the pipe owner,
  server PID and live server's user SID before sending any request. Each RPC
  opens a fresh connection. Remote UNC endpoints are rejected.
