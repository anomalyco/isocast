# Isocast

**A free, open-source OBS alternative for Mac, Linux and Windows that records every source as its own file, and that AI agents can run.**

Isocast is a screen recorder and streaming app for macOS on Apple silicon
and for Linux (Ubuntu 24.04 and Debian 12), with an early preview for
Windows. It works like OBS, with
scenes, sources, transitions and an audio mixer, and it also saves each
screen, window and camera as a separate full-quality file (ISO
recording), all on one clock. On a Mac it uses
about half the CPU of OBS for the same recording, imports your OBS scene
collections, and answers the obs-websocket tools you already use. MIT or
Apache 2.0.
[isocast.com](https://isocast.com)

![Isocast recording in the Classic layout. The Program monitor shows the Screen scene with terminal output, a rounded landscape picture-in-picture inset, and a lower-third reading "Recording with Isocast / Episode 12 · scenes, ISO files and agents". Below are eight scenes, the Sources dock with the Lower third group expanded, the Mixer with active Mic and Program meters, the Cues dock with three scheduled scene switches, and the Controls dock showing REC 00:00:10, Go live, Start virtual camera, Cover, Marker, Save replay, Stop, Studio Mode, and Fade 300 ms / Cut. The status bar shows 2 ISOs, 29.8 fps, CPU 4.0%, 0 dropped, 5,669 kb/s, and 62 GB free.](docs/images/app.png)

[Download](https://github.com/anomalyco/isocast/releases) ·
[Getting started](docs/getting-started.md) ·
[Isocast vs OBS](#isocast-vs-obs) · [FAQ](#faq)

## Why switch from OBS

- **Every source in its own file.** Fix a shot in your editor without
  re-recording: the program video plus one file per screen, window and
  camera, lined up by a session file. No plugin, no syncing by hand.
- **Lighter on your Mac.** In our benchmarks Isocast used 25–29% of a core
  where OBS used 58–71%, and 88–356 MiB of memory where OBS used
  619–1344 MiB ([how it was measured](docs/benchmarks.md)).
- **Edit in the app you already use.** Export a take to Final Cut Pro,
  Premiere Pro or Resolve: it opens with every angle on its own track,
  pointing at the files you recorded. Nothing is re-encoded or copied.
- **Bring your OBS setup.** On first launch Isocast finds your OBS scene
  collections and profiles and imports them; anything that can't come
  over is listed with the reason. Tools that speak obs-websocket (Touch
  Portal, community Stream Deck plugins, obs-websocket scripts) work
  unchanged.
- **Your AI agent can run it.** Connect OpenCode, Claude Code, Codex or
  Cursor with one command. An agent can see your scenes, build new ones,
  switch them, start a stream and check what's wrong. Every change is a
  version you can undo ([connect an agent](docs/agents.md)).
- **Scriptable.** The app, the `isocast` command and agents drive the same
  engine, so anything you can click you can automate.

## Isocast vs OBS

| | Isocast | OBS Studio |
|---|---|---|
| Price and licence | Free, MIT or Apache 2.0 | Free, GPL |
| Platforms | macOS 14.4+ on Apple silicon; Linux (Ubuntu 24.04, Debian 12); Windows x64 preview | macOS, Windows, Linux |
| Scenes, sources, transitions, Studio Mode | Yes | Yes |
| Each source as its own file (ISO), on one clock | Built in | Not built in (third-party Source Record plugin) |
| CPU for the same recording ([benchmarks](docs/benchmarks.md)) | About half of OBS's | Baseline |
| Memory, 1080p60 on a base M2 | 88 MiB | 630 MiB |
| Edit the ISO files after recording | Export a take to Final Cut Pro, Premiere Pro or Resolve, every angle on its own track | No, use another editor |
| Control | App, `isocast` CLI, MCP, and obs-websocket v5 (off by default) | App, obs-websocket and scripts |
| AI agents | Built in (MCP), with a picture and an undo for every change | Third-party tools over obs-websocket |
| Setup history: compare, restore and undo any change | Built in | Undo until you quit |
| Music kept out of the Twitch VOD | A switch on each source | Yes, by audio track |
| Stream Deck | Through obs-websocket (community plugins, Touch Portal); not Elgato's official OBS actions | Official Elgato plugin |
| Replay buffer | Yes | Yes |
| Virtual camera | Yes (macOS, Linux via v4l2loopback; omitted from unsigned Windows preview) | Yes, mature |
| Several stream destinations at once | Built in (RTMP/RTMPS, SRT) | Third-party plugin |
| Per-app audio | Yes (macOS, Linux, Windows) | Yes |
| Plugins | VST3 audio effects, [process plugins (macOS) and WebAssembly audio filters](docs/plugins.md); no OBS plugins | Large ecosystem |
| Projectors and multiview | Yes | Yes |
| Extra canvases (9:16, square…), each with its own scenes and destinations | Built in | Third-party plugins (Aitum Vertical, Multistream) |
| Shape, gradient and video masks | Built in | Third-party plugin (Advanced Masks) |
| Adjusts quality live when the machine falls behind | Opt-in (never the main recording or stream bitrate) | No |
| Track record | New (1.0) | Years of polish |

OBS is the better choice today if you need a proven Windows app, a specific
OBS plugin, Elgato's official Stream Deck actions, or years of polish.
Isocast is for people who want separate files per source, a lighter app, or
a recorder that they or their agent can script.

![Isocast compared with OBS 32.2.2: less CPU, less memory, faster stop and launch, and no skipped frames on a base M2](docs/images/benchmark.png)

Isocast and OBS Studio 32.2.2 recording the same synthetic 1080p60 scene
(left: MacBook Pro, M4 Max) and 4K60 scene (right: base M2 Mac mini) with
hardware HEVC, median of 4 interleaved runs, October 2026, measured on an earlier engine. On the M2 4K
run, OBS reported 3,904 frames skipped; only 1,645 of 6,292 were distinct.
Synthetic sources, not real capture: see [docs/benchmarks.md](docs/benchmarks.md).

## Features

**On a Mac:**

- **Agents:** seven MCP tools cover the whole app. `overview` reads the setup
  and its problems, `apply` changes it and returns a picture of each scene it
  changed, and a mistake is refused with the valid values. A
  [scene design guide](docs/scene-design.md) keeps what it makes plain and
  readable.
- **Search:** ⌘K (Ctrl+K on Linux and Windows) finds any scene, source,
  transition, menu entry, output or setting, and opens or runs it.
- **Settings you can search:** type a setting, or OBS's name for it, and
  change it right in the results.
- **History:** every change is a version with who made it and when. Undo it,
  compare two versions, or restore one source, one scene or everything.
- **Stream starter:** `isocast template apply stream-starter` makes Starting
  soon, Live, Camera, Be right back and Ending scenes from your screen,
  camera and microphone, with a countdown, your handle and Twitch chat.
- **Cover:** one button, or a key you set, hides everything from viewers
  and mutes your microphones, and the same one puts it back.
- **Hide apps from a screen:** pick the apps viewers shouldn't see. You still
  see them; the stream and recordings don't.
- **Zoom to the mouse:** one press enlarges the screen around your pointer and
  follows it; the next puts it back. The screen's own file stays whole.
- **Cues and past shows:** scenes that switch by themselves at a time or when
  a countdown ends, and a log of every show with chapters to copy.
- **Leave out of Twitch VOD:** play music live and keep it out of the
  recording Twitch saves.
- **Live chat:** read up to 8 channels (public Twitch and Kick without signing
  in; YouTube with a configured API key or account) in the Chat dock,
  `isocast chat` or MCP, with up to 8 native overlays and message pinning
  ([guide](docs/chat.md)).
- **Network inputs and phone streaming:** stream a phone camera from its
  browser over HTTPS WHIP (QR code, single-use token), or bring in SRT (with
  optional SRTLA2 bonding), RTMP/RTMPS and RTSP/RTSPS feeds with automatic
  scene failover ([guide](docs/network-inputs.md)).
- **Slides and projection:** store and run per-collection services of songs
  (ChordPro or plain text), scripture and announcements, with audience,
  lower-third and stage text and projector outputs ([guide](docs/slides.md)).
- **Advisor:** checks your setup, hardware, storage and live metrics and
  offers validated fixes with undo, plus a main-mix peak limiter, size-based
  auto-splitting and sleep prevention ([guide](docs/advisor.md)).
- Scenes and sources: screens, windows, cameras, microphones, desktop
  audio, one app's audio or everything but some apps (macOS and Windows),
  pictures (including SVG), videos (including WebM and MKV), text,
  countdowns, live chat, network inputs and web pages, with filters, VST3
  audio effects and an audio mixer.
- Transitions, including stingers with track mattes (WebM in VP8 or VP9,
  with transparency), and Studio Mode.
- ISO recording: any source as its own file, plus the program, with a
  `.session.json` that says where each file starts and where every scene
  switch and marker falls. Each ISO file can carry its own sound (the
  camera with the mic, the screen with desktop audio). Isocast warns
  before and during a take when this Mac can't keep up with every file,
  and suggests the closest setup that fits. Screen ISO files record in
  8-bit or, with HEVC, 10-bit for smoother gradients (Settings › Output).
- Crash-safe takes: files are committed every half second, so a crash
  loses about 0.5 s, and they are repaired on the next launch. Pause and
  resume in the same file, and markers.
- **Export a take for Final Cut Pro, Premiere Pro or DaVinci Resolve:**
  `isocast project export-nle` writes a take as a project that opens with
  every angle on its own track, pointing at your original files (no
  re-encoding), with markers and each source's audio. The in-app editor
  is removed; existing `.isoprj` files stay untouched but no longer open
  in Isocast.
- **Remote control:** pair with another computer running the same Isocast
  build on your network (File › Remote Engines…) and drive its engine from the app,
  CLI or MCP. The desktop app currently shows remote monitors as polled stills
  (up to 5 fps, without sound).
- **Projectors and multiview:** the program, preview, any scene or any
  source full screen on another display or in a window, and an OBS-style
  multiview with tally (red program, green preview).
- **A canvas for every destination:** up to eight canvases besides the
  main one (a 9:16 vertical, a square, a story), each with its own size,
  frame rate, scene layouts, recording and stream destinations, so 16:9
  goes to Twitch while 9:16 goes to Shorts. Each has its own replay buffer,
  projectors and multiview tiles, and the single virtual camera can target any
  canvas.
- **Advanced masks:** shape masks (rounded rectangle, circle, polygon,
  star, heart) with soft edges, gradient masks, and source masks that use
  any source or scene, a video included, as a live mask. They stack and
  animate.
- Audio interfaces: pick a microphone source's inputs (one input records
  as centred mono at full level) and a Mono switch per source. Interfaces
  with more than two inputs record inputs 1 + 2 by default.
- **Replay buffer:** keep the last 5–300 seconds of the program in memory
  and save them with a click or a hotkey.
- **Virtual camera:** the program as a camera for Zoom, Meet, FaceTime
  and other apps, updated with the app, and **Remove Virtual Camera**
  when you're done with it.
- Flip Horizontal and Flip Vertical for any source (the ISO file keeps
  the picture as captured).
- Streaming to Twitch, YouTube, Kick, Facebook, any RTMP/RTMPS server or an
  SRT endpoint, or to several at once, each with its own AAC bitrate and its
  own key kept in your system's credential store.
  Starting a stream during a recording no longer drops ISO frames.
- First launch finds your OBS scene collections and offers to import them,
  then **Optimize** picks settings this Mac can keep up with, for
  recording, streaming or both, from a measured profile of this Mac.
- **Automatic quality:** when enabled (`[governor] enabled = true`, off by
  default), a governor steps down previews (to 15 or 5 fps) and extra
  canvases (to 50%) under encoder pressure, and ISO frame rates (to 50%)
  only if `allow_iso_thinning = true`. It leaves the main program and
  stream bitrate alone, and settings you pin stay put.
- obs-websocket v5 compatibility (`isocast websocket enable`), so OBS
  remotes, Touch Portal, community Stream Deck plugins and obs-websocket
  scripts (obs-cmd, obsws-python) can drive Isocast.
- Profiles and scene collections, as in OBS, global hotkeys, the
  `isocast` CLI and MCP tools for agents, with every engine method
  described as OpenRPC (`isocast api spec --json`).
- A warning when another app or a busy or hot Mac threatens the
  recording, before frames drop.
- Automatic updates. macOS prompts name the engine "Isocast Engine".

**On Linux:**

- Screens and single windows, chosen in your desktop's screen-sharing
  dialog (or with `isocast screen pick`), cameras (including NV12-only
  ones), microphones, desktop audio, media files and web pages, recorded to the program and ISO files.
- NVENC on NVIDIA GPUs (1080p60 recording without dropped frames on a
  tested Tesla T4), VA-API (with OpenH264 fallback for bitrate-controlled
  H.264 on CQP-only drivers), and software OpenH264.
- Previews through shared memory when the app and engine run on the same
  computer, projectors and multiview (Wayland with X11 fallback), VST3 audio
  effects, and a system tray icon (StatusNotifierItem/DBusMenu).
- The virtual camera through a v4l2loopback device you set up; Isocast
  never loads the module or asks for root.
- OBS import from `~/.config/obs-studio`, a dark title bar, the app's own
  menu bar and icon, Linux key names and your desktop's file chooser for
  Open and Export.
- `isocast doctor` checks capture, the codec, camera access and real-time
  audio scheduling.
- Updates are manual (see [Download](#download)). On Hyprland, a closed
  window's ISO keeps its last picture until the take stops; window capture
  on GNOME and KDE isn't tested yet.

**On Windows (x64 preview):** scenes and sources (including WebView2 browser
sources and Windows Graphics Capture with cursor control), the program and
each source in its own file with direct NVENC or Media Foundation (including
10-bit HEVC Main 10 SDR), projectors and multiview, VST3 audio effects, and
streaming at a different size from the recording. The installer isn't
code-signed yet, so the virtual camera is omitted and unsupported.

**Coming next** (not in a release yet; see [coming soon](docs/coming.md)):

- **More remote control:** live video and sound for remote monitors (today
  remote windows in the app show stills at up to 5 fps, without sound), and a
  choice of where sound plays.
- **Windows:** a code-signed installer (required before shipping the virtual
  camera DLLs, omitted from the unsigned preview), and a Media Foundation
  virtual camera that works in every app.
- Later ideas: running real OBS plugins in a
  helper process, Elgato Stream Deck's own protocol and WebAssembly sources.

## A closer look

**Every source in its own file.** One take: the program video, an ISO file
per source and the session file that lines them up.

![One take in Finder: the program video, an ISO file per source and the session file that lines them up](docs/images/recordings.png)

**Studio Mode.** Line up the next scene in the preview while the program
stays on air, then take it live with a cut, a fade or a stinger.

![Isocast in the Studio layout while recording. Intro ("Starting soon / Weekly Stream · Episode 12" over a mountain lake) is staged in Preview on the left with Fade 300 ms, Fade to black, Cut, and Take in its header, and Screen is live in Program on the right. Below are the scene grid with Screen outlined in red and Intro in green, Sources, vertical Mic and Program meters, the Stats dock showing a 4.1 ms frame-time graph, 5,232 kb/s bitrate, 29.8 fps, CPU 4.2%, and 0 dropped frames, and the Controls dock.](docs/images/studio.png)

**Multiview.** The preview, the program and every scene in one window,
with a red tally on what's on air and green on what's next.

![The Multiview window in the top-8 layout. Across the top, PVW Intro is outlined in green and PGM Screen is outlined in red. Below them, all eight scene tiles are filled: Screen (outlined in red), Intro (outlined in green), Slides, Hardware, Audio, Demo Reel, Be Right Back, and Ending.](docs/images/multiview.png)

**A vertical canvas beside the main one.** The same sources laid out for
9:16, recorded and streamed alongside the main canvas.

![Isocast in the Dual 9:16 layout with the 16:9 Program monitor showing Screen beside the Vertical 9:16 monitor. The vertical canvas arranges the same show over the mountain landscape with rounded Terminal and Slide Deck cards stacked above the "Recording with Isocast" lower third. Scenes, Sources, vertical Mixer meters, three scheduled Cues, Controls, Stats, and Outputs surround the monitors.](docs/images/vertical.png)

**More canvases, one per platform.** Beyond the vertical one, add canvases
for Shorts, a square feed or anything else, each with its own size, frame
rate, scenes and stream destinations. The canvas monitor's menu switches
between them, and Settings › Video (More canvases) sets them up.

![Isocast in the Dual 9:16 layout with the extra-canvas monitor titled YouTube Shorts and tabs for YouTube Shorts and Feed. Its context menu is open, showing Canvas: YouTube Shorts (checked), Canvas: Feed, Show canvas monitor (checked), Edit main canvas (checked), Edit YouTube Shorts canvas, Use main layout for this scene, Record YouTube Shorts canvas, Set up YouTube Shorts stream, Projectors and multiview, and Canvas settings.](docs/images/canvases-menu.png)

![Settings on the Video page, showing the main canvas set to 1080p60 (1920 by 1080, 60 fps, SDR Rec. 709 blended in 8-bit). Under More canvases are YouTube Shorts at 1080 by 1920 and 60 fps and Feed at 1080 by 1080 and 30 fps, each with Follow main scene on and Record off, plus an Add a canvas menu.](docs/images/canvases-settings.png)

**Masks.** Show a source inside a shape (a circle, star, heart, polygon or
rounded rectangle) that you can move, size and turn, or let another
source's live picture, such as a video, decide what shows.

![The Interview scene with the Host landscape image cropped into a circle and the Image inspector open on the right. Under Effect filters, Shape mask is expanded with Edit on picture, Shape set to Circle, Center x 0.5, Center y 0.5, Width 0.56, Height 1, Rotation 0, Feather 3, Invert off, and Combine set to Intersect.](docs/images/masks-shape.png)

![The Reveal scene with the cozy desk image softly masked by a swirling vignette and the Image inspector open on the right. Under Effect filters, Source mask is expanded with Mask with set to Swirl, Goes by set to Brightness, Fit set to Fill and crop, Turns at 0.5, Softness 1, Scale 1, Center x and y 0.5, Invert off, and Combine set to Intersect.](docs/images/masks-source.png)

**Choose what gets its own file** in Settings › Output.

![Settings on the Output page, scrolled to ISO recording. Record own files is on with file name `{source}`, H.264 codec, MOV file type, High quality, and Record with filters off. Terminal and Slides are switched on with Audio set to Same as others, while the remaining sources are off.](docs/images/settings.png)

**Stream to several places at once.** Settings › Stream configures each
canvas's stream (and extra destinations under **Also stream to**) with its
own service, server and key.

![Settings on the Stream page with Canvas tabs for Main, YouTube Shorts, and Feed. Main is set to Twitch with its RTMPS ingest server, an empty Stream key field, Same as the canvas size, 6000 kb/s video, Constant (CBR) rate control, 160 kb/s audio, 2-second keyframe interval, Test and Optimize buttons, Manage chat, and Reconnect turned on.](docs/images/stream.png)

**Bring your OBS scenes:** on first launch Isocast offers the
scene collections it finds, then **Optimize** picks settings your computer
can keep up with.

![The Import from OBS dialog showing three discovered scene collections: Recording (selected, 2 scenes, 3 sources, Current in OBS, 1920x1080, 60 fps, x264, MKV), Streaming (3 scenes, 2 sources, 1920x1080, 30 fps, x264, MP4), and Vertical Shorts (2 scenes, 2 sources, 1080x1920, 30 fps, x264, MOV), with Back, Refresh, Choose OBS file, and Import buttons.](docs/images/obs-import.png)

![The Optimize settings dialog after running a check, summarizing "1080p60, H.264 High" with one recommended change, Program quality from Low to High, and Back and Apply settings buttons.](docs/images/optimize.png)

**Tuned to your Mac.** Isocast measures this Mac once, quietly, and
Optimize uses that machine profile to choose settings it can keep up with.
When turned on, **Automatic quality** (Settings › Output) lowers only what you allow (the
preview's refresh, extra canvas frame rates, and ISO frame rates if you opt
in) when the encoder falls behind, leaving the main program and stream
bitrate alone, and restores them once the load passes.

![Settings on the Output page, scrolled to Files and "When this computer can't keep up". Automatic quality is on ("Gives up detail before it drops frames"), Own files may skip is off, Keep at full rate is set to Nothing, and the status line reads "Now: At requested quality".](docs/images/governor.png)

**Script it.** The `isocast` command drives the same engine as the app.

![The isocast command in a terminal: putting a scene on air, starting a recording, adding a marker, switching scenes, stopping with three files and nothing dropped, then printing the show's chapters](docs/images/cli.png)

## Download

### Mac

1. Get the latest **Isocast.dmg** from
   [Releases](https://github.com/anomalyco/isocast/releases).
2. Open it and drag Isocast to Applications.
3. Isocast updates itself: it checks daily and asks before installing, or
   use **Isocast › Check for Updates…**.

You need a Mac with Apple silicon (M1 or later) and macOS 14.4 or later.
Intel Macs aren't supported.

### Linux

From [Releases](https://github.com/anomalyco/isocast/releases), download
`SHA256SUMS` and **one** `.deb` into a new, empty folder. Match your
distro and the architecture printed by `dpkg --print-architecture`
(`amd64` or `arm64`), then run the commands below in that folder. The
checksum verifies the download; the packages aren't signed.

**Ubuntu 24.04:**

```sh
sha256sum --ignore-missing -c SHA256SUMS && sudo apt install ./isocast-*-ubuntu24.04-$(dpkg --print-architecture).deb
```

**Debian 12 (bookworm):** install the `.deb` on stock bookworm for synthetic
recording. If [Tools › Diagnostics reports that PipeWire is unavailable](docs/images/pipewire-unavailable.png "The Audio section of Diagnostics showing a Warning row for 'PipeWire capture and playback': 'libpipewire-0.3.so.0 was not found', with the fix 'Install the PipeWire client library, then restart Isocast after your take. Synthetic sources do not need PipeWire.'"),
only PipeWire capture and playback are affected. For capture, use 1.0.5 or
later from bookworm-backports:

```sh
echo 'deb https://deb.debian.org/debian bookworm-backports main' | sudo tee /etc/apt/sources.list.d/bookworm-backports.list
sudo apt update
sudo apt install -t bookworm-backports libpipewire-0.3-0 pipewire wireplumber
sha256sum --ignore-missing -c SHA256SUMS && sudo apt install ./isocast-*-debian12-$(dpkg --print-architecture).deb
```

A Vulkan driver is required; a hardware GPU is recommended. On Debian 12
without a GPU (software Vulkan / lavapipe), Mesa 25 or newer from
`bookworm-backports` is recommended for heavier scenes.

**Browser sources:** both `.deb` packages include the browser helper. The tarball needs WebKitGTK 6
and GTK 4's `gtk4-broadwayd`. On Ubuntu, use the `.deb` to install the
AppArmor profile for WebKit's sandbox. Run `isocast doctor` to check it.

**Other glibc distributions (including Arch), or a per-user install:**
choose `isocast-linux-<arch>.tar.gz` for `uname -m` (`x86_64` or `aarch64`).
The portable build targets Debian 12's glibc 2.36 or newer. Install the
runtime libraries listed in the archive's `README.txt`, then run its
`./install.sh`; don't install it over a `.deb`.

**First launch:** Isocast uses your distro’s OpenH264 for software H.264
encoding and live previews if you haven’t installed Cisco’s binary. The wizard
and `isocast doctor` show which library is in use. If neither is available,
choose **Download** to get Cisco’s verified 2.6.0 binary as your user, or
run `isocast-openh264-install` later (`--remove` removes only that copy).
Cisco’s patent licence covers its own downloaded binary, not distro builds.
OpenH264 Video Codec provided by Cisco Systems, Inc.

**Packagers:** you can depend on a working OpenH264 2.x ≥ 2.6 with soname
`libopenh264.so.8`. Lookup is at run time: an explicit absolute
`$ISOCAST_OPENH264` path, then the verified Cisco download in
`~/.local/lib/isocast`, then the soname through the system loader.

When you add a
screen or window, your desktop asks which one to share (a source waiting
for a choice shows in **Choose screens and windows**, or run `isocast
screen pick`); if no picker opens,
install `xdg-desktop-portal` and your desktop's backend
(`xdg-desktop-portal-gnome` or `xdg-desktop-portal-kde`). `isocast doctor`
reports capture and codec problems.

**Updating:** finish any recording or stream, quit Isocast, run
`isocast engine shutdown`, then download the newer `.deb` and
`SHA256SUMS` into an empty folder and repeat the commands above. Settings
and recordings stay in place.

### Windows (preview)

1. Get `Isocast-…-windows-x64-setup.exe` (or `Isocast-…-windows-x64-portable.zip`)
   from [Releases](https://github.com/anomalyco/isocast/releases).
2. Run it. The build isn't signed yet, so SmartScreen shows a warning:
   choose **More info**, then **Run anyway**.

You need 64-bit Windows 11 or 10 (build 19045 or later). To update on
Windows, download and run the newer installer while Isocast is idle (it
refuses to replace a running recording).

As with any recorder, keep a backup for anything you can't redo.

### Run an engine on a server

Use the portable Linux tarball for the server's `uname -m`. On Debian 12,
install `libssl3 libgcc-s1 libvulkan1 mesa-vulkan-drivers curl bzip2 ca-certificates`
(use your GPU's Vulkan driver instead of Mesa's software driver if available).
From the unpacked tarball, run as the user who will own the recordings:

```sh
./install.sh --engine-only
export PATH="$HOME/.local/bin:$PATH"
isocast doctor
isocast remote enable
isocast remote pair --show --output invite.txt
```

The CLI starts the daemon. Nothing opens a desktop window, and installation
alone does not enable network access. Copy the one-use invitation file
privately to the controlling computer running the same Isocast build and
run `isocast remote pair HOST:PORT --code-stdin < invite.txt` before it
expires (then delete the file). Check `isocast --engine NAME status`.
Allow TCP 47470 only from intended clients on your LAN or VPN. See
[Remote engines](docs/remote-engines.md) for permissions, keys and revocation.

The install downloads verified Cisco OpenH264 for software H.264 recording
and streaming (`--engine-only --no-openh264` skips it). GStreamer adds file
decoding; PipeWire adds desktop capture and playback; GTK 4 and WebKitGTK 6
add browser sources when WebKit's sandbox is available. None is needed for
synthetic takes or RTMP.

## First steps

1. **Open Isocast and allow access.** On a Mac, the permissions step asks for
   screen recording, camera and microphone access; macOS may ask you to
   reopen Isocast after granting screen recording. On Linux, your desktop
   asks which screen or window to share when you add one.
2. **Pick a start.** *Start with this Mac* (*this computer* on Linux,
   *this PC* on Windows) builds ready-made scenes from your screen, camera
   and microphone. *Import from OBS* brings an OBS scene collection over.
3. **Record.** Press **Start Recording**, then **Stop**. **File › Show
   Recordings** opens the folder.

More in [Getting started](docs/getting-started.md).

## FAQ

**Can I import my OBS scenes?**
Yes. *Import from OBS* (or `isocast setup import-obs`) reads OBS scene
collections and profiles from `~/Library/Application Support/obs-studio`
on a Mac, `~/.config/obs-studio` on Linux, or an exported `.json`, and lists anything without an Isocast equivalent.
The [OBS parity table](docs/obs-parity.md) shows how each OBS source,
filter and transition maps.

**Does it work with my Stream Deck?**
Through obs-websocket. Run `isocast websocket enable`; it prints the
address (`ws://127.0.0.1:4455`) and a password once. Enter both in the
tool's OBS WebSocket settings: Touch Portal, Streamer.bot, Bitfocus
Companion, community Stream Deck plugins that use obs-websocket, or
scripts like obs-cmd. Elgato's official Stream Deck OBS actions use their
own OBS plugin rather than obs-websocket, so they don't connect.

**Does it support stingers and WebM?**
Yes: stinger transitions with track mattes, and WebM (VP8 or VP9, with
transparency on macOS and Linux) and MKV files in media sources and stingers, so older OBS
stingers in VP8 work too. On Windows, playback uses Media Foundation and
names the Microsoft Store extension to install (such as Web Media Extensions
or VP9 Video Extensions) if a decoder is missing. Stingers play their sound.

**Can I edit in Isocast?**
No, Isocast is a recorder. Export a take to your editor instead:
`isocast project export-nle` writes a Final Cut Pro, Premiere Pro,
Resolve or OpenTimelineIO project with every ISO source on its own track,
pointing at the files you recorded. Nothing is re-encoded or copied.

**Can an AI agent set up or run my stream?**
Yes. [Connect it](docs/agents.md), then ask for what you want: "make me a be
right back scene", "why is my mic quiet?". The agent can also start and stop
recordings and streams, so give it the same care as any tool that can act for
you. Everything it changes in your setup is in **Edit › History**, with Undo.

**Can it stream to Twitch or YouTube?**
Yes: Twitch, YouTube, Kick, Facebook or any RTMP/RTMPS server, or
several at once, while recording if you like. See [Streaming](docs/streaming.md).

**Where do my recordings go?**
To `~/Movies/Isocast` on a Mac and `~/Videos/Isocast` on Linux and Windows,
unless you choose another folder in Settings › Output, one folder per
recording. Each take holds the program video, one
file per ISO source (`SCREEN-…`, `CAMERA-…`) and a `.session.json`.
Files are committed every half second, so a crash loses about the last
0.5 s, and Isocast repairs the files on its next launch (a power cut can
lose more; nothing is guaranteed then). [More on crash-safe
takes](docs/crash-safe-takes.md).

**Is it free? Is it open source?**
Yes and yes: free, MIT or Apache 2.0. It's a new app written in Rust, not
a fork of OBS, and no OBS code was read or copied.

**Does it work on Windows or Linux?**
Linux, yes: Ubuntu 24.04 and Debian 12. Windows has an early x64 preview
(see [Download](#download)).

## Docs

- [Getting started](docs/getting-started.md),
  [recording](docs/recording.md), [streaming](docs/streaming.md),
  [network inputs](docs/network-inputs.md), [slides](docs/slides.md),
  [advisor](docs/advisor.md), [chat](docs/chat.md)
- [Hotkeys](docs/hotkeys.md), [cues](docs/cues.md),
  [scenes as code](docs/scenes.md), [plugins](docs/plugins.md)
- [Let an AI agent run Isocast](docs/agents.md), and its
  [scene design guide](docs/scene-design.md)
- References: [CLI](docs/cli.md), [setup files](docs/setup-reference.md),
  [MCP tools for agents](docs/mcp-tools.md)
- [Benchmarks against OBS](docs/benchmarks.md),
  [OBS parity](docs/obs-parity.md), [coming soon](docs/coming.md)

---

Building from source, how it works inside, and how to contribute:
[CONTRIBUTING.md](.github/CONTRIBUTING.md). Licensed under
[MIT](LICENSE-MIT) or [Apache 2.0](LICENSE-APACHE); third-party licences
are in [THIRD_PARTY_NOTICES](THIRD_PARTY_NOTICES).
