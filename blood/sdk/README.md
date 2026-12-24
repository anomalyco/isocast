# `blood/sdk` — `isocast_sdk` (Blood v0.0.21)

Reusable, `libSystem`-only Blood SDK for Isocast process plugins and local
companion tools talking JSON-RPC 2.0 over `ISOCAST_SOCKET`. Zero external
packages, zero custom FFI, zero `std.Unsafe`, and zero polling timers.

## Modules

- `rpc.blood` — `plugin_env()`, `resolve_socket_path()`, `random_sip_key()`,
  `strict_json_options()` (depth 128, rejects lone surrogates),
  `has_duplicate_keys()` (`std.SecureMap`), `Backoff`, `LineBuf` (bounded
  newline framing with optional zeroize-on-clear and buffer shrinking),
  `encode_request()`, and `encode_watch()`.
- `client.blood` — `RpcReply`, `parse_response()` (optional error-text
  redaction), `is_safe_retry_method()`, and lazy reconnecting blocking `Client`
  with idle-socket liveness probe.
- `watch.blood` — non-blocking `AsyncRpc` (single in-flight call for
  event-driven loops such as `chat_read` long-polling) and filtered
  `WatchStream` (both non-blocking for `std.sys.Poll`/kqueue and blocking).
- `tally.blood` — `TallyState` and `StreamState` updated from `status` and
  `watch` events, honoring `cover.revision` monotonicity across connections
  and tracking multi-destination streams in a `std.SecureMap`.
- `sanitize.blood` — pure (`needs {}`) plain-text `sanitize_text()` (strips
  C0/DEL/C1 controls, bidi overrides/isolates, and invisible format scalars;
  folds line breaks to spaces; caps combining marks at 4; preserves emoji
  style/joiners and `gbeng`/`gbsct`/`gbwls` subdivision flags) and strict
  `parse_hex_color()`.
- `chat.blood` — pure (`needs {}`) in-memory `ChatFeed` honoring `docs/chat.md`
  (`after` cursor, initial vs follow `more`, `missed: true` wipe before
  applying new entries, `removed` by `ids`/`author`/`all` with strict
  `msg.seq < entry.seq` and per-site/channel scoping, `std.SecureMap` indexing,
  count/byte eviction, payload-free `ChatError`), plus blocking `ChatReader`.

## Test

```sh
cd blood/sdk
MACOSX_DEPLOYMENT_TARGET=14.0 blood --db <store> load .
blood --db <store> lint .
BLOOD_RT_SCRUB=1 BLOOD_RT_NOCACHE=1 MACOSX_DEPLOYMENT_TARGET=14.0 \
  blood --db <store> test --engine native .
```

## Using from another package

Blood `v0.0.21` requires local `.Path` / workspace dependencies to share an
enclosing `workspace.blood` at their common ancestor. `blood/plugins/deck` and
`blood/chat-hud` declare `Dep { name: "isocast_sdk", caps: [.Env, .Fs, .Net, .Random] }`
and their `build.sh` scripts stage a temporary workspace when no
`blood/workspace.blood` is present.
