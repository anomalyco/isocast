# Shared frames: monitors without copying

A native client on the same machine (the desktop app) shows the daemon's
pictures (the program, studio mode's preview, a source) without the
pixels ever being copied, encoded or decoded: `isocastd`'s GPU draws each
frame into a surface in GPU memory that the client's GPU then samples in
place. Method `shared_frames` (`isocast_protocol::api`); the H.264
`frames` stream stays for remote API clients, WHEP and the CLI (`isocast frames`).

## How it works

```text
client                                   isocastd
  │ {"method":"shared_frames", target, max_width/height, fps, slots}
  │ ───────────────────────────────────────▶ starts a viewer thread
  │ ◀── reply: transport "iosurface-mach", service, format "rgba8unorm"
  │ ◀── {"ring":{generation,width,height,slots,token}}
  │ ── Mach request (token) to `service` ──▶
  │ ◀── Mach reply: one IOSurface send right per slot
  │ ◀── {"frame":{generation,slot,time,revision,zoomed}}   (per frame)
  │ ── {"release":{generation,slot}} ──────▶ (when its GPU is done)
  │ ── {"fps":30} / {"size":{max_width,max_height}} ─▶ (any time)
```

- **The ring.** Each viewer gets its own ring of 2 to 8 (default 4)
  `IOSurface`s, 8-bit RGBA, sized to fit the box it asked for (keeping the
  picture's shape, never larger than the target). The surfaces travel once
  per ring; a resize (`size` line) or a change in the target's size makes
  a new ring (`generation` + 1), and slots of an old ring are ignored.
- **A frame.** The viewer's thread picks frames with `Pace` in
  `frame_stream.rs` (the viewer's rate, on the canvas's frame grid). An
  unchanged still picture is not re-sent on every tick: the newest frame is
  re-sent only when the ring is new or marked `ring.fresh` (after a resize, a
  retired ring draining, or a filter change), and a newer frame that landed
  off-grid or inside three-quarters of a period is delivered once a full
  period passes. It converts the program's
  BGRA canvas and scales it in one GPU pass (the compositor's `Renderer`,
  area filter when shrinking) into a free slot. Captured sources in Y'CbCr
  are converted in that pass. A command-buffer completion callback sends
  `{"frame"}` only after the GPU finishes; the viewer's thread does not
  wait for each draw. So whatever the client samples is
  complete; no cross-process GPU fence is needed.
- **Release.** A slot stays the client's until it sends `release`. The
  client must keep a frame until its own GPU has finished reading it (in
  practice: until the next frame has been drawn on screen), then release
  it. With every slot held, the daemon draws nothing and stops asking for
  the program, so a stuck or hidden client costs nothing; it only stalls
  itself (rings are per viewer).
- **GPU devices.** On macOS (`Platform::shares_gpu() == false`), the program
  compositor and each ISO conversion stage open their own `Gpu::dedicated`
  device (real-time completion thread), while preview viewers
  (`shared_frames`, H.264 `frames`) and scene feeds share a separate
  `Gpu::for_preview` device (default-QoS completion thread, replaced if lost);
  the virtual camera, program-file scaling and snapshots use the shared
  `Gpu::for_platform` device. On Windows and Linux — and on macOS when
  developer-mode `ISOCAST_GPU_FAULT` injection is active — all of them share
  one `Gpu` (`Gpu::for_platform`). Each `Gpu` has one completion thread
  servicing its callbacks; each producer has at most three pictures in flight.
  Native buffers (including cached imports) are retained until their GPU
  reads/writes finish. Producer-local fences preserve publication order even
  when wgpu runs callbacks on different submitting threads.
- **Revisions.** Program and preview frames carry the setup revision they
  were drawn from, as the H.264 stream's revision records do, so the app
  draws its selection box at the layout the picture shows: box and picture
  move in the same frame. Where a source is zoomed to the mouse, `zoomed`
  says which part of it each item shows in that frame, so the handles of a
  mask on it move with the picture too. Stills (`frame`) don't say, so there
  such a mask is edited once the source is zoomed out.
- **Demand.** Asking for frames keeps the program (or preview) drawn at
  the viewer's rate, through the same viewer-rate mechanism as `frames`
  (`slot_of` → `want_program`), and keeps the live engine running.

Code: `crates/isocast-surfaces` (surfaces, the Mach hand-over, wrapping a
surface as a wgpu texture), `crates/isocast-engine/src/record/shared_frames.rs`
(the viewer thread), `stream_shared_frames` in the daemon,
`isocast_client::shared` (the client API) and `isocast frames --shared`.

## Handing IOSurfaces to another process

A Unix socket can't carry an IOSurface (it has no file descriptor form),
so the daemon needs a Mach channel the client can find, even though the
client didn't start the daemon (on macOS, `isocast-client` launches a bundled
engine helper via `NSWorkspace` / `NSWorkspaceOpenConfiguration` when paths
are absolute, falling back to `posix_spawn` for unbundled binaries, relative
paths, headless sessions, or a refused launch).

**Chosen: a Mach service checked in with the bootstrap server under the
daemon's own name**, `dev.isocast.isocastd.<pid>.surfaces`
(`bootstrap_check_in`, done lazily on the first `shared_frames`). launchd
lets an ordinary process check in a name nobody holds in its bootstrap
namespace (the user's login session) and drops the name when the process
exits. The daemon tells the client the name in the reply, and a random
128-bit token per ring over the control socket; the client sends the
service a request (token, reply port) and gets one send right per surface
(`IOSurfaceCreateMachPort`), which it opens with
`IOSurfaceLookupFromMachPort`. A token works once and is withdrawn when the
ring is replaced or the stream ends, so another process of the user can't
fetch the pictures by guessing.

Verified on this Mac (macOS 27.2, 2026-10-12): check-in of an undeclared
name from a terminal-launched process, and lookup from both a
terminal-launched process and an app launched through LaunchServices
(`open`), with the surface's pixels intact on the other side; and through
the real daemon launched by the CLI (`isocast frames --shared --check`).

Alternatives considered:

- **XPC** (`IOSurfaceCreateXPCObject` over an XPC connection): the clean,
  current API, but a client can only connect to a launchd-registered
  service (a LaunchAgent plist or `SMAppService`) or to an anonymous
  endpoint it was already sent over XPC. That means changing how the
  daemon is launched (launchd-managed rather than spawned by the CLI with
  its own TCC responsibility) and breaks per-socket private engines
  (`ISOCAST_SOCKET`) that agents and tests rely on. Worth revisiting when
  Isocast ships as an app that registers its daemon with `SMAppService`:
  the same ring/slot protocol carries over, only the hand-over changes.
- **Global IOSurface ids** (`kIOSurfaceIsGlobal` + `IOSurfaceLookup`):
  deprecated since macOS 10.11, and any process could look the pictures
  up. Not used.
- **A Mach port handed down at launch** (a task special port or an
  inherited bootstrap subset): only works when the client launched the
  daemon; the CLI usually does.
- **Shared memory and an upload per frame**: a copy each frame on both
  sides, which is what this replaces.

Risks:

- A daemon started in another login session (over SSH, or by launchd as a
  daemon) checks its name into that session's namespace; a GUI app can't
  see it. `fetch` says so, and the app can fall back to `frames` (H.264).
- A sandboxed app (Mac App Store) may look up only the Mach names its
  entitlements list: it would need
  `com.apple.security.temporary-exception.mach-lookup.global-name` for the
  `dev.isocast.isocastd.` prefix, which App Review discourages; the
  XPC/`SMAppService` route is the answer there.
- launchd's acceptance of undeclared check-ins is long-standing behaviour
  (Chromium's Mach rendezvous relies on it) but not a documented promise.
  If a future macOS refuses it, the error names the service and
  `shared_frames` fails cleanly; the H.264 path is unaffected.
- GPU memory per viewer: slots × width × height × 4 bytes (4 × 1600×900:
  23 MB).

## The client API

```toml
isocast-client = { path = "../isocast-client", features = ["wgpu"] }
```

```rust
use isocast_client::Client;
use isocast_protocol::api::SharedFramesParams;

let mut frames = Client::connect_or_launch()?.shared_frames(SharedFramesParams {
    target: "program".into(),
    max_width: Some(1600),
    max_height: Some(900),
    fps: Some(60),
    slots: None,
})?;
let control = frames.controller(); // set_fps / set_size from any thread
let mut showing = None;
loop {
    let Some(frame) = frames.newest(None)? else { continue };
    // An Rgba8Unorm texture of `device` over the shared surface, made once
    // per slot: TEXTURE_BINDING | RENDER_ATTACHMENT | COPY_SRC.
    let texture = frame.texture(&device)?;
    // frame.revision: the setup revision to draw marks at.
    // frame.time: host-clock ns (isocast_surfaces::host_now()).
    show(texture, frame.revision);
    // Dropping a frame releases its slot: keep the one on screen until
    // the next has been drawn.
    showing = Some(frame);
}
```

- `SharedFrames::next(timeout)` returns frames in order (`Some(ZERO)`
  polls); `newest(timeout)` skips to the newest one that has arrived,
  releasing the ones passed over. Rings are fetched inside them.
- `SharedFrame::surface()` is the `IOSurface` (`isocast_surfaces::Surface`,
  `io_surface()` for the raw `IOSurfaceRef`); `texture(&device)` wraps it
  for wgpu 30 (Metal) in place, cached per slot and device.
- When the window is hidden (occluded or minimized), close the stream, stop
  releasing, or ask for 1 fps, so the daemon
  hardly draws for it.

## In the app (`isocast-rune`)

`crates/isocast-rune/src/preview.rs` has one subscription per picture on
show. Its thread receives frames, changes the rate and size, and hands the
window only the newest one with its setup `revision`.

- **macOS**: Rune draws the IOSurface itself (`NativeSurface`), in its place
  among its own drawing, so dialogs and guides cover it. A new picture redraws
  its slot, not the window. The slot is released once the GPU is done with the
  picture that replaces it.
- **macOS, on layers** (off; `"preview_video_layer": true` in
  `isocast-ui.json`, or `RUNE_VIDEO_LAYER=1`): Core Animation shows the
  IOSurface on a layer under the window's own, through a hole Rune cuts in the
  window's pixels. A new picture draws nothing, but it is a commit of its own
  for the window server, on top of the frames the window draws for anything
  else. So it costs less only while nothing else moves, and with a live
  microphone the meters always do. The slot is released once the window server
  no longer reads the surface (`IOSurfaceIsInUse`), which can take two more
  pictures, so the app asks for a ring of five. Rune draws the picture itself
  while it moves, during a resize, in a capture and under a blur.
- **Windows**: `compositor.rs` and `compositor/gpu.rs` draw the shared
  texture in its place among Rune's own drawing, so dialogs and guides cover
  it. A new picture redraws its slot, not the window.
- **Linux**: the pixels are read from the shared frame on the receiving
  thread. The frame is let go only after the window has drawn its
  replacement, or a blank. Requested widths snap to a ladder (`480`, `640`,
  `960`, `1280`, `1920`, `2560`, `3840`) capped by Settings → General →
  Preview → Maximum width (`"preview_resolution"` in `isocast-ui.json`:
  `"960"`, `"1280"`, `"1920"` or `"view"`, default `"960"`), shared with
  projector windows.
- **Fallback**: after three failed tries, or at once with an engine that
  has no `shared_frames`, `frame` stills, or PNG snapshots from a Windows
  engine. Another computer's engine is always shown this way.

## Checking it

```sh
isocast frames program --shared --check --seconds 5 \
  [--width 1600] [--height 900] [--fps 60] [--slots 4] \
  [--expect 0.885,0.185=#2050c0] [--touch] [--json]
```

receives frames through shared surfaces and reads every one back through
this process's own GPU, from the shared surface itself: 64 pixels in a
grid (fails on a black frame, or on alpha below 255, which is a slot
announced before it was drawn), the centre, and each `--expect` pixel
(`X,Y` as fractions of the picture), counted per setup revision. `--touch`
applies an empty live change halfway (the setup stays as it is, its
revision goes up) and checks that frames show the new revision. It reports
the rate, how late frames arrive after their time (host clock), rings and
revisions. Exit status 1 when a check fails.

## Measured (2026-10-12, M5 Max, release build)

A private engine with a synthetic test pattern and a colour swatch on a
1920×1080 @ 60 canvas, the viewer at 1600×900 and 60 fps:

| | shared frames | H.264 `frames` |
|---|---|---|
| rate | 60.1 fps | 56–60 fps |
| latency, a source (frame time → client) | 3.2 ms median, p99 6.8 ms | 27.8 ms median, before decoding |
| latency, the program | 20.3 ms median (the program pipeline; the canvas tick is its time) | 23.5 ms median, before decoding |
| daemon CPU, a source at 60 fps | 5.1% of a core (1.9% with no viewer) | 5.4% |
| daemon CPU, the program at 60 fps | 9.1% (includes drawing the program) | 10.0% |
| client CPU, receiving only | 0.2% | 0.2% (plus decoding) |

So the transport costs the daemon about 3% of a core per 60 fps viewer
(waking, the scale pass, waiting for the GPU, a JSON line) and the client
almost nothing before it draws. A 10-minute soak (debug build, every frame
read back): 35,984 frames at 59.97 fps, no black or undrawn frames, the
swatch's pixel in every frame, a live change's revision shown 6 ms after
it. Moving the swatch with a live apply mid-run: every frame labelled with
the old revision showed it in the old place, every frame with the new one
in the new place. 90 short sessions left the daemon's memory flat.

## Windows

`d3d12-named-pipe` uses the same ring/frame/release protocol. The daemon
renders RGBA8 simultaneous-access shared D3D12 textures. One-time offers
hand over fresh random NT names and descriptors over authenticated local
pipes; the named allocations have owner-only ACLs. No duplicated remote
handle numbers or pixels cross the pipe. The client must be in the same
Windows login session and use the exact adapter LUID; mismatches fail
without CPU or cross-adapter fallback. Existing D3D11 capture imports stay
upstream of the daemon's D3D12 render pass.

The Windows compositor starts with system FXC and draws a test picture before
publishing the device. A dev build without the packaged `dxcompiler.dll` and
`dxil.dll` beside its executable can use FXC but has no DXC fallback; Isocast
does not search the working directory or `PATH` for them.

Device loss during that first draw triggers one DXC retry on the same adapter.
This includes a transient Windows driver timeout/reset (TDR) on a real GPU. If
the retry succeeds, that process stays on DXC until restart, even if the driver
has recovered. It does not switch compilers during a recording. `isocast doctor`
shows which compiler the engine selected and why.

After publication, a lost **wgpu context** on a healthy native D3D12 device
can be recreated on that same device. It does not freeze capture or encoder
admission. A busy device cache (including a cold open) is not evidence of
removal. Only confirmed native D3D11/D3D12 removal, or an already-retiring
generation, calls for device replacement at the next idle recording Start.
Stop active previews, streams, replay or virtual camera and release an engine
hold first; Start refuses before freezing a generation those outputs need.

Retirement counts native owners, including frames, importers, encoder samples
and helper handles. A three-second timeout names the remaining owners. Release
ordinary owners and retry; if an owner is marked **quarantined**, its work
could not be proved complete and it is retained until exit: restart Isocast.
After the owners retire, a candidate must complete a fresh fence on the pinned
adapter and compiler. Its two caches become visible only with admission open.
During a Windows recording a separate take-owned barrier can replace a natively
removed device on the same adapter. The viewer connection stays open: the old
ring is retired, never rewritten, and the next ring uses a higher generation.
A delayed release cannot release a slot in its successor. The live RTMP sender
keeps its connection and AAC clock; replacement video starts with decoder
configuration and a closed IDR. The virtual camera can repeat its last CPU
picture while its converter is unavailable. Recovery is bypassed for camera,
browser, media, image, color, slideshow or text sources, a stinger, active
replay, or a second device removal within 15 seconds of the first. In those
cases the take continues until Stop; recovery does not retire owners, discard
caches, or add incidents for the declined loss. Missing pictures need not resume.

With live recovery opted in, if the replacement GPU is itself removed within
that 15-second window, idle Start is blocked for **60 seconds from the second
loss**. Retrying does not extend the timer. `status` and `doctor` show the
remaining wait under `windows_gpu.idle_replacement_block`. Restarting Isocast
clears it immediately. A single loss, an ineligible source graph, ordinary
idle replacement, or developer-mode recovery without the opt-in does not arm
this cooldown.

> **1.0 note:** On Windows, 1.0 handles D3D11 device loss by cleanly
> finalizing the active take and replacing the device while idle before the
> next `start` (reporting any block in `windows_gpu.idle_replacement_block`).
> The opt-in `ISOCAST_ENABLE_LIVE_GPU_RECOVERY` mid-take recovery path and
> repeat-loss cooldown described here are not included in 1.0.

Live recovery is **off by default** pending supervised physical TDR qualification.
To opt in, set `ISOCAST_ENABLE_LIVE_GPU_RECOVERY=1` before starting the daemon.
Without that exact value, developer mode off means no take-wide recovery;
developer mode on retains the recording-only path for eligible takes. The
opt-in does nothing on a healthy device or
on a logical wgpu context loss with healthy native devices. This does not
repair a separately removed GPU inside an external rendering client.

On cold program startup with hardware FXC, the first canvas prepares its filters
and transitions alongside the picture draw and takes those pipelines on success.
WARP/CPU adapters and the DXC fallback qualify the picture alone, then build
the remaining pipelines serially. Other engine clients on that device also
serialize their builds: they share the device's compiler. To time
this path, start an isolated daemon with `ISOCAST_GPU_STARTUP_TIMINGS=1`. Its
`gpu.startup` log entries have `start_us` and `elapsed_us` on one monotonic
timeline; overlapping spans must not be added together.

Publication follows the producer's GPU completion. Before opening a stream,
wgpu clients call `isocast_client::shared::register_gpu(&device, &queue)`
with the renderer's actual DX12 queue. Keep each `SharedFrame` alive until
no future render can use its image. Its drop signals that queue (including
the app's native submissions); a bounded background worker acknowledges
the slot only after the fence completes. A failed wait closes the viewer
and requires a client restart, never an early release. The production path
has no CPU pixel readback; CLI `--check` is deliberately a diagnostic readback.

Each viewer has at most its current ring and one retired ring. Further
resizes coalesce until old reads are acknowledged; a stalled viewer cannot
reuse recording surfaces. Per-process bounds are 128 retained allocations,
an estimated 512 MiB, 32 fetch workers and 256 retirement jobs. Closing the
stream shuts down its pipe even when images remain retained. UI image-cache
keys are unique across stream reconnects, not just wire generation numbers.
