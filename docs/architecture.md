# How Isocast works

```text
   Isocast.app     isocast (CLI)     isocast mcp     plugins
        │                │                │              │
        └────────────────┴───── JSON-RPC ─┴──────────────┘
                      over a local Unix socket
                                 │
   ┌─────────────────────────────┴──────────────────────────────┐
   │ isocastd (the engine)                                      │
   │   setup document (revisioned)  ·  one clock  ·  scenes     │
   │   GPU compositor (wgpu)  ·  audio mixer  ·  plugin host    │
   └──────────┬───────────────────────────────────┬─────────────┘
     capture: ScreenCaptureKit,          encode and write: VideoToolbox,
     AVFoundation, Core Audio            NVENC, Media Foundation, OpenH264,
     (plus Windows/Linux backends)       CrashSafeWriter / isocast-mux, RTMP(S)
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
  by default, via `CrashSafeWriter` on macOS and `isocast-mux` on Windows and
  Linux), so if `isocastd` or the app crashes or is killed, completed
  fragments stay playable and are repaired on the next launch; only the
  trailing fragment is lost, and a file killed before its first fragment may
  not open. On macOS, `CrashSafeWriter` flushes with `sync_data`
  (`F_FULLFSYNC`) on pause and Stop, with periodic flushing off by default
  (`ISOCAST_CRASH_SAFE_FSYNC_SECONDS=0`; `ISOCAST_CRASH_SAFE=0` still selects
  the legacy 2 s `AVAssetWriter` path). `isocast-mux` likewise calls
  `sync_data` on pause/commit and Stop (and every 1 s on Linux). Power loss
  and kernel panics are still not covered between flushes: while periodic
  flushing is off during an active recording, what the OS still held in memory
  can be lost, and how much survives isn't guaranteed
  ([crash-safe takes](crash-safe-takes.md)). The engine checks disk space
  before it starts and reports every dropped frame.

## Crates

| Crate | Job |
|---|---|
| `isocast-protocol` | The setup document, validation, JSON Schema and API types |
| `isocast-engine` | Sessions, clock, recording, scenes, compositor, mixer, plugins |
| `isocast-platform-macos` | macOS capture, encoding, `CrashSafeWriter` (and legacy `AVAssetWriter`), devices |
| `isocast-platform-windows` | Windows capture, NVENC / Media Foundation encoding, file writing, devices |
| `isocast-platform-linux` | Linux capture, NVENC / OpenH264 encoding, file writing, devices |
| `isocast-mux` | Portable crash-safe fragmented MP4/MOV muxer (Windows and Linux) and deleted-file `Keeper` |
| `isocast-daemon` | `isocastd`: the engine process and its control socket |
| `isocast-client` | The client side of the socket, used by the CLI and apps |
| `isocast-cli` | The `isocast` command and its MCP server |
| `isocast-rune` | The app, Isocast.app, in Rune (installed as `isocast-ui`) |
| `isocast-app` | The retired web-view app (not built by default; removed after the alpha week) |
| `isocast-surfaces` | Shared GPU surfaces between processes |

Platform code lives in `isocast-platform-macos`, `isocast-platform-windows`
and `isocast-platform-linux` behind traits defined in the portable crates.
