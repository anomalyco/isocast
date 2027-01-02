# How Isocast works

```text
   Isocast.app     isocast (CLI)     isocast mcp     plugins
        │                │                │              │
        └────────────────┴───── JSON-RPC ─┴──────────────┘
            over a local Unix socket (named pipe on Windows)
                                 │
   ┌─────────────────────────────┴──────────────────────────────┐
   │ isocastd (the engine)                                      │
   │   setup document (revisioned)  ·  one clock  ·  scenes     │
   │   GPU compositor (Metal/Vulkan/D3D11) · mixer · plugins    │
   └──────────┬───────────────────────────────────┬─────────────┘
     capture: ScreenCaptureKit,          encode and write: VideoToolbox,
     AVFoundation, Core Audio,           NVENC, VA-API, Media Foundation,
     PipeWire, WGC, WASAPI               OpenH264, MP4/MOV/MKV, RTMP(S), SRT
```

- **One engine, many clients.** `isocastd` does all the work: capture,
  compositing, mixing, encoding, writing files and streaming. The app, the
  `isocast` command, MCP and plugins are thin clients of one method table.
  No feature exists only in the app.
- **One document.** A setup is plain data (TOML for people, JSON for the
  API) with one JSON Schema (`isocast setup schema`). Clients read it, plan
  a change and apply it at a revision, so the app, a script and an agent
  can change the same setup without overwriting each other.
- **Ids, not names.** Sources, scenes and items have stable ids.
- **One clock.** The program and every ISO file share one clock; each
  recording writes a `session.json` that says where every file starts, plus
  scene switches and markers.
- **Crash-tolerant files.** Recordings are fragmented movies (500 ms fragments
  by default, written by the shared `mp4` and `mkv` muxers), so if `isocastd`
  or the app crashes or is killed, completed fragments stay playable and are
  repaired on the next launch; only the trailing fragment is lost, and a file
  killed before its first fragment may not open. Power loss
  and kernel panics are still not covered between flushes: while periodic
  flushing is off during an active recording, what the OS still held in memory
  can be lost, and how much survives isn't guaranteed
  ([crash-safe takes](crash-safe-takes.md)). The engine checks disk space
  before it starts and reports every dropped frame.

## Packages

The shipped 1.0 release is built from `blood/` (selected by
`scripts/release-payload.sh`). The earlier 0.0.19 Rust tree remains under
`crates/`.

| Path | Job |
|---|---|
| `blood/apps/isocastd-core` | Portable, FFI-free engine core: control loop, sessions, scenes, mixer, streaming, ingest, slides, advisor, plugins |
| `blood/apps/isocastd` | macOS daemon host (ScreenCaptureKit, AVFoundation, Core Audio, Metal, VideoToolbox) |
| `blood/apps/isocastd-linux` | Linux daemon host (PipeWire, V4L2, Vulkan, NVENC, VA-API, OpenH264) |
| `blood/apps/isocastd-win` | Windows daemon host (WGC, WASAPI, D3D11, NVENC, Media Foundation, OpenH264) |
| `blood/apps/isocast-ui` | Native desktop app (installed as `isocast-ui`) |
| `blood/ctl` | The `isocast` CLI (local and paired remote engines) |
| `blood/mcp` | Standalone `isocast-mcp` server (with sandboxed `isocast-run` for `run`) |
| `blood/projector` | Standalone `isocast-projector` window (macOS, Linux, Windows) |
| `blood/pkg/` | Shared libraries: protocol, control, layout, compositor, codecs, `mp4`/`mkv`, `rtmp`, `rtsp`, `srt`, `webrtc`, `chat`, `slides`, `wasm`, `reactor`, `secrets` |

Browser sources, Linux media decoding, and VST3/VST2 audio plugins run in
separate helper processes (`isocast-browser`, `isocast-media`, `isocast-vst3`,
`isocast-vst2`). Platform code stays behind service interfaces in the three
daemon hosts.
