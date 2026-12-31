# `blood/ctl` — Standalone `isocast-ctl` (Blood v0.0.28)

An optional, standalone, `libSystem.B.dylib`-only thin local CLI for Isocast,
built for hotkeys, Stream Deck / Creator Micro, scripts, and daily control.
Written in Blood `v0.0.28` using only Blood `std` (zero external packages, zero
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
- `routes.blood`, `help.blood`, `params.blood` — command paths, usage,
  typed options, conflicts and repeatable fields. `cmds_rpc.blood` and
  `translate.blood` map those arguments to named engine parameters.
- `cmds_setup.blood`, `setup_input.blood`, `images.blood`, `library.blood` —
  status, overview, get, cover, plan, JSON setup/patch changes, checked apply,
  contact sheets, snapshots, frames and JSON collection/profile I/O.
- `cmds_scene.blood`, `cmds_source.blood`, `live.blood`, `cues.blood` —
  scene, preview, take, source controls, revision-guarded audio and chat
  edits, cue schedules and actions. Use `scene -- list` for a scene named
  `list` (likewise `switch`, `preview` or `take`).
- `cmds_rec.blood`, `cmds_stream.blood`, `cmds_feed.blood` — recording
  verbs at root and under `record`, streaming, replay, chat, watch and
  raw unary `call`. `stop` falls back to blocking stop only on RPC error
  `-32601`, preserving the requested session.
- `results.blood` and `*_output.blood` — command-specific text and exits.

## Delegation & exit codes

The local command line covers 63 of the 68 primary `isocast` names, plus
`source` and `call`. A primary name can have both native and delegated
forms. Use `isocast-ctl COMMAND --help` for the supported arguments.

The full `isocast` executable is still needed for:

- Remote engine selections, `restart`, `api`, `frames`, `engines`, `mcp`,
  and unknown top-level names.
- Foreground `record`, isolated recording, `start --source`, and setup
  files other than `.json` or JSON stdin (`-`) for `start`, `plan`, `apply`,
  `doctor`, `tune` and `capacity`.
- `setup check` and `setup schema`; TOML generation by `setup init` or
  `setup import-obs` (including either `--output`); non-JSON library files
  and TOML exports to stdout. `setup init --apply` runs locally without
  `--output`. Both setup generators support native JSON stdout.
- `remote identity`, `remote forget`, pairing beyond `remote pair --show`,
  `debug advertise`, `plugin add --allow`, and `hotkeys defaults` without
  `--replace`.
- Terminal prompts for `stream key set` or `websocket enable --password`
  (pipe the secret on stdin for native operation), plus the offline fallback
  for `logs` and `report` if the daemon is absent.

`--socket PATH` sets `ISOCAST_SOCKET` on exec. `--by` sets the local
request author; after `cue set` it is the cue's own author and goes through
to the full CLI. `--pretty` adds `--json` only to compatible forms. An
explicit `--json` stays explicit, even if the full CLI will reject it.
`--engine local` overrides an inherited remote engine. Empty `ISOCAST_CLI`,
`ISOCAST_SOCKET` and `ISOCAST_ENGINE` values count as unset.

Native handlers never launch `isocastd`. With no daemon, `status` reports
idle, `stream status` and `replay status` print JSON `null`, and `engine
stop` and `engine shutdown` report stopped (all exit 0). Other exits: `1`
engine/I/O failure, `2` usage, `3` daemon unreachable, `127` full CLI
missing. Delegated commands inherit the full CLI's behavior and exit code.

## Build, lint, and test

```sh
cd blood/ctl
MACOSX_DEPLOYMENT_TARGET=14.4 blood --db <store> --all-errors load .
blood --db <store> lint --dead --entry isocast_ctl.main
BLOOD_RT_SCRUB=1 BLOOD_RT_NOCACHE=1 MACOSX_DEPLOYMENT_TARGET=14.4 \
  blood --db <store> test --engine native .
MACOSX_DEPLOYMENT_TARGET=14.4 blood --db <store> build \
  --release --opt z --lto full isocast_ctl.main -o out/isocast-ctl
strip out/isocast-ctl
codesign --force --sign - out/isocast-ctl
```
