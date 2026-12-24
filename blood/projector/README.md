# isocast-projector (Blood)

Standalone macOS live-preview, projector, and multiview binary for Isocast,
written in Blood `v0.0.21` with a minimal Objective-C/C `AppKit` + `CALayer` +
Mach `IOSurface` shim.

It creates **no `MTLDevice` and no `CAMetalLayer`**, presenting `isocastd`'s
shared `IOSurface`s directly through `CALayer.contents` so each projector
process avoids Apple's per-process AGX Metal render baseline (~287–343 MB on
M5 Ultra).

## Files

- `package.blood` — manifest (`std`-only; zero external Blood deps; links only
  `AppKit`, `Foundation`, `QuartzCore`, `IOSurface`, `CoreGraphics`,
  `CoreFoundation`, `CoreVideo`, `ColorSync`).
- `host.blood` — `extern service MacHost` bindings (no `std.Unsafe`).
- `config.blood` — CLI flags, `ISOCAST_SOCKET` / default socket path,
  `ISOCAST_PROJECTOR_ID`, target parsing, and inline tests.
- `protocol.blood` — zero-allocation `std.json.Cursor` parser and `Bytes`
  encoders for `shared_frames` (`ring`, `frame`, `end`, `release`, `size`,
  `fps`), filtered `watch`, `status`/`get`, scene RPCs, `projector_place`, and
  controller `Projectors` JSONL, with `@budget(max_heap_allocs: 0)` test.
- `layout.blood` — single-feed and multiview (`top-8`, `3x3`, `2x2`, extra
  canvases) layout, captions, tally, and window titles matching
  `crates/isocast-rune/src/projectors/tiles.rs`.
- `feed.blood` — non-blocking Unix-socket I/O and per-tile `shared_frames`
  state machine (generation replacement, withdrawn-offer `REFUSED` recovery,
  frame coalescing, Cover-safe slot retirement, exponential backoff reconnect).
- `main.blood` — single-threaded event-driven coordinator (no `PoolTasks`, no
  `std.sync.Mutex`, no polling timers).
- `native/projector_mac.h`, `native/surface_mac.m`, `native/host_mac.m` —
  Mach-port `IOSurface` ring fetch (matching `crates/isocast-surfaces/src/mac.rs`
  with strict `msgh_size` and descriptor checks, cached bootstrap port,
  generational handle table, once-per-surface color-space tagging), `NSWindow`
  + `CALayer` tree, `kqueue` + single main-queue `dispatch_source`, and
  `CATransaction` commit tracking.

## Build & test (macOS arm64, Blood v0.0.21)

```sh
cd blood/projector
MACOSX_DEPLOYMENT_TARGET=14.0 blood load .
blood lint --dead --entry projector.main
BLOOD_RT_SCRUB=1 BLOOD_RT_NOCACHE=1 MACOSX_DEPLOYMENT_TARGET=14.0 blood test --engine native .
mkdir -p out
MACOSX_DEPLOYMENT_TARGET=14.0 blood build --release --opt 3 --lto full projector.main -o out/isocast-projector
strip out/isocast-projector
codesign --force --sign - out/isocast-projector
```

## Usage

```sh
isocast-projector --target program --size 1280x720 --fps 60
isocast-projector --target scene:intro --fullscreen main --always-on-top
isocast-projector --target source:cam1
isocast-projector --multiview top-8          # or 3x3, 2x2
isocast-projector --socket /path/to/sock --stats
```

Controls:
- `F` (or `Ctrl+Cmd+F`, or double-click in single view): toggle fullscreen
- `Escape`: exit fullscreen
- `Cmd+W` / `Ctrl+W` / `Cmd+Q`: close and exit cleanly
- `Cmd+M` / `Cmd+H`: minimize / hide (immediately unsubscribes `shared_frames`)
- Multiview: click a scene tile to stage in preview (Studio Mode) or switch
  (Studio Mode off); double-click to cut; double-click `PVW` to `take`; keys
  `1`–`9` select scenes 1–9.
- `SIGUSR1`: print a JSONL stats snapshot to stderr (also emitted on `ready`,
  `ring`, `first_frame`, and `exit` when `--stats` or
  `ISOCAST_PROJECTOR_STATS=1` is set).

## Protocol, formats & Cover safety

- **Pixel formats:** `'RGBA'`, `'BGRA'`, `'420v'`, `'420f'`, and `'x420'`.
  Untagged RGB surfaces receive `kIOSurfaceColorSpace` (via
  `CGColorSpaceCopyPropertyList`, sRGB or Display P3) once on ring fetch;
  untagged YCbCr surfaces receive `kCVImageBuffer{ColorPrimaries,TransferFunction,YCbCrMatrix}Key`
  in one `IOSurfaceSetValues` call. Existing tags are preserved.
- **Cover-safe slot release:** a replaced slot stays held until (1) the
  replacement's `CATransaction` completion block has run, (2) a post-commit
  `CFRunLoop` observer (`kCFRunLoopBeforeWaiting | kCFRunLoopExit`, order
  `LONG_MAX`) has passed (or `[CATransaction flush]` completed), and (3)
  `IOSurfaceIsInUse` returns `false`. It never releases a slot on a timeout
  while `IOSurfaceIsInUse` is `true`. Default ring size is `6` slots (1 spare for macOS 27 WindowServer's ~1 s
  cache retention of one prior `CALayer` `IOSurface` after window open or an
  idle-to-active transition). On `cover_changed` (`on: true`), program commits
  flush immediately and retired slots are checked every 4 ms until WindowServer
  swaps off the pre-Cover surface; if WindowServer keeps an already-replaced
  retired slot pinned past 100 ms (~6 vsyncs), the projector closes and
  reopens the program stream (keeping the covered frame or flushed black on
  screen) so `isocastd` drops the old ring cleanly without ever overwriting an
  in-use `IOSurface`; while hidden/occluded, program layers are cleared immediately and
  unsubscribed so Cover never stalls or flashes a stale frame on uncover.
- **Multiview commit coalescing & wakeups:** when more than one tile is
  actively streaming, incoming frames are staged in `Feed.staged` and
  committed together in one `CATransaction` after 1/4 of the display refresh
  period (`NSScreen.maximumFramesPerSecond`, clamped to 2–4.5 ms; 4.17 ms at
  60 Hz), with feed-read knotes temporarily disabled via `EV_DISABLE` while
  control sockets (`watch`/`rpc`/`stdin`), signals, and AppKit events stay
  live. Single-tile projectors, the first frame, ring transitions/pressure,
  UI/tally updates, surface clears/black-outs, and Cover (`cover_on` or
  urgent) always bypass coalescing and commit immediately (0 ms delay; Cover
  and clears also call `[CATransaction flush]`). All `kqueue` calls use
  `kevent64` with `KEVENT_FLAG_IMMEDIATE` so empty non-blocking polls do not
  trigger XNU's zero-timeout `ri_interrupt_wkups` charge.
- **Idle & hidden cost:** `isocastd` clamps `{"fps": N}` to `1..=60`, so
  minimizing/hiding unsubscribes `shared_frames` immediately (and full
  occlusion unsubscribes after a 500 ms grace period). `watch` subscribes only
  to `setup_changed`, `scene_changed`, `preview_changed`, `preview_cleared`,
  `canvas_scene_changed`, `canvas_preview_changed`, and `cover_changed` (no
  20 Hz `levels`). When idle with no retired slots, `host_wait` blocks in
  `CFRunLoopRunInMode` (1e9 s timeout, woken by `kqueue` or AppKit events).
- **Withdrawn rings:** `REFUSED` Mach replies during rapid resize keep the
  previous ring displayed, immediately release any frames from the withdrawn
  generation, and wait for the successor `ring` (reconnecting if none arrives
  within 2 s).
- **Signing note:** the ObjC/C shim uses only public macOS 14+ APIs. Blood
  `v0.0.21`'s own runtime still imports `___ulock_wait`, `___ulock_wake`, and
  `_sched_yield` in `nm -u` (even without `std.sync.Mutex` or `PoolTasks`),
  which is fine for Developer ID notarization but blocks Mac App Store
  submission until Blood replaces `__ulock_*`.

## Drop-in `isocast-rune` integration hook

`isocast-projector` accepts `--engine local --projector <target>` and
`ISOCAST_PROJECTOR_ID=<id>` with `Projectors` JSONL on `stdin` (exiting on EOF
and reporting `projector_place` over JSON-RPC). To wire it into
`crates/isocast-rune/src/projectors/window.rs` (`run`, line 77) without
affecting remote engines, Windows/Linux, or Blood-less builds:

```rust
let exe = if cfg!(target_os = "macos")
    && engine == "local"
    && std::env::var_os("ISOCAST_PROJECTOR_BIN").as_deref() != Some(std::ffi::OsStr::new("rune"))
{
    let helper = std::env::current_exe()?
        .parent()
        .and_then(|d| d.parent())
        .map(|contents| contents.join("Helpers/isocast-projector"));
    helper.filter(|p| p.is_file()).unwrap_or(std::env::current_exe()?)
} else {
    std::env::current_exe()?
};
```
