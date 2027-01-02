# `blood/mcp` -- Standalone `isocast-mcp` (Blood v0.0.28)

A standalone sync-stdio MCP server for Isocast written in Blood `v0.0.28`,
with zero dependency on the Rust CLI. It connects to local `isocastd` over
Unix sockets / authenticated Windows named pipes, and to paired `isocast/2`
remote engines via the shared pinned Ed25519 mTLS 1.3 client in
`../remote-client`.

On macOS, `isocast-mcp` links only `/usr/lib/libSystem.B.dylib` (zero Keychain
linkage): remote connections are opened through the sibling `isocast` binary's
hidden `__mcp-tunnel` subcommand over inherited pipes so `isocast` keeps
exclusive macOS Keychain ownership and the private key never leaves `isocast`.
On Linux and Windows, `isocast-mcp` connects directly through
`isocast.remote_client` using `secrets.secretservice` or `secrets.wincred`.
Windows also uses `native/win.c` for authenticated multi-handle named pipes,
stdin poll, and child memory queries. `cargo build` does not depend on Blood
or anything in this directory.

## Layout

- `package.blood` -- package manifest (`isocast_mcp`, entry `isocast_mcp.main`,
  depending on `isocast.remote_client`, `isocast.remote`, `tlsx`, `tlsx.awslc`,
  `secrets`, and the host credential provider on Linux/Windows).
- `package.lock` -- pinned Blood `v0.0.28` `tls` lock entry (matching `ctl`).
- `gen_openrpc.py` -- stdlib-only Python generator reading `docs/openrpc.json`,
  `docs/scene-design.md`, `Cargo.toml`, `crates/isocast-cli/src/mcp/compact.rs`,
  `crates/isocast-cli/src/mcp.rs`, `scripts/release-payload.sh`, and (when the
  payload is `blood`) `blood/api/`. The same generator writes and checks the
  complete offline reference in `../ctl/gen_openrpc.blood` when present.
- `gen_index.blood` -- generated read-only packed index (194 methods, 82 `Setup`
  fields, 597 TypeScript types, scene design guide, compact and chat tool
  schemas, `PERSON_ONLY`, streaming, `by`-strip, and `ChatOnly` tables).
- `main.blood` -- CLI flags (`--tools compact|chat`, `--engine NAME`, `-h`,
  `-V`), retirement error for `--tools all`, `install`/`uninstall` pointer to
  `isocast mcp install`/`uninstall`, saved-default resolution, and blocking
  newline-delimited JSON-RPC 2.0 stdio loop (4 MiB line cap with
  drain-and-recover, zeroized stdin consume, UTF-8/depth/surrogate checks,
  `initialize` version negotiation, `ping`, `tools/list`, `tools/call`,
  `resources/list`, `resources/read`, piped one-shot EOF completion, and
  graceful broken-pipe exit).
- `ipc.blood` -- lazy, reconnecting JSON-RPC 2.0 client over local IPC
  (`ISOCAST_SOCKET` or `isocast_protocol::api::socket_path()` default),
  macOS sibling `isocast __mcp-tunnel` pipes, or direct pinned `isocast/2` mTLS
  via `isocast.remote_client` on Linux/Windows (never falling back to local
  IPC), 1 MiB remote request cap, 32 MiB response cap, stale-connection probing,
  buffer shrinking after large replies, and the concurrent `SlotPool` used by
  `run.blood`.
- `native/posix.c` -- macOS/Linux `poll(2)` stdin readiness and stdout broken-pipe
  checks (`mcp_stdin_poll`, `mcp_stdout_broken`), plus child resident-memory
  queries (`proc_pid_rusage` on macOS, `/proc/<pid>/status` `VmRSS + VmSwap` on
  Linux).
- `native/win.c` -- Windows-only path normalization, SID lookup, peer
  authentication, multi-handle overlapped named pipes, stdin readiness check,
  and child memory queries (`K32GetProcessMemoryInfo`).
- `tools.blood` -- the 7 compact tools (`overview`, `apply`, `snapshot`,
  `history`, `search`, `call`, `run`) and `--tools chat` (`read_chat`),
  including remote local-only refusal for `shutdown_if_idle`.
- `history.blood` -- `history` action routing and `history_undo` ownership guard
  across `steps`, `restored_from`, and the active collection.
- `search.blood` -- zero-startup-allocation scan over the packed `.rodata`
  OpenRPC blobs (stemmer, stopwords, domain/field synonyms, 32-token query cap,
  scene-design guide routing).
- `format.blood` -- streaming compact `status`, `history_list` `mine` tags,
  `apply` guide hints, and bounded PNG/JPEG magic-validated image extraction.
- `policy.blood` -- `PERSON_ONLY` and conditional method guards, `std.SecureMap`
  duplicate-key rejection, 80-byte UTF-8-safe caller `by` formatting, and
  canvas/image checks.
- `scrub.blood` -- bounded `std.SecureMap`-deduplicated secret store (env-pinned
  `ISOCAST_STREAM_KEY` / `ISOCAST_WEBSOCKET_PASSWORD`, zeroized on exit) and
  URL/assignment/`live_` error scrubbing. Nothing is logged to disk or stderr
  during normal operation.
- `run.blood` -- brokered sandboxed JS `run` tool: spawns the disposable
  `isocast-run` helper (`ISOCAST_RUN` or sibling binary, never `PATH` or
  `isocast`) with a cleared environment, enforces an independent 384 MiB child
  memory ceiling, brokers up to 8 concurrent engine RPCs and `watch`-backed
  `isocast.wait(...)` streams over local IPC, macOS sibling tunnels, or direct
  nonblocking `isocast/2` mTLS sessions, enforces the same policy/`by`/
  duplicate-key/scrubbing/ownership/remote rules as `call`, and honours MCP
  `notifications/cancelled` and closed client stdout during a run (while
  allowing piped one-shot stdin EOF with open stdout to finish and reply).

## Regenerate the index

```sh
python3 blood/mcp/gen_openrpc.py
python3 blood/mcp/gen_openrpc.py --check
```

`gen_openrpc.py` reads the active mode from `scripts/release-payload.sh` (pass
`--payload rust|blood` only for scratch runs). Partial-tree copies must include
`scripts/release-payload.sh`, `blood/api/`, `docs/openrpc.json`,
`docs/scene-design.md`, `Cargo.toml`, `crates/isocast-cli/src/mcp/compact.rs`,
and `crates/isocast-cli/src/mcp.rs`, plus `blood/apps/isocastd-core/` and
`blood/pkg/isocast/proto/rpc.blood` for `--check` in `blood` mode.

## Build, lint, and test (Blood v0.0.28)

`blood/build-all.sh` (macOS/Linux) and `blood/build-windows.ps1` (Windows)
stage `blood/mcp` alongside `blood/remote-client` and
`blood/pkg/{tlsx,secrets,isocast/remote}`, select the host credential setup
(disabled on macOS where sibling `isocast` owns Keychain, `secretservice` on
Linux, `wincred` on Windows), and stamp `ISOCAST_BUILD_COMMIT` for `isocast/2`
Hello negotiation:

```sh
blood/build-all.sh --only mcp --check --test
```

## Usage & runtime notes

```sh
isocast-mcp [--tools compact|chat] [--engine NAME]
```

- `--tools all` is retired and exits `2` naming `compact` and `chat`.
- `install` and `uninstall` exit `2` pointing to `isocast mcp install` /
  `isocast mcp uninstall`.
- Engine selection follows `--engine NAME`, then `ISOCAST_ENGINE`, then the
  saved default (`isocast-v2.json.default` when `ISOCAST_SOCKET` is unset,
  failing closed on an unpaired legacy `isocast.json` non-local default).
  Non-local selections connect strictly over pinned Ed25519 mTLS 1.3
  (`isocast/2`) and never fall back to local IPC.
- Connects to `isocastd` only when a daemon-backed tool is called. Policy
  checks and remote local-only checks (`shutdown_if_idle`) run before
  connecting. Local IPC selects disabled TLS and credential providers so no
  credential or AWS-LC calls occur on local runs.
- Every local and remote RPC carries `by: "mcp"` (or `"mcp:<client>"`, capped
  at 80 UTF-8 bytes) on the JSON-RPC envelope so the engine applies agent
  attribution and restrictions on both transports. On macOS, sibling
  `isocast __mcp-tunnel` also refuses to forward any line without an `"mcp"` /
  `"mcp:*"` `by` label and exits immediately when its parent closes pipes or
  terminates.
- If local `isocastd` is stopped, returns a clean error without launching it
  (`shutdown_if_idle` returns `{"stopped":true}` in `call` and `null` in `run`;
  remotely `shutdown_if_idle` is always refused before connecting).
- Windows: an empty `ISOCAST_SOCKET` is unset. The default logical path is
  `%LOCALAPPDATA%\Isocast\isocastd.sock`, falling back to the user profile's
  `AppData\Local`. The local server derives the pipe name from the current
  user's SID and the canonical, case-folded logical path, just like `isocast-ctl`.
  An explicit `\\.\pipe\NAME` skips hashing. Both forms verify the pipe owner,
  server PID and live server's user SID before sending any request. Each local
  RPC opens a fresh connection. Remote UNC endpoints are rejected.
