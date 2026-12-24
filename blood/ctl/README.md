# `blood/ctl` — Standalone `isocast-ctl` (Blood v0.0.21)

An optional, standalone, `libSystem.B.dylib`-only thin local CLI for Isocast,
built for hotkeys, Stream Deck / Creator Micro, scripts, and daily control.
Written in Blood `v0.0.21` using only Blood `std` (zero external packages, zero
C sources, zero frameworks, zero entitlements, zero log files created). `cargo
build` does not depend on Blood or this directory.

## Layout

- `package.blood` — manifest (`isocast_ctl`, entry `isocast_ctl.main`, explicit
  `ffi.symbols` allowlist).
- `main.blood` — fast-path `--version`/`--help` (before reading env, opening
  files, seeding randomness, or touching sockets), dispatch, and inline tests.
- `args.blood` — global flag parsing (`--json`, `--pretty`, `--socket`, `--by`,
  `--engine`, `-h`, `-V`), `CanvasId` / `EventKind` validation, and `execve`
  delegation to sibling `isocast` (`ISOCAST_CLI`, sibling binary, then `PATH`,
  skipping self by `dev`/`inode`).
- `ipc.blood` — minimal Unix-socket newline-delimited JSON-RPC 2.0 client via
  `std.os.unix_connect` + `std.os.Libc` (32 MiB cap, preserves trailing
  buffered lines for `watch`, quiet exit 0 on stdout `EPIPE`).
- `scrub.blood` — lazy `std.SecureMap`-backed duplicate-key validator and
  secret scrubber (seeds `ISOCAST_STREAM_KEY` and `ISOCAST_WEBSOCKET_PASSWORD`,
  learns sensitive request fields, zeroizes sensitive buffers, never prints
  stream keys or RTMP key tails while preserving hotkey `"key"` and plain
  ingest server URLs like `rtmps://host/app`).
- `format.blood` — shared `Ctx`, scrubbed JSON/error emitters, and concise
  human formatters.
- `cmds_setup.blood` — `status`, `overview`, `get`, `apply`, `cover`.
- `cmds_scene.blood` — `scene [list|switch|preview|take]` (plus `scene <ID>`
  shorthand) and `push_compact_json` (prevents multi-line JSON from splitting
  newline-delimited RPC frames).
- `cmds_source.blood` — `source [list|mute|unmute|toggle-mute|show|hide]`,
  matching `SourceKind::has_audio` and `change::item_key` (emits full arrays
  when any sibling item is unkeyed so siblings are never dropped).
- `cmds_rec.blood` — `record [start|stop|pause|resume|split|marker]` (with
  `request_stop` → `stop` fallback on `-32601`).
- `cmds_stream.blood` — `stream [start|stop|status]` and
  `replay [start|stop|save|status]`.
- `cmds_feed.blood` — `chat [read] [--follow]`, `watch`, and
  `call <method> [json|-]`.

## Delegation & exit codes

Non-local `--engine` / `ISOCAST_ENGINE`, `mcp`, `setup schema`,
`record --isolated` (and foreground `record FILE` / `record --source ...`),
`record start --source` / `.toml`, `apply --checked` / `.toml`,
`stream key|destination|speed-test`, `chat add|remove`, and any unknown
top-level command replace the process via `execve` with `isocast`, forwarding
`--socket` as `ISOCAST_SOCKET` and stripping `isocast-ctl`-only flags
(`--socket`, `--by`, `--isolated`, mapping `--pretty` to `--json` if absent).

`isocast-ctl` never auto-launches `isocastd` and never starts a recording or
stream unless explicitly invoked. When `isocastd` is stopped, `status` reports
idle (exit 0) and `stream status` / `replay status` print `null` (exit 0);
other commands exit 3. Exit codes: `0` ok, `1` engine/I/O error, `2` usage,
`3` daemon unreachable, `127` delegated `isocast` not found.

## Build, lint, and test

```sh
cd blood/ctl
MACOSX_DEPLOYMENT_TARGET=14.0 blood --db <store> --all-errors load .
blood --db <store> lint --dead --entry isocast_ctl.main
BLOOD_RT_SCRUB=1 BLOOD_RT_NOCACHE=1 MACOSX_DEPLOYMENT_TARGET=14.0 \
  blood --db <store> test --engine native .
MACOSX_DEPLOYMENT_TARGET=14.0 blood --db <store> build \
  --release --opt z --lto full isocast_ctl.main -o out/isocast-ctl
strip out/isocast-ctl
codesign --force --sign - out/isocast-ctl
```
