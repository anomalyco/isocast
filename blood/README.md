# Blood companions (v0.0.28)

These standalone tools, plugins and models use [Blood v0.0.28](https://github.com/anomalyco/blood/releases/tag/v0.0.28)
(commit `c3b7430d145ebedb7248e0b92a86780d14c8c211`, MIT). **Cargo builds work
without Blood.** The Rust integration discovers optional helpers at runtime.

## Directories and artifacts

On macOS arm64 the ten directories provide eleven artifacts plus `isoflac.h`,
a shared source library (`sdk`) and the formal models (`verify`). Run
`./blood/build-all.sh --out ./dist-blood` to see sizes for your toolchain and
platform. The table describes the default macOS profiles.

| Directory | Artifact(s) | Profile / link | Purpose |
|---|---|---|---|
| [`chat-hud/`](chat-hud/) | `isocast-chat-hud` | `-Oz`, full LTO; no Metal (macOS-only) | Floating flat-2D `NSPanel` `chat_read` + `REC`/`LIVE`/`COVER` tally HUD; zero chat bytes logged or persisted |
| [`ctl/`](ctl/) | `isocast-ctl` | `-Oz`, full LTO; `libSystem` only | Thin local CLI for hotkeys/scripts; zero log files; `execve`-delegates non-local/full commands to `isocast` |
| [`flac/`](flac/) | `libisoflac.a` (+ `isoflac.h`) | `-O3`, thin LTO, `--rt-prefix isoflac` | `caps: []` C11 streaming 16/24-bit FLAC encoder staticlib (`pkg/flac`, 26 `_isoflac_*` exports, `dfLa`/`fLaC` boxes) |
| | `isocast-flac` | `-O3`, full LTO; `libSystem` only | Streaming WAV/PCM ↔ `.flac` (`encode`/`decode`/`verify`/`dfla`) and ISOBMFF `fLaC`+`dfLa` MP4 mux/check CLI |
| | `isocast-audio-qa` | `-O3`, full LTO; `libSystem` only | Offline BS.1770-4 LUFS, 4× true peak, LRA, DC, clipping, dropout, and click/seam CLI (`pkg/audio/verify`) |
| [`log-relay/`](log-relay/) | `isocast-log-relay` | `-Oz`, full LTO; `libSystem` only | Drop-in for `isocastd --native-log-relay`: secret/PEM/URL/device redaction, nonce-tagged seed markers, `0o600` rotation |
| [`mcp/`](mcp/) | `isocast-mcp` | `-Oz`, full LTO; `libSystem` only | Sync-stdio MCP server (7 compact tools + `--tools chat`, packed OpenRPC index); no embedded QuickJS |
| [`plugins/deck/`](plugins/deck/) | `deck-blood` | `-Oz`, full LTO; `libSystem` only | Single-threaded `std.sys.Poll` replacement for `examples/plugins/deck/deck.py` (with `isocast-plugin.toml`) |
| [`plugins/gain-wasm/`](plugins/gain-wasm/) | `gain-blood.wasm` | `-Oz`, optional `wasm-opt -Oz`; 0 imports | Experimental flat `wasm32-unknown-unknown` `cdylib` audio-filter spike (gain + SVF + soft-limiter) |
| [`projector/`](projector/) | `isocast-projector` | `-O3`, full LTO; no Metal (macOS-only) | Live preview, projector, and multiview presenting shared `IOSurface`s directly on `CALayer.contents` |
| [`sdk/`](sdk/) | *(source library)* | `std`-only, zero FFI, zero `std.Unsafe` | `isocast_sdk`: JSON-RPC 2.0 client, `AsyncRpc`, `WatchStream`, `TallyState`, `sanitize_text`, `ChatFeed` |
| [`take-qa/`](take-qa/) | `isocast-take-qa` | `-Oz`, full LTO; `libSystem` only | Strictly read-only `.mp4`/`.mov` (`isoc`/`isw2`), `.session.json`, and NLE (FCPXML/XMEML/OTIO) verifier |
| [`verify/`](verify/) | *(formal models)* | `caps: []` lib; not shipped | Exhaustive BFS safety, SCC fair liveness, `verify.breaks` mutants, and `SimFs`/`SimNet` fault simulations |

(`plugins/` has its own index at [`plugins/README.md`](plugins/README.md).)

## Runtime and platform limits

- **macOS 14.4 or later for Blood companions.** The runtime uses the public
  `os_sync_wait_on_address` API. The build rejects earlier deployment targets
  (Blood otherwise silently selects 15.0) and checks `nm -u` for any remaining
  private `__ulock_*` imports. `std.sys.Fs.list` still uses `__getdirentries64`,
  visible as `___getdirentries64` in `isocast-take-qa`; review that private
  symbol before Mac App Store distribution. On macOS 14.0–14.3 automatic
  relay discovery leaves the built-in Rust relay in use (via
  `isocast_diagnostics::native::macos_at_least(14, 4)`). The standalone
  projector is not bundled yet; wire the same check into `projector_exe`
  before bundling it.
- **x86-64 baseline.** Unix and Windows builds default to `BLOOD_CPU=generic`
  so they can run on processors without AVX2 or x86-64-v3. Set `BLOOD_CPU`
  explicitly to target a different CPU.
- **Audio and long-running workers.** Keep FLAC encoding on a worker thread,
  outside real-time callbacks. [blood#2670](https://github.com/anomalyco/blood/issues/2670)
  tracks memory growth when one thread allocates small blocks and another
  frees them. Check sustained memory use before adopting that pattern.
- **Delegation and plugin ABI.** `isocast-mcp` delegates `run` to a short-lived
  `isocast mcp` child; it has no embedded QuickJS. `gain-blood.wasm` exports a
  flat core-WASM C ABI. Using it as a `wit/plugin.wit` component would require
  a host adapter.

## Optional sibling-binary hooks in Rust

All Rust integration is optional, runtime-only, and falls back to the built-in
Rust binary when no Blood helper is installed (no Cargo or link-time coupling):

- **`isocast-log-relay` (Unix, `crates/isocast-diagnostics/src/native.rs`):**
  `ISOCAST_LOG_RELAY=self` forces
  `current_exe()`, and any other non-empty `ISOCAST_LOG_RELAY` value is used
  verbatim. Otherwise a sibling `isocast-log-relay` next to the executable is
  selected only if it is a regular, non-symlink executable file
  (`mode & 0o111 != 0`), falling back to `current_exe()`. It is always spawned
  with `--native-log-relay`.
- **`isocast-projector` (macOS, local engine only,
  `crates/isocast-rune/src/projectors/window.rs`):**
  `ISOCAST_PROJECTOR_BIN=rune` forces the built-in viewer, and any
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

On macOS arm64 and Linux x86-64/arm64, run these from the repository root.
Install Clang 16+ and LLD (`brew install llvm lld` or `apt install clang lld`).
`gain-wasm` needs a Clang with the `wasm32` backend and `wasm-ld`; `wasm-opt`
is optional. The MCP index check uses Python 3.11+ (`PYTHON` overrides discovery).

```sh
# Install the pinned compiler, or check an existing installation without network access.
./scripts/blood-toolchain.sh
./scripts/blood-toolchain.sh --offline --print-bin

# Build, lint, check the generated MCP index and package checksums, and run tests.
./blood/build-all.sh --out ./dist-blood --test --check --with-verify

# Select individual tracks. Repeat --only to combine them.
./blood/build-all.sh --only sdk --only mcp --check --test

# Use an existing compiler and a local upstream checkout for offline package staging.
BLOOD_BIN=/path/to/blood ./blood/build-all.sh --blood-src /path/to/source --with-verify --test
```

[`scripts/blood-toolchain.sh`](../scripts/blood-toolchain.sh) reads
[`.blood-version`](.blood-version) and checks the release archive against
[`toolchain.sha256`](toolchain.sha256) before extraction. The default install
is `.toolchain/blood-0.0.28/`; use `--dir DIR` to install elsewhere. Keep
`blood` beside `std-store/`. `--print-bin` prints the absolute compiler path
for `BLOOD_BIN`. The installer checks the version and the target-specific
compiler ID even for an override.

[`scripts/b`](../scripts/b) runs automatically on Unix. It keeps the caller's
working directory and serializes builds at `nice -n 19`. For example, from
`blood/sdk`, run `../../scripts/b check .`. Each checkout gets a separate
store under `~/.cache/isocast/blood/` by default. Set `BLOOD_STORE_ROOT` and
`BLOOD_LANE` to select a store; `BLOOD_SLOTS` sets the shared slot count
(default 1). Use the same count for all callers. The default timeout is 600 s
(`BLOOD_TIMEOUT_SEC`) and the disk floor is 60 GiB (`BLOOD_MIN_FREE_GB`).
Above `BLOOD_MAX_STORE_MB` (default 2048), the wrapper runs `blood cache prune`.
If the managed database still exceeds twice that limit, it resets the whole
database. `scripts/b --prune` requests a prune immediately.

- `--out` collects the artifacts in one directory. Without it each track uses
  its own ignored `out/`. macOS builds strip and ad-hoc sign executables,
  check `minos` and verify linkage, including the no-Metal constraint on the
  HUD and projector.
- `flac/fetch-pkgs.sh` stages `pkg/flac` and `pkg/audio` when missing.
  `verify/fetch-verify.sh` stages `pkg/verify` with `--with-verify`; otherwise
  the models run only if already staged. Both scripts verify SHA-256 manifests
  and use the pinned upstream commit or `--blood-src` (`BLOOD_SRC`).
- Linux skips the macOS HUD and projector. Windows also skips `ctl`, `log-relay`
  and `deck`.

[Blood CI](../.github/workflows/blood.yml) builds, checks, tests and smoke-tests
the supported artifacts on all four targets. It runs for relevant paths on
`main`, `ci/full/**` and fork pull requests, or by manual dispatch. Internal
pull requests use the [merge gate](../scripts/gate.py). A Blood-only change
runs `scripts` and `blood` on the build host. Changes to the toolchain pins,
gate definitions, shared protocol or MCP index inputs, and mixed Rust/Blood
changes run the full gate. The gate uses a scratch copy; set
`ISOCAST_BLOOD_TOOLCHAIN_DIR` or `ISOCAST_BLOOD_SRC` to paths on the build
host to reuse an installation or upstream checkout.

### Windows x64

Requires the official `blood-0.0.28-windows-x86_64.zip` release, LLVM/Clang 16+
(with `lld-link.exe`, plus `wasm-ld.exe` for `gain-wasm`), MSVC C++ Build Tools,
and the Windows SDK. Verify the archive against `blood/toolchain.sha256` and
extract it into `.toolchain/blood-0.0.28/`, preserving `bin/blood.exe` and
`share/blood/std-store/sysroot.k2`. `blood/build-windows.ps1` discovers this
layout or accepts an explicit `-Blood` path. It works in Windows PowerShell 5.1
and PowerShell 7+, keeps `--db` and `BLOOD_CACHE_DIR` outside the checkout by
default, and verifies `pkg/{flac,audio}` and `pkg/verify` against their pinned
SHA-256 manifests:

```powershell
# Build, check, and test all Windows-supported tracks (including verify).
.\blood\build-windows.ps1 -OutDir .\dist-blood -WithVerify -Check -Test

# Run one track with an explicit compiler and offline anomalyco/blood checkout.
.\blood\build-windows.ps1 -Blood C:\path\to\bin\blood.exe -BloodSrc C:\path\to\blood-src -Only flac -Check -Test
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
  `projector`. Blood `v0.0.28` links the dynamic CRT (`/MD`), so shipped
  Windows binaries require `vcruntime140.dll`.

## Workspace layout

`pkg/` is a standalone Blood workspace (`blood/pkg/workspace.blood`,
`members: ["**"]`) of reusable, pluggable libraries mirroring
`anomalyco/blood/pkg/`: folder names match dotted package names and namespaces,
library packages contain no `main`, and every package outside `pkg/isocast/`
carries no Isocast-specific coupling.

| Package | `caps` | Purpose |
|---|---|---|
| `mediatime` | `[]` | `141,120,000 Hz` exact rational clock, wide rescale, `PauseMap`, SMPTE timecode, 2nd-order DLL |
| `frame` | `[]` | Pixel/sample formats, `ColorInfo`/HDR, packed `Token`, `SlotPool`, lock-free SPSC `TokenRing`, `Epoch` |
| `codec`, `codec.hub` | `[]` | Pluggable `VideoEncoder`/`AudioEncoder` (and decoder) services, linear handles, `Sim`/`Disabled`/`EpochGate`, sans-I/O encode-once fan-out with ABR isolation |
| `h264`, `hevc`, `av1`, `aac` | `[]` | Pure bitstream parsers/packers (Annex-B/AVCC/HVCC, SPS/PPS/VPS/OBU, `avcC`/`hvcC`/`av1C`, ADTS/ASC/`esds`, SEI HDR) |
| `mp4` | `[]` | Sans-I/O ISOBMFF MP4/MOV/fMP4 writer, hybrid flat finalizer, proactive rollover, and `isw2` crash recovery |
| `rtmp` | `[]` | Sans-I/O RTMP v3, Enhanced RTMP v2, FLV, AMF0, multitrack VOD audio, token-bucket pacer, GOP-aware shedder |
| `capture`, `display`, `mediagraph` | `[]` | Pluggable capture and multi-display/projection sink services (`OcclusionPolicy`, `KeyFill`, `Warp`, `SourceHealth`), typed DAG, demand propagation, IRL auto-failover, and 8-resource load governor |
| `mediaio`, `mediaio.posix` | `[]` / `[.Fs]` | Positioned scatter-gather storage service (`Sim`/`Disabled`) and macOS/Linux `pwritev`, `F_NOCACHE`, barrier/full sync, atomic write, volume probe, and `opendir`/`readdir` leaf |
| `tlsx`, `tlsx.awslc` | `[]` / `[.Random]` | Sans-I/O TLS 1.2/1.3, X.509 mTLS, and DTLS 1.2 + SRTP service (`Sim`/`Disabled`) and pinned `anomalyco/awslc` `v5.19.0-1` C11 provider |
| `mpegts` | `[]` | Sans-I/O MPEG-TS muxer/demuxer (PAT/PMT/PCR/PES, CRC-32, 2-packet resync, CC recovery, 33-bit wrap, 1,316 B SRT datagrams) |
| `mkv` | `[]` | Sans-I/O crash-safe Matroska (RFC 9559) and WebM muxer and scanner (`Cues`, chapters, HDR `Colour`, H.264/HEVC/AV1/VP9/FFV1/ProRes + AAC/Opus/FLAC/PCM) |
| `rtp`, `webrtc` | `[]` | Sans-I/O RFC 7983 demux, RTP/RTCP, H.264/HEVC/Opus packetizers, `epoch`-safe `RtxBuffer`, `JitterBuffer`, pluggable `Srtp`/`Mac` services, STUN/ICE-lite, SDP, and WHIP/WHEP signaling |
| `obsws` | `[]` | Sans-I/O RFC 6455 WebSocket + obs-websocket v5 session (117 typed commands, 4 KiB pre-auth cap, `Origin` check, SHA-256 auth, `RequestBatch`) |
| `secrets` | `[]` | Redacted, zeroizing `Secret` wrapper and pluggable `Secrets` service (`Disabled`/`Memory`) |
| `chat`, `chat.{twitch,youtube,kick}` | `[]` | Sanitized normalized chat/event `Hub` (multi-consumer cursors, dedup, moderation purge incl. quotes/pins, JSON/SSE) + sans-I/O Twitch IRCv3/EventSub, YouTube Live Chat, and Kick Pusher adapters |
| `platform`, `platform.{twitch,youtube}` | `[]` | Pluggable account/stream-sync service, OAuth 2.0 PKCE S256 & device-code helpers, `rank_ingests`, and sans-I/O Twitch Helix & YouTube Data API v3 Live adapters |
| `frame.iosurface` / `frame.dmabuf` | `[]` | Shared zero-copy `(bank, slot, gen)` surface registries for macOS (`IOSurface`/`CVPixelBuffer`) and Linux (DMA-BUF + `memfd` fallback) |
| `compositor`, `compositor.metal` | `[]` / `[.Fs]` | Resolution-independent scene planner (demand sizing, passthrough, occlusion culling, `KeyAlpha`, multi-scale output pyramid) + render-only Metal 3 executor (zero `MTLComputeCommandEncoder`, `MTLBinaryArchive`) |
| `codec.vt`, `codec.audiotoolbox` | `[]` | macOS VideoToolbox (H.264, HEVC Main/Main10, ProRes, zero-copy `frame.iosurface`) and AudioToolbox AAC-LC (with priming info) |
| `codec.nvenc` | `[]` | Linux NVENC 13.0 (runtime `dlopen`, H.264/HEVC/Main10, `GpuLoadHint.Constrained`, MIT `nvEncodeAPI.h`, Vulkan `OPAQUE_FD` + `memfd`) |
| `audiograph`, `audiograph.coreaudio` | `[]` / `[.Scheduler]` | Zero-alloc 128-frame planar SIMD RT audio DAG (256-phase ASRC, EQ/gate/comp/sidechain/limiter, `ExternalInsert`, full-DAG PDC, BS.1770-4 + SHM meters, `Framer`) + CoreAudio leaf |
| `capture.sck`, `capture.avf` | `[]` | macOS ScreenCaptureKit (bounded borrow + spill, `hidden_apps`) and AVFoundation camera leaves |
| `display.calayer` | `[]` | Zero-Metal macOS `CALayer` `IOSurface` presenter (`420v`/`x420`/`BGRA`, `OcclusionPolicy`, `Blackout`/`Clear`/`Freeze`, hot-plug) |
| `mediaio.win` | `[.Fs]` | Windows `mediaio.Storage` leaf (UTF-16, reparse rejection, `>4 GiB` offsets, `FlushFileBuffers`, atomic replace, volume probe) |
| `ipc`, `ipc.unix`, `ipc.winpipe` | `[]` / `[.Fs, .Net]` | NDJSON/length framing, bounded `Outbox`, zero-syscall SHM seqlock service, POSIX `shm_open` + peer-UID leaf, and Windows protected owner-SID DACL SHM + named-pipe leaf |
| `reactor`, `reactor.posix`, `reactor.iocp` | `[]` / `[.Fs, .Net, .Clock]` | Non-blocking single-thread reactor service (`Sim`/`Disabled`), macOS `kqueue`/Linux `epoll` leaf (`TCP_NODELAY`, `TCP_NOTSENT_LOWAT`), and Windows IOCP leaf (named pipes + TCP/UDP) |
| `rtp.awslc`, `webrtc.awslc` | `[]` | RFC 3711/7714 SRTP/SRTCP and STUN HMAC-SHA1 providers over pinned `anomalyco/awslc` `v5.19.0-1` (unaudited framing glue) |
| `rtsp`, `mdns` | `[]` | Sans-I/O RTSP 1.0 client (TCP interleaved `$`, Basic/Digest, credential isolation) and RFC 6762/6763 mDNS/DNS-SD |
| `replay`, `nle` | `[]` | Zero-reencode `epoch`-safe compressed-GOP replay buffer and FCPXML/XMEML (Premiere/Resolve)/OTIO timeline exporter |
| `layout`, `typeset`, `typeset.coretext` | `[]` | Responsive Flex/Grid/anchor/safe-area/snap/FLIP layout engine + pluggable text/lyrics/chat-overlay shaper and macOS CoreText leaf (no `AppKit`/`Metal`) |
| `redact` | `[]` | Linear-time secret/URL/PEM/JSON scrubber and zero-alloc `FlightRecorder` |
| `isocast.{proto,control,history,cues,templates,obs,library,remote}` | `[]` | JSON-RPC 2.0 + `Setup` v1 + explicit `Caller` auth, single-writer reducer, SHA-256 history journal, cues/show-log/chapters/`DataStore`, 7 advisor-clean starter templates, clean-room OBS importer, and collections/hotkeys/roots/projects/plugin-manifest policy |
| `frame.dxgi`, `compositor.d3d11` | `[]` / `[.Fs]` | Windows D3D11 `(bank, slot, gen)` surface registry (NT-handle sharing, WARP split-`P010` fallback) and C11 render-only D3D11 compositor with offline `fxc.exe` SM5 `.cso` shaders (no `wgpu`, DXC, DXIL, or `d3dcompiler_47.dll`) |
| `compositor.vulkan` | `[.Fs]` | Linux Vulkan 1.3 dynamic-rendering compositor (runtime `dlopen`, offline GLSL -> SPIR-V, `VK_EXT_global_priority`, `VkPipelineCache`, zero-copy `OPAQUE_FD` export + `memfd` fallback) |
| `codec.vaapi`, `codec.mf` | `[]` | Linux VA-API (runtime `dlopen`, 4-deep async ring; awaiting AMD/Intel hardware qualification) and Windows Media Foundation (runtime `LoadLibraryExW`, AAC-LC + H.264/HEVC/AV1 MFTs) |
| `audiograph.wasapi`, `audiograph.pipewire` | `[.Scheduler]` | Windows WASAPI (shared-mode + per-process loopback + MMCSS) and Linux PipeWire (runtime `dlopen`, capture/render/monitor/per-app) RT audio leaves |
| `capture.dxgi`, `capture.v4l2`, `capture.pipewire` | `[]` | Windows DXGI Desktop Duplication, Linux V4L2 camera (`VIDIOC_EXPBUF` + `YUYV -> NV12`), and Linux PipeWire `Video/Raw` capture (DMA-BUF + automatic `MemFd`/SHM fallback) |
| `display.dcomp` | `[]` | Windows DXGI flip-model / DirectComposition presenter (`OcclusionPolicy`, `Blackout`/`Clear`/`Freeze`, `WDA_EXCLUDEFROMCAPTURE`) |
| `typeset.dwrite`, `typeset.pango` | `[]` | Windows DirectWrite/D2D1/WIC (no `MSVCP140.dll`) and Linux Pango/Cairo (runtime `dlopen`, no `-dev` headers required) premultiplied BGRA8 text shapers |
| `secrets.{keychain,wincred,secretservice}` | `[]` | Native OS credential stores: macOS login Keychain (prompt-free), Windows Credential Manager, and Linux Secret Service (runtime `dlopen`) |
| `srt` | `[]` | Pure sans-I/O SRT v1.5 live-mode (HSv5, TSBPD, ARQ, `TLPKTDROP`), multi-link `Bond`, and SRTLA2 framing (from `draft-sharabayko-srt-01` and `draft-pjeweb-srtla2`; fail-closed on encrypted packets without a `Crypto` provider) |
| `capture.mf`, `capture.wgc` | `[]` | Windows Media Foundation camera capture (runtime `LoadLibraryExW`) and `Windows.Graphics.Capture` per-window/display capture (no `MSVCP140.dll`) |
| `display.wayland` | `[]` | Zero-GPU-context Linux Wayland presenter (runtime `dlopen`, `xdg-shell`, `zwp_linux_dmabuf_v1` + `wl_shm` fallback, `OcclusionPolicy`, no `-dev` headers) |
| `codec.openh264` | `[]` | Cross-platform runtime-`dlopen`/`LoadLibraryExW` Cisco OpenH264 2.5/2.6 software H.264 encoder (BSD-2-Clause C ABI, version-checked, never bundled) |
| `srt.awslc` | `[]` | SRT `Crypto` provider (PBKDF2-HMAC-SHA1, RFC 3394 AES-KW, AES-128/192/256-CTR, even/odd key rotation) over pinned `anomalyco/awslc` `v5.19.0-1` (unaudited framing glue) |
| `platform.kick` | `[]` | Sans-I/O Kick public API v1 adapter (OAuth 2.1 PKCE, channels, categories, users, redacted ingest) |
| `slides` | `[]` | Lyrics/stanza and ChordPro parser (with semitone transpose), arrangements, service order, 2-line lower-third splitter, and synced audience / lower-third / stage-confidence presenter |
| `osc`, `midi` | `[]` | Sans-I/O OSC 1.0/1.1 codec (bounded pattern matcher, SLIP framing) and MIDI 1.0 streaming parser/encoder (running status, interleaved RT, bounded SysEx, MMC/MSC, action/fader mapper) |
| `isocast.advisor` | `[]` | Deterministic 51-rule pipeline advisor across 9 categories with quantified impact, ranked typed fixes, and JSON output |

`apps/isocastd/` builds the experimental standalone macOS arm64 engine daemon
`isocastd-blood` (embedding the offline-compiled `compositor.metallib`, no
`AppKit` or `WebKit`, not yet bundled or used by default; Rust `isocastd`
remains the shipping engine). `apps/isocast-ui/` builds the experimental macOS arm64 `pkg/ui` desktop shell `isocast-ui-blood` (with native `CALayer` video and SHM-meter slots), and `apps/vaapi-smoke/` builds the standalone Linux `vaapi-smoke` hardware-check CLI.

`build-all.sh` and `build-windows.ps1` copy `pkg/` into a scratch directory,
omit leaf packages that target other operating systems (such as
`mediaio.posix` on Windows), and run `load`, `check`, `lint`, and native tests.

`build-all.sh` loads each selected root before invoking the compiler.
`flac/` and `verify/` have separate workspaces so absent upstream packages
do not block unrelated builds. `chat-hud/` and `plugins/deck/` stage temporary
workspaces with `sdk/`; the remaining tracks build independently with their
own `c_sources`. No root `blood/workspace.blood` is needed.
