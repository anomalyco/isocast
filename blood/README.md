# `blood/` — Optional Blood `v0.0.21` Tracks

Optional, standalone companion binaries, plugins, libraries, and formal models
written in [Blood](https://github.com/anomalyco/blood) `v0.0.21` (`#6a1e4800`,
commit `37743b769c9addf5c6ed0357caede6d6e8979992`, MIT).

**Cargo does not depend on Blood.** Nothing in `Cargo.toml`, `crates/`,
`scripts/`, or `.github/` links or invokes `blood/`; standard Rust builds work
without a Blood toolchain installed. Each directory is self-contained and has
its own `README.md`.

## Directories and artifacts

All 10 directories produce **11 optional artifacts** (`5,254,564 B` / `5.01 MiB`
total, plus `isoflac.h` at `5,547 B`), one shared source library (`sdk`), and
one non-shipped formal verification suite (`verify`). Sizes below are stripped
(and ad-hoc-signed on macOS) outputs from `./blood/build-all.sh` on macOS arm64
(Apple Silicon) with `blood 0.0.21 (#6a1e4800)` and
`MACOSX_DEPLOYMENT_TARGET=14.0` (`minos 14.0`).

| Directory | Artifact(s) | Size (B) | Profile / link | Purpose |
|---|---|---:|---|---|
| [`chat-hud/`](chat-hud/) | `isocast-chat-hud` | 538,576 | `-Oz`, full LTO; 6 dylibs, no Metal (macOS-only) | Floating flat-2D `NSPanel` `chat_read` + `REC`/`LIVE`/`COVER` tally HUD; zero chat bytes logged or persisted |
| [`ctl/`](ctl/) | `isocast-ctl` | 597,088 | `-Oz`, full LTO; `libSystem` only | Thin local CLI for hotkeys/scripts; zero log files; `execve`-delegates non-local/full commands to `isocast` |
| [`flac/`](flac/) | `libisoflac.a` (+ `isoflac.h`) | 289,184 (+ 5,547) | `-O3`, thin LTO, `--rt-prefix isoflac` | `caps: []` C11 streaming 16/24-bit FLAC encoder staticlib (`pkg/flac`, 26 `_isoflac_*` exports, `dfLa`/`fLaC` boxes) |
| | `isocast-flac` | 463,584 | `-O3`, full LTO; `libSystem` only | Streaming WAV/PCM ↔ `.flac` (`encode`/`decode`/`verify`/`dfla`) and ISOBMFF `fLaC`+`dfLa` MP4 mux/check CLI |
| | `isocast-audio-qa` | 364,576 | `-O3`, full LTO; `libSystem` only | Offline BS.1770-4 LUFS, 4× true peak, LRA, DC, clipping, dropout, and click/seam CLI (`pkg/audio/verify`) |
| [`log-relay/`](log-relay/) | `isocast-log-relay` | 349,408 | `-Oz`, full LTO; `libSystem` only | Drop-in for `isocastd --native-log-relay`: secret/PEM/URL/device redaction, nonce-tagged seed markers, `0o600` rotation |
| [`mcp/`](mcp/) | `isocast-mcp` | 879,472 | `-Oz`, full LTO; `libSystem` only | Sync-stdio MCP server (7 compact tools + `--tools chat`, packed OpenRPC index); no embedded QuickJS (see below) |
| [`plugins/deck/`](plugins/deck/) | `deck-blood` | 499,584 | `-Oz`, full LTO; `libSystem` only | Single-threaded `std.sys.Poll` replacement for `examples/plugins/deck/deck.py` (with `isocast-plugin.toml`) |
| [`plugins/gain-wasm/`](plugins/gain-wasm/) | `gain-blood.wasm` | 6,276 | `-Oz` + `wasm-opt -Oz`; 0 imports | Experimental flat `wasm32-unknown-unknown` `cdylib` audio-filter spike (gain + SVF + soft-limiter; see below) |
| [`projector/`](projector/) | `isocast-projector` | 521,664 | `-O3`, full LTO; 10 dylibs, no Metal (macOS-only) | Live preview, projector, and multiview presenting shared `IOSurface`s directly on `CALayer.contents` |
| [`sdk/`](sdk/) | *(source library)* | — | `std`-only, zero FFI, zero `std.Unsafe` | `isocast_sdk`: JSON-RPC 2.0 client, `AsyncRpc`, `WatchStream`, `TallyState`, `sanitize_text`, `ChatFeed` |
| [`take-qa/`](take-qa/) | `isocast-take-qa` | 745,152 | `-Oz`, full LTO; `libSystem` only | Strictly read-only `.mp4`/`.mov` (`isoc`/`isw2`), `.session.json`, and NLE (FCPXML/XMEML/OTIO) verifier |
| [`verify/`](verify/) | *(formal models)* | — | `caps: []` lib; not shipped | Exhaustive BFS safety, SCC fair liveness, `verify.breaks` mutants, and `SimFs`/`SimNet` fault simulations |

(`plugins/` has its own index at [`plugins/README.md`](plugins/README.md).)

## Measured highlights and trade-offs (macOS arm64, Blood `v0.0.21`)

All figures below were measured on Apple Silicon (macOS 27.2.1 arm64,
`blood 0.0.21`). Rust comparisons are against the baseline `0.0.16` binaries
(`isocastd` 80.53 MB raw / 61.37 MB stripped, `isocast` 49.07 MB raw /
36.34–36.55 MB stripped, `isocast-rune` 78.62 MB raw / 62.65 MB stripped);
external comparisons use `flac` 1.5.0, FFmpeg/`ffprobe` 9.0.2, and Python 3.9.6.

- **`isocast-projector`:** avoids Apple's per-process Metal/AGX baseline
  (`0` vs `338–348 MB` unmapped graphics). Single 1080p60 fullscreen:
  `20.7` vs `397.2 MiB` `phys_footprint` (`0.2` interrupt wakeups/s with
  `kevent64` `KEVENT_FLAG_IMMEDIATE`). 10-tile multiview fullscreen with
  quarter-refresh `CATransaction` coalescing: `22.4` vs `411.7 MiB`
  `phys_footprint`, `68.0` commits/s, `68.4` vs `205.3` interrupt wakeups/s,
  `78.9` vs `207.1 M` app cycles/s (`405.2` vs `396.3 M` app+WindowServer),
  0 warm heap allocations, Cover-safe slot retirement.
- **`isocast-chat-hud`:** `14.4–16.3 MiB` `phys_footprint` (`--demo`) and
  `20.83 MiB` (live) vs `293.53 MiB` for a bare `CAMetalLayer` `NSPanel`, with
  `0.00` package-idle wakeups/s. Runs outside the Seatbelt plugin sandbox
  because that sandbox denies `com.apple.windowserver.active`.
- **`isocast-log-relay`:** 1 vs 27 dylibs; warmed `phys_footprint` `1,792` vs
  `5,889 KiB`, RSS `2,624` vs `14,672 KiB`, `file_ready` p50 `6.70` vs
  `25.87 ms`, and `765,114` vs `128,287` lines/s on 50k lines with 10 secrets
  (timed on the prior `349,392 B` build before the `+16 B` nonce-marker sync);
  ignores `SIGTERM`/`SIGINT`/`SIGHUP` until stdin EOF.
- **`isocast-mcp`:** 1 vs 11 dylibs; across 18 idle processes, `phys_footprint`
  `30.68` vs `85.68 MiB` (`1,744 KiB`/proc), RSS `50.92` vs `249.12 MiB`,
  `0.000` vs `1.182` wakeups/s; post-`search` / active `phys_footprint`
  `1,840 / 2,288 KiB` vs `24,960 / 26,912 KiB`; cold `init`+`list` p50 `5.67`
  vs `16.05 ms`, first `search` `3.63` vs `62.06 ms`.
  - **Honest caveats:** `isocast-mcp` has **no embedded QuickJS**; the `run`
    tool lazily spawns a short-lived `isocast mcp` child (hard timeout, 16 MiB
    stdout cap), so `run` p50 is `20.44 ms` vs `1.88 ms` in-process (and
    `--tools all`, non-local `--engine`, and `install`/`uninstall` also
    delegate to `isocast`). Its idle floor matches a minimal ~70-line Rust
    `std` stub + 180 KB table (`481,488 B`, `1,632 KiB` `phys_footprint`,
    `5.63 ms` cold `init`+`list`, zero `___ulock_*` imports).
- **`isocast-ctl`:** 1 vs 11 dylibs; `16.1–18.2 M` vs `70.2–85.5 M` retired
  instructions, `5.14–5.85 ms` vs `10.56–12.06 ms` p50 (`--version`, `status`,
  `get`, `hello`, `scene`; `cover` `7.70` vs `11.96 ms`), `1,648–1,776` vs
  `4,688–4,992 KiB` `phys_footprint`, and 0 log files created.
- **`isocast-take-qa`:** `745,152 B` standalone vs `ffprobe` (`253,488 B` plus
  36 direct dylibs / `37.5 MiB` closure); 0 mutating filesystem or socket
  imports. 1 h MP4 (384,750 samples): `4.90 ms` vs `38.65 ms` (format+streams)
  and `2,289.11 ms` (`+packets` JSON), peak footprint `1,904` vs `32,225 KiB`.
  Sparse 5 GB `co64` MP4: `4.60` vs `28.90 ms` (`2,816 KiB` RSS).
- **`flac/`:** bit-exact on 13/13 48 kHz WAVs (16/24-bit, 1/2/4/8 ch) and 8/8
  `fLaC`+`dfLa` MP4s; 0 heap allocations over 1 h in-memory (42,188 frames).
  Interleaved 10 min 48 kHz 24-bit stereo speech (1 thread, under load):
  `libisoflac.a` `202.0 MB/s` (in-memory), `isocast-flac` `198.0 MB/s`
  (`3.5 MiB` RSS, ratio `0.7162`) vs `flac -5 -j1` `119.6 MB/s` (`0.7156`) and
  `ffmpeg -cl 5` `151.0 MB/s` (`23.8 MiB`, `0.7167`). `isocast-audio-qa`
  matches `ffmpeg ebur128=peak=true` within `0.05 LU` with `3.76` vs `37.93 ms`
  startup, **but** holds a whole-file `Buffer` (`223 MiB` vs `23.5 MiB` RSS on
  600 s audio).
- **`deck-blood`:** `1.78 MiB` `phys_footprint` direct (`2.03 MiB` in Seatbelt)
  vs `12.52 MiB` for `python3 deck.py`; `0.00` vs `1.97` idle wakeups/s; first
  RPC p50 `2.75` vs `76.80 ms` (`14.36` vs `159.24 ms` under `sandbox-exec`);
  passes Seatbelt on macOS 27 where the `/usr/bin/python3` Xcode shim exits 71.
- **`gain-blood.wasm` (spike — keep Rust `#![no_std]`):** `6,276 B` (`3,238 B`
  gzipped; `8,204 B` before `wasm-opt`, `5,525 B` after `wasm-metadce`) vs a
  matched Rust `#![no_std]` build at **`1,886 B`** (`1,183 B` gzipped — Blood
  is `3.33×` larger raw / `2.74×` larger gzipped due to its `~5.5 KB` `wasm32`
  runtime/trap floor). It also exposes a flat core-WASM C ABI rather than a
  `wasm32-wasip2` `wit/plugin.wit` component, so it cannot replace
  `examples/plugins/gain/*.wasm` without a host adapter in `isocast-wasm`.
- **`verify/`:** `482,771` states, `1,986,636` edges, and `2,338` SCCs in
  `426.75 ms`; `20` `Proof.Proved` verdicts (`0` `Bounded`), `57`
  `verify.breaks` counterexamples (43 safety, 6 liveness lassos, 1 naive-fix
  TOCTOU, 7 mutants), `1,200` `sim_fs_cut_sweep` crash checks, and `SimNet`
  `NetFaults` across 16 seeds.

## Why the core stays in Rust

`isocastd`, hardware encoders, real-time audio, the unified crash-safe MP4
muxer (`isocast-mux`), the GPU compositor, and all cryptography/TLS remain in
Rust:

- **Private Darwin symbols:** Blood `v0.0.21`'s runtime directly imports
  `___ulock_wait` and `___ulock_wake` in every native artifact above
  (plus `_sched_yield`, and `_dlsym` in several targets), even single-threaded binaries with no `Mutex` or
  `PoolTasks`. `std.sys.Fs.list` also imports `___getdirentries64` (seen in
  `isocast-take-qa`) instead of `opendir`/`readdir`. Those private symbols block
  Mac App Store submission.
- **No priority-inheritance mutex:** Blood `v0.0.21` lacks a
  priority-inheritance mutex for real-time audio, capture, and encoder-pacing
  critical sections. Run `libisoflac.a` only on a dedicated worker thread,
  never inside a real-time audio callback.
- **Unaudited crypto and TLS:** Blood `v0.0.21` marks `std.crypto`, BLAKE3 in
  `std.hash`, `pkg/tls`, and packages built on them as early pre-alpha and
  unaudited (not for production). Streaming/remote TLS, authentication, and
  credential storage stay in Rust.
- **No Windows `.lib` for `staticlib` (and platform gaps):** in `v0.0.21`,
  `--emit staticlib` refuses `x86_64-pc-windows-msvc` (no `.lib` writer; only
  `cdylib` `.dll`) and `x86_64-apple-darwin` (`rc=1`). On macOS arm64,
  `--emit staticlib --rt-prefix ... --lto full` emits LLVM bitcode `prelink.o`
  and drops prefixed runtime-hook aliases (`--lto thin` is required). Linux ELF
  `staticlib` is supported by the compiler but untested here. Core capture,
  hardware encoding, `wgpu` compositing, and `isocast-mux` must ship uniformly
  on macOS, Windows, and Linux with no Blood toolchain requirement.

## Optional sibling-binary hooks in Rust

All Rust integration is optional, runtime-only, and falls back to the built-in
Rust binary when no Blood helper is installed (no Cargo or link-time coupling):

- **`isocast-log-relay` (Unix, `crates/isocast-diagnostics/src/native.rs`):**
  when the sibling-relay hook is present, `ISOCAST_LOG_RELAY=self` forces
  `current_exe()`, and any other non-empty `ISOCAST_LOG_RELAY` value is used
  verbatim. Otherwise a sibling `isocast-log-relay` next to the executable is
  selected only if it is a regular, non-symlink executable file
  (`mode & 0o111 != 0`), falling back to `current_exe()`. It is always spawned
  with `--native-log-relay`.
- **`isocast-projector` (macOS, local engine only,
  `crates/isocast-rune/src/projectors/window.rs`):** when the projector hook is
  present, `ISOCAST_PROJECTOR_BIN=rune` forces the built-in viewer, and any
  other non-empty value selects an explicit executable path (warning and
  falling back if not executable). Otherwise it checks executable
  `../Helpers/isocast-projector` and then sibling `isocast-projector`, falling
  back to `current_exe()` with `--engine local --projector`,
  `ISOCAST_PROJECTOR_ID`, and stdin `Projectors` JSONL. Remote engines always
  use the built-in viewer.
- **Reverse delegation and standalone tools:** `isocast-ctl` and `isocast-mcp`
  locate `isocast` via `ISOCAST_CLI`, a sibling binary, then `PATH`. To install
  `deck-blood` as a plugin bundle, run `./blood/plugins/deck/build.sh` and
  `isocast plugin add blood/plugins/deck/out/plugin --allow`. `libisoflac.a` is
  not yet wired into `crates/isocast-mux`; see [`flac/README.md`](flac/README.md)
  for the opt-in MP4 hook (`fLaC`+`dfLa` is MP4-only, not `.mov`).

## Building, checking, and testing

Requires `blood` `0.0.21` (with its sibling `std-store`) and Clang 16+.
`gain-wasm` also needs a `wasm32`-capable `clang` and `wasm-ld` (auto-detected
from `PATH` or `rustup`, or set `BLOOD_WASM_LD`), plus optional `wasm-opt`.
`mcp` `--check` uses stdlib-only `python3`.

```sh
# Build, check (lint + dead code + gen_openrpc.py --check), and test all tracks;
# installs the 11 artifacts plus isoflac.h into ./dist-blood.
./blood/build-all.sh --out ./dist-blood --test --check

# Also fetch blood/verify/pkg/verify (if not staged) and run formal models.
./blood/build-all.sh --only verify --with-verify --test --check

# Run one track (sdk, chat-hud, ctl, flac, log-relay, mcp, plugins,
# deck, gain-wasm, projector, take-qa, verify) with a custom compiler/wrapper.
BLOOD=/path/to/blood ./blood/build-all.sh --only take-qa --test --check

# Stage upstream pkg/{flac,audio} and pkg/verify offline from a local checkout.
./blood/build-all.sh --blood-src /path/to/anomalyco-blood --with-verify --test
```

Notes:
- Without `--out`, each track writes into its own gitignored `out/` directory.
- `flac` stages SHA-256-pinned `pkg/{flac,audio}` (54 files, `714,898 B`, MIT)
  via `flac/fetch-pkgs.sh` when missing. `verify` skips fetching
  `pkg/verify` (20 files, `430,813 B`, MIT) unless `--with-verify` is passed or
  `blood/verify/pkg/verify` is already present.
- `chat-hud` and `projector` are skipped cleanly on non-Darwin hosts; `flac` is
  skipped on non-`arm64` macOS. On Windows, `ctl`, `log-relay`, and `deck` are
  also skipped cleanly (see [Windows x64](#windows-x64)).
- On macOS, `build-all.sh` defaults `MACOSX_DEPLOYMENT_TARGET=14.0`, strips and
  ad-hoc-signs every executable, verifies `codesign --verify --strict` and
  `LC_BUILD_VERSION` `minos`, checks `libSystem.B.dylib`-only linkage (or
  absence of `Metal.framework` for `chat-hud` and `projector`), and cleans its
  `mktemp` scratch directory on `EXIT`.
- When sharing a single `--db` store, Blood `v0.0.21` binds it to one checkout
  root and warns while checking the previous root if you switch directories
  without reloading. `build-all.sh` runs `blood --all-errors load .` on every
  root switch and invokes `BLOOD` sequentially (safe for locking wrappers).

### Windows x64

Requires the official `blood-0.0.21-windows-x86_64.zip` release, LLVM/Clang 16+
(with `lld-link.exe`, plus `wasm-ld.exe` for `gain-wasm`), MSVC C++ Build Tools,
and the Windows SDK. `blood/build-windows.ps1` works in Windows PowerShell 5.1
and PowerShell 7+, keeps `--db` and `BLOOD_CACHE_DIR` outside the checkout by
default, and verifies `pkg/{flac,audio}` and `pkg/verify` against their pinned
SHA-256 manifests (`./blood/build-all.sh` also works from Git Bash):

```powershell
# Build, check, and test all Windows-supported tracks (including verify).
.\blood\build-windows.ps1 -OutDir .\dist-blood -WithVerify -Check -Test

# Run one track with an explicit compiler and offline anomalyco/blood checkout.
.\blood\build-windows.ps1 -Blood C:\path\to\blood.exe -BloodSrc C:\path\to\blood-src -Only flac -Check -Test
```

- **Supported on Windows x64:** `take-qa` (`isocast-take-qa.exe`), `flac`
  (`isoflac.dll` + `isoflac.lib` import library via `--emit cdylib`, `isoflac.h`,
  `isocast-flac.exe`, `isocast-audio-qa.exe`), `gain-wasm` (`gain-blood.wasm`),
  `verify` (formal models), `sdk` (pure helpers, `resolve_socket_path`, and
  framing tests over `127.0.0.1` loopback), and `mcp` (`isocast-mcp.exe` for
  offline `search`/resources and delegation to `isocast.exe`).
- **Windows IPC and platform limits:** `isocastd` listens on owner-only,
  SID-verified Windows named pipes (`crates/isocast-ipc`), while Blood's
  `std.sys.Unix` returns `ENOSYS` on Windows. `isocast-mcp.exe` and `sdk`
  therefore cannot connect directly to a local Windows `isocastd` yet (run
  `isocast mcp` for daemon-backed tools). `ctl` (POSIX `signal`/`execve` + Unix
  socket), `log-relay` (POSIX `signal`/`fcntl`/`poll`; Rust hook is
  `#[cfg(unix)]`), and `deck` (`getppid` + Unix socket; `isocastd` refuses
  process plugins on Windows) are skipped, along with macOS-only `chat-hud` and
  `projector`. Blood `v0.0.21` links the dynamic CRT (`/MD`), so shipped
  Windows binaries require `vcruntime140.dll`.

## Why there is no root `blood/workspace.blood`

A root `blood/workspace.blood` is intentionally omitted for Blood `v0.0.21`:

1. **No nested workspaces or optional members:** `flac/` and `verify/` have
   their own `workspace.blood` (no root `package.blood`), so listing them in
   `members` fails with `error: manifest missing: ./flac/package.blood`.
   Flattening their gitignored `pkg/` directories into a root workspace breaks
   `blood load .` on a fresh checkout (`is not a directory inside the
   checkout`), and `Workspace.default` has no effect yet in `v0.0.21`.
2. **Breaks per-directory `c_sources` builds under `--db`:** when
   `plugins/gain-wasm` or `projector` is listed in an ancestor
   `blood/workspace.blood`, running `blood load .` then `blood build` from
   inside that directory with a shared `--db` emits a workspace-root mismatch
   warning and drops the member's `c_sources` (`plugins/gain-wasm/build.sh`
   fails linking `isogain_state_slot`; `projector` fails linking `_isoproj_*`).
   Other listed members (`ctl`, `take-qa`, `sdk`) also emit member hints and
   `--db` mismatch warnings on their documented standalone commands.
3. **Avoids partial-workspace drift and cross-target coupling:**
   `chat-hud/build.sh` and `plugins/deck/build.sh` switch to `blood/` and run
   `lint .` / `test .` over every member whenever `blood/workspace.blood`
   exists (which would also create an unignored `blood/.blood/` store without
   `--db`). Keeping `blood/workspace.blood` absent lets those two scripts stage
   temporary `sdk` workspaces cleanly and keeps `blood/build-all.sh` as the
   single entry point across all 10 directories.
