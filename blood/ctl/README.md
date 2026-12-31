# `blood/ctl` — Standalone `isocast-ctl` (Blood v0.0.28)

A standalone CLI for local IPC and paired remote control. Blood `v0.0.28`
uses the same pinned AWS-LC and platform credential providers as the daemon.
On macOS, ctl links libSystem, Security and CoreFoundation. No entitlements
or automatic log files. `cargo build` does not depend on this directory.

## Layout

- `package.blood` — manifest (`isocast_ctl`, entry `isocast_ctl.main`, explicit
  `ffi.symbols` allowlist).
- `main.blood` — fast-path `--version`/`--help` (before reading env, opening
  files, seeding randomness, or touching sockets), dispatch, and inline tests.
- `args.blood` — global flag parsing (`--json`, `--pretty`, `--socket`, `--by`,
  `--engine`, `--no-start`, `-h`, `-V`), `CanvasId` / `EventKind` validation, and full-client
  delegation to sibling `isocast` (`ISOCAST_CLI`, sibling binary, then `PATH`,
  skipping self by `dev`/`inode`).
- `ipc.blood`, `platform.blood`, `native/` - newline-delimited JSON-RPC 2.0
  on Unix sockets or authenticated Windows named pipes. Replies are bounded
  at 32 MiB. Watch preserves buffered lines and handles closed stdout quietly.
  Windows accepts a local pipe or derives a name from the user's SID and
  resolved logical socket path. The pipe and server must match the user.
- `launch.blood` — helper discovery, detached spawn, persistent launch lock,
  readiness checks and local `restart`. `--force` asks for unconditional
  shutdown, even with outputs active. The default asks for idle shutdown.
- `api.blood`, `gen_openrpc.blood` — `api` / `api spec` lists methods offline.
  `--json` returns the complete OpenRPC document; `api method NAME` and
  `api schema NAME` select entries. `api discover` sends `rpc.discover` to
  the selected engine, which must support that extension.
- `frames.blood` — save H.264 as Annex B with `frames [TARGET] -o FILE`
  (default: five seconds). `--format jpeg|png` writes concatenated images
  to stdout. `--format ndjson` emits one JPEG reply per line; `--json` on
  an image feed emits the original image replies. `--count N` caps images.
- `engines.blood`, `discovery.blood` — list paired identities, inspect
  `engines status [NAME|ID]`, `add FILE|-` (one trusted, previously paired
  peer object), `remove NAME|ID`, and `default [NAME|ID|local]`. The
  default public store is `remote/isocast-v2.json` in the support folder.
  `ISOCAST_REMOTE_CLIENT` overrides it. The `.default` preference lives
  beside it. An explicit engine or socket overrides the preference.
  The full CLI keeps `remote/isocast.json`. With default paths, ctl only
  checks that older file to explain a missing peer. Use `isocast` for an
  `isocast/1` engine, or pair separately with an `isocast/2` engine.
  `engines --discover [--watch]` browses `_isocast._tcp.local` via IPv4
  multicast on the default interface. Advertisements never establish trust.
- `mcp.blood`, `install.blood`, `config.blood` - serve compact or chat tools
  through the sibling `isocast-mcp`. `mcp install CLIENT` and `mcp uninstall
  CLIENT` edit OpenCode, Claude Code, Cursor and Codex settings atomically.
  `--print` shows the config without writing it. `--no-skill` skips the
  optional scene guide for OpenCode and Claude Code.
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
  status, overview, get, cover, plan, setup/patch changes, checked apply,
  contact sheets, snapshots, frames and collection/profile I/O.
- `toml.blood`, `schema.blood` - read TOML or JSON setups and libraries,
  write TOML, and check a setup through `plan` when connected. Offline
  checks use the embedded structural schema. `setup schema` includes the
  referenced components. TOML supports finite numbers, strings, booleans,
  arrays and tables; date/time literals have no setup equivalent.
- `local_changes.blood`, `offline.blood` - merge unoccupied default hotkeys,
  read plugin grants, tail local logs and create offline diagnostic archives.
  Offline reports include a summary and launch markers, omitting raw logs.
- `cmds_scene.blood`, `cmds_source.blood`, `live.blood`, `cues.blood` —
  scene, preview, take, source controls, revision-guarded audio and chat
  edits, cue schedules and actions. Use `scene -- list` for a scene named
  `list` (likewise `switch`, `preview` or `take`).
- `cmds_rec.blood`, `cmds_stream.blood`, `cmds_feed.blood` — recording
  verbs at root and under `record`, streaming, replay, chat, watch and
  raw unary `call`. `quick.blood` builds a setup from repeated `--source`
  options. `record` waits for Ctrl-C or `--duration` / `--seconds`, stops
  the session it started and prints the final report. `start --isolated`
  runs a setup or quick sources in a private engine and waits for shutdown.
  `stop` falls back to blocking stop only on RPC error `-32601`, preserving
  the requested session.
- `results.blood` and `*_output.blood` — command-specific text and exits.

## Delegation & exit codes

The local command line covers all 68 primary `isocast` names, plus
`source` and `call`. A primary name can have both native and delegated
forms. Use `isocast-ctl COMMAND --help` for the supported arguments.

`remote identity` creates or loads this controller's public identity.
On a local engine with remote access enabled, export a one-use invitation:

```sh
isocast-ctl --engine local remote pair --show --output invitation
```

`-o` is short for `--output`. Choose a new private file. Existing files,
symlinks and `-` (stdout) are refused. `--show` and `call remote_pair_begin`
only print window metadata. The file contains `<32 hex>:<base64 DER>`
(about 317 characters) followed by one newline. The hex is a one-use
ticket. The base64 is the engine's public certificate. Transfer the entire
file privately. Within two minutes, run this on the controller, then remove
both copies:

```sh
isocast-ctl remote pair HOST:PORT --code-stdin < invitation
```

Add `--name LABEL` to identify this controller on the engine.

Use `--engine NAME|ID|HOST:PORT`, `ISOCAST_ENGINE` or `engines default`
for RPCs and `watch`. Each connection checks the saved certificate and
Ed25519 pin, TLS 1.3, the `isocast/2` ALPN and the build version and commit.
Only pairing saves an engine certificate (`.<id>.crt` beside the public
settings). Importing a peer object alone cannot enable remote control.
The private identity uses the OS credential store. For isolated tests only,
`ISOCAST_SECRET_STORE=file` selects a private `.key` beside the settings.
`remote forget ID` removes the peer; revoke it at the engine separately.
The TLS handshake limit is 10 seconds. Remote replies have 30 seconds,
40 for chat reads, 180 for recording start and stop, and 60 to 105 for
`apply_checked` depending on the requested wait. Remote watches time out
after eight seconds without an event or heartbeat. Use `watch --kinds
remote_heartbeat` to see the two-second heartbeat. `--isolated` requires
a local engine.

The full `isocast` executable is still needed for:

- Unknown top-level names and `debug advertise`.
- Remote MCP sessions delegate to the full CLI. It speaks only `isocast/1`
  and cannot reach an `isocast/2` engine.
- `frames --shared` and its GPU checks, `mcp --tools all`, compact `run`,
  or MCP stdio without the sibling server. The sibling's transport for
  Windows logical endpoints also needs the full client.

`stream key set` and `websocket enable --password` accept bounded input
on stdin. Terminal prompts disable echo and restore the terminal on exit.

`--socket PATH` selects local IPC and conflicts with `--engine`. On exec it
sets `ISOCAST_SOCKET`. `--by` sets the local
request author; after `cue set` it is the cue's own author and goes through
to the full CLI. `--pretty` adds `--json` only to compatible forms. An
explicit `--json` stays explicit, even if the full CLI will reject it.
`--engine local` overrides an inherited remote engine. Empty `ISOCAST_CLI`,
`ISOCAST_SOCKET` and `ISOCAST_ENGINE` values count as unset.

On a missing or refused local socket, commands such as `hello`, `get` and
`frames` can launch the engine. Set `--no-start` or `ISOCAST_NO_AUTOSTART=1`
to disable this in ctl. A nonempty `ISOCAST_DAEMON` selects the executable;
otherwise ctl looks for the bundled engine, then sibling `isocastd-blood`
and `isocastd`. A missing executable leaves the original connection error
intact. Launchers recheck the socket under a persistent `.launch.lock`,
respect the engine's lifetime lock, and wait up to five seconds for a
listener. A sent request is never repeated to start a daemon.

With no daemon, `status` reports
idle, `stream status` and `replay status` print JSON `null`, and `engine
stop` and `engine shutdown` report stopped (all exit 0). Other exits: `1`
engine/I/O failure, `2` usage, `3` daemon unreachable, `127` full CLI
missing. Delegated commands inherit the full CLI's behavior and exit code.

## Build, lint, and test

```sh
# Regenerate after updating the reference, then verify both embedded copies.
python3 blood/mcp/gen_openrpc.py
python3 blood/mcp/gen_openrpc.py --check
# Stage the platform provider and the same build commit as the engine.
blood/build-all.sh --only ctl --check --test --out "$PWD/out"
```
