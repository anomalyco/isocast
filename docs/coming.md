# Coming

These are being built or planned and are not in a release yet. Each will
be on the API, the CLI and MCP, as well as in the app.

## Next

- **Windows:** a code-signed installer and a Media Foundation virtual camera.
  An unsigned x64 preview is on the releases page today; it omits the virtual
  camera DLLs until the installer is signed.
- **Linux automatic updates.** Today a Linux update is a manual install of
  the newer `.deb`.
- **Faster.** More rounds of [benchmarks against OBS](benchmarks.md) and
  the fixes they point to.
- **More remote control.** Live video and sound for remote monitors (today the
  desktop app shows remote engines as stills at up to 5 fps, without sound),
  and a choice of where its sound plays.
- **Follow-ups** for canvases (importing OBS 31 canvases), masks and
  automatic quality.

## Ideas

- **Run real OBS plugins:** OBS filters and sources in a helper process
  next to the engine.
- Elgato Stream Deck's own protocol, so its official actions work (today
  Stream Deck works through obs-websocket community plugins).
- [Scenes as code](scenes-as-code.md): keyframes, shaders, TSX and live
  data; plugin-packaged WGSL shader filters and WebAssembly sources for
  [plugins](plugins.md) (custom WGSL `shader` filters and transitions are not
  supported in the Blood engine; adding them is refused and saved setups warn).
- Later: NDI, Syphon, Audio Unit plugins (SRT, WHIP, RTMP and RTSP inputs and SRT output already ship in the Blood engine).

In 1.0.0: the Blood engine and app across macOS 14.4+, Linux and Windows x64, network inputs and phone streaming (WHIP, SRT/SRTLA2, RTMP, RTSP) with failover, live slides and projection, the engine-backed advisor, per-canvas audio mixes, and multi-channel chat with pinning.
In 0.0.19: native VST3 audio effects with sidechain routing, lighter macOS 14.4+ companion helpers, camera and preview controls, and Linux capture fixes.
In 0.0.18: quieter recording alerts and logs, OBS imports by display name, and a portable Windows zip.
In 0.0.17: steadier frames on a busy Mac, a smaller and lighter Mac app, and early Twitch chat reading.
In 0.0.16: zoom to the mouse, masks edited on the picture, and a lighter app.
In 0.0.15: hiding apps from a screen, and recordings that carry on when one
source's file stops. In 0.0.14: Search, searchable Settings, a window at the display's full rate and
the scene design guide. In 0.0.13: Cover, cues, live sound alerts and past shows with chapters. In
0.0.12: tools that let AI agents run a show, setup history with undo,
the stream starter, Twitch chat and VOD audio. In 0.0.11: the new desktop,
the Windows preview and Diagnostics. In 0.0.10: Isocast on Linux (Ubuntu 24.04 and Debian 12) with window
sources, flips and previews that give way to the program. In 0.0.9: per-take NLE export replaces the in-app editor; remote control
with program video and sound, OpenRPC and screen colour-depth settings.
Shipped in 0.0.8: a canvas for every destination, advanced masks and
automatic quality. Earlier: projectors and
multiview, the vertical canvas, OBS import, the replay buffer,
the virtual camera and obs-websocket. See the [README](../README.md#features).
