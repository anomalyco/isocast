# `blood/log-relay` — Standalone `isocast-log-relay` (Blood v0.0.21)

An optional, standalone, `libSystem.B.dylib`-only drop-in replacement for
`isocastd --native-log-relay`, written in Blood `v0.0.21` using only Blood
`std` (zero external packages, zero C sources, zero frameworks, zero
entitlements). `cargo build` does not depend on Blood or this directory.

## Layout

- `package.blood` — manifest (`isocast_log_relay`, entry `isocast_log_relay.main`,
  explicit `ffi.symbols` allowlist for `std.os.Libc` / `std.sys.ProcSys` /
  `std.sys.FsSys`).
- `secrets.blood` — bounded, zeroizing `SecretStore` backed by SipHash-seeded
  `std.SecureMap` (no `std.Map`). Keeps current + 2 previous pinned secrets per
  `(service, account)` (up to 1,024 owners, 64 KiB max) and up to 512 learned
  secrets (4 KiB max, LRU). Rebuilds a 256-bucket + 4,096-bit 2-byte filter
  sorted longest-first only when secrets change, merging overlapping distinct
  matches so no suffix leaks.
- `patterns.blood` — zero-alloc, linear-time scanners for sensitive key names
  (including delimited and camelCase suffixes, `passphrase`, `streamid`,
  `ice-pwd`, `sdp`, `crashReporterKey`), bounded PEM private-key headers,
  standalone tokens (AWS `AKIA`/`ASIA`, `live_`, GitHub, `sk-`, Slack `xox*`,
  JWT `eyJ...`), and URLs (strips userinfo/query/fragment on every scheme and
  paths on `http(s)`, `rtmp(s)`, `ws(s)`, `rtsp(s)`, `srt`; keeps
  `git+https://host/repo`).
- `assign.blood` — window-title/list omission, single-line and bounded
  multi-line (256-line) PEM scrubbing, assignment/`Bearer`/`Basic`/`is`
  (any horizontal whitespace) and escaped-JSON `\"...\"` scrubbing with exact
  `[redacted]` termination, and fixed-token pass.
- `devices.blood` — zero-alloc maximal-subpart UTF-8 lossy decoding and Unicode
  edge trimming, `HOME` → `~`, and lazy per-process HMAC-SHA256 (`[hmac:...]`)
  pseudonymization for inline USB serial IDs (including spaces in
  `AppleUSBAudioEngine:`) and Bluetooth MAC addresses.
- `redact.blood` — single-pass byte pre-scan and ping-pong scratch-buffer
  `Redactor` (PEM and fixed tokens run before known-secret replacement so a
  short seeded secret cannot split a structured token), plus inline tests.
- `relay.blood` — `ISOCAST_NATIVE_RELAY` parser/validator (rejects `/`, `\`,
  NUL, `.`, `..` in `launch`), cached zero-alloc RFC 3339 UTC formatter
  (`+00:00`, AutoSi precision), and bounded (64 KiB) zeroizing seed-datagram
  reassembler for fd 3.
- `writer.blood` — `0o600` (`O_RDWR|O_CREAT|O_EXCL|O_CLOEXEC`) JSONL segment
  writer (`<launch>-native-<gen:04>-<seg:04>.jsonl`), 4 MiB segment rotation,
  10-segment (40 MiB) per-generation retention cap, per-read-batch write
  coalescing (flushed before every `poll()` and rotation), and `std.os.sync`
  on EOF.
- `main.blood` — CLI, `SIG_IGN` on `SIGTERM`/`SIGINT`/`SIGHUP`/`SIGPIPE` until
  stdin EOF, infinite-timeout `poll(2)` loop (0 wakeups/s when quiet), fd 3
  disable/close on `POLLHUP`/`POLLERR`/`POLLNVAL`/0-byte read/`ECONNRESET`,
  16 KiB line cap, `PENDING`/`READY` seed markers, and inline tests (including
  `@budget(max_heap_allocs: 0)` on steady-state `format_record`).

## Build, lint, and test

```sh
cd blood/log-relay
MACOSX_DEPLOYMENT_TARGET=14.0 blood --db <store> --all-errors load .
blood --db <store> lint --dead --entry isocast_log_relay.main
BLOOD_RT_SCRUB=1 BLOOD_RT_NOCACHE=1 MACOSX_DEPLOYMENT_TARGET=14.0 \
  blood --db <store> test --engine native .
MACOSX_DEPLOYMENT_TARGET=14.0 blood --db <store> build \
  --release --opt z --lto full isocast_log_relay.main -o out/isocast-log-relay
strip out/isocast-log-relay
codesign --force --sign - out/isocast-log-relay
```

## Usage & producer-side notes

```sh
isocast-log-relay [--native-log-relay | -h | -V]
```

Accepts either no arguments or `--native-log-relay`, reads
`ISOCAST_NATIVE_RELAY`, native stderr on fd 0, and fragmented seed datagrams on
fd 3 (validated before opening the log file). Producer-side wiring in
`crates/isocast-diagnostics/src/native.rs` (spawning a sibling
`isocast-log-relay` with `posix_spawn` and `.process_group(0)`, plus moving
`SEED` marker writes/health off the daemon state lock and setting a shutdown
flag) is intentionally left to a separate Rust change.
