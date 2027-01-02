# Streaming

Isocast streams the program (the canvas and the program mix) live over
RTMP or RTMPS as H.264 and AAC, with its own RTMP client. A stream runs on
the live engine next to any recording: starting or stopping a recording
doesn't touch it, and a slow connection never costs the program or a
recording a frame.

## Setting it up

Add a `[stream]` section to the setup and keep the stream key in your system's
credential store (macOS Keychain, Windows Credential Manager, or Linux Secret
Service):

```toml
[stream]
service = "twitch"            # custom, twitch, youtube, kick or facebook
# server = "rtmps://…/app"    # required for custom and kick; overrides a preset
video_bitrate_kbps = 6000     # default 6000
# rate_control = "constant"   # constant (default, CBR) or average
keyframe_interval_seconds = 2 # default 2, as Twitch and YouTube ask
audio_bitrate_kbps = 160      # 64, 96, 128, 160 (default), 192, 256 or 320
# width = 1280                # the size sent; default: the canvas, scaled
# height = 720                #   down to fit 1920×1080 (1080×1920 upright)
# reconnect = { enabled = true, max_retries = 25, delay_seconds = 2 }
```

```sh
isocast stream key set        # paste the key; it isn't echoed (or pipe it in)
isocast stream start          # returns once live, or says what to do
isocast stream status [--json]
isocast stream stop
isocast stream key clear
```

Only a person on the engine computer can store or clear keys and configure
destinations. In MCP, use `call` with `stream_start`, `stream_stop` and
`status` (or `overview`) for stream health. Watchers get
a `stream` event at every state change (connecting, live, reconnecting,
failed, offline), bitrate-warning changes, and warnings when the stream
drops frames or audio chunks. `audio_dropouts` counts mix chunks lost at
the encoder tap and AAC packets discarded by the send queue. A
`bitrate_warning` appears after sent video stays above 130% of the video
target for five seconds; it clears when the rate recovers or the connection
leaves live. Warnings do not change the configured bitrate or rate control.

The stream key is never part of a setup, `get`, `status`, logs, errors or
`--json` output (errors have it replaced by `<stream key>`). On macOS, it is a
generic password in the login Keychain: service `<app bundle id>.stream`
(`dev.isocast.release.stream` for Isocast.app, `dev.isocast.isocastd.stream`
for the dev app, `dev.isocast.unbundled.stream` for a bare `isocastd`),
account the service name (`twitch`), or the server address for `custom`.
Each build has its own service because macOS lets only the build that saved
an item replace it. Up to 0.0.3 every build used `dev.isocast.stream`; a
build moves a key from there to its own service once, when it may read it
without a prompt, and ignores one another build saved (#63).

On Windows, keys live in Windows Credential Manager with no plaintext-file
fallback (see [Windows native path](#windows-native-path-qualification-in-progress)).
On Linux, keys live in the desktop keyring through the D-Bus **Secret Service**
(GNOME Keyring, KWallet, KeePassXC) when one answers on the session bus, with
attributes `application = "isocast"`, `service`
(`dev.isocast.unbundled.stream` when unbundled) and `account`. Isocast never
opens unlock or confirmation prompts: a **locked keyring** (or any other
keyring failure) is an error and never falls back to a file write. When there
is no session bus or no Secret Service on it (headless hosts, CI, VMs), or when
`ISOCAST_SECRET_STORE=file` is set, keys fall back to **plaintext `0600`
files** under `keys/` inside the engine's setup folder (`setup/keys/`, or
`setup/blood/keys/` after upgrading from 0.0.19), readable by any process
running as that user. On a default upgrade from 0.0.19, existing credentials
in `$XDG_CONFIG_HOME/isocast/credentials` or the legacy keyring are copied on
first read without modifying the originals. `ISOCAST_SECRET_STORE` accepts
`secretservice` or `file` (any other non-empty value is refused); `file`
never queries the OS keyring.
For local testing the daemon also takes a key from `ISOCAST_STREAM_KEY`.

A server on the local network (an RTMP relay or another Mac) needs macOS's
Local Network permission: the first stream to it asks to allow "Isocast
Engine". Turned off, a `.local` name can't be looked up and an address
fails with "No route to host"; the error says where to turn it on (System Settings → Privacy & Security → Local
Network). Isocast can't read that setting, so `isocast permissions` doesn't
list it (#57).

## Leaving music out of Twitch VODs

In the app, right-click a source in the Audio Mixer and turn on **Leave
out of Twitch VOD** (it's there once a Twitch destination is set up). In a
setup it's `audio.leave_out_of_vod = true` on each audio source to exclude;
from the CLI, `isocast audio music --leave-out-of-vod` for a source named
`music` (MCP: `apply` with a `patch` setting `audio.leave_out_of_vod: true` on
that source).
The default is
false.
Keep music on its own source: any music also captured by a mic or desktop
source stays in that source's mix.

Start the Twitch stream with at least one exclusion, even if that source
is muted or off air. This reserves a second stereo AAC track on the same
RTMP(S) connection. Each track uses `audio_bitrate_kbps` (320 kb/s total
at the default). After startup, `isocast audio music --leave-out-of-vod false`
puts music back in the archive mix. Re-enable the flag to exclude it again.
The second track stays open until stop. If the first exclusion is added
after a single-track start, the change takes effect at the next stream
start. Reconnecting preserves the original track layout.

The live mix, local recordings, replay and other services keep their
normal audio. The archive mix follows the same canvas, filters and levels.
An excluded source can still duck another source through its sidechain.

While you're live, the app's status bar and Streaming details show any
warning. Check `isocast stream status --json` for each destination. `vod_track: true`
means Isocast is sending track 1 alongside the usual live track 0. Twitch
doesn't confirm archive selection over RTMP. Check a short saved broadcast
with cleared audio before relying on the separation. `vod_warning` and
`warning` events flag missing support, unconfirmed negotiation, encoder
or send failures, and exclusions waiting for restart. A non-Twitch
destination with exclusions reports that it gets the full live mix.

## Several destinations at once

The `[stream]` section is the main destination (id `main`). More go in
`[[stream.destinations]]`, and `isocast stream start` streams the same
program to every one that is on, each with its own key, connection,
state, reconnects and counters: one failing (a wrong key, an ingest that
drops) never stops the others or a recording.

```toml
[stream]
service = "youtube"
video_bitrate_kbps = 6000

[[stream.destinations]]
id = "twitch"
service = "twitch"

[[stream.destinations]]
id = "backup"
service = "custom"
server = "rtmp://relay.local/live"
video_bitrate_kbps = 3000     # its own bitrate and size need an encoder
width = 1280                  #   of their own
height = 720
# enabled = false             # `stream start` skips it unless --only names it
```

A destination sets its service, server, `enabled`, and optionally its own
`video_bitrate_kbps`, `width`/`height`, `rate_control`,
`keyframe_interval_seconds` and `audio_bitrate_kbps`. Any omitted field — and
always `reconnect` — comes from the main destination, which stays the default
for the others even while the main one is turned off.
Destinations with the same encoding settings (size, video bitrate, rate
control, keyframe interval and audio bitrate) share one H.264 encoder (one
hardware session, encoded once and sent to each connection); one with different
encoding settings gets an encoder of its own only if this
Mac's encoders have room by the capacity estimate (#66, counting the
recording only while one runs); otherwise `stream start` refuses, naming
those destinations and how to share an encoder instead.

```sh
isocast stream destination add twitch            # id "twitch"
isocast stream destination add custom --id backup --server rtmp://relay.local/live \
    --video-bitrate-kbps 3000 --width 1280 --height 720
isocast stream destination set backup --enabled false
isocast stream destination set backup --clear video_bitrate_kbps --clear size
isocast stream destination remove backup         # not main, not while it streams
isocast stream key set --destination twitch      # each has its own key
isocast stream start [--only twitch]…            # every enabled one, or these
isocast stream stop [--only twitch]…             # the others keep going
isocast stream status [--json]                   # every destination
```

Each destination's key is its own credential-store item under the build's
service (see above): the main one keeps the account it always had (`twitch`, or
a custom server), an added one's is that account with its id (`twitch [alt]`),
so two channels on one service keep two keys. In MCP, use `only` on
`stream_start` and `stream_stop` to select configured destinations.
`stream_destination_set` can change the main stream's enabled flag and
encoder settings. Only a local person can change its service or server,
additional destinations or another canvas's stream.
`stream_start` and `stream_stop`
return the first destination's status (the main one's if it took part)
with every destination's in `destinations`; `status.stream` stays the
main destination's and `status.streams` lists them all; `stream` events
carry the destination's `id`. Settings › Stream lists the destinations
(on/off, state, service, server, key, own bitrate and size), and the
status bar's LIVE details show each one's state.

## The vertical canvas's stream

A setup's vertical canvas (`[vertical]`) streams its own program to its
own `[vertical.stream]` destinations, with keys of its own: their
Keychain accounts start `canvas:vertical:<id>:` (for example
`canvas:vertical:main:twitch`), so a vertical key never replaces the main
canvas's. The CLI and MCP take `--canvas vertical` / `canvas: "vertical"`
on every stream and key command. In the app, Settings › Stream starts
with a **Canvas** choice, Main or Vertical (shown once there is a vertical
canvas), and the same service, server, key and destination
steps for each. Start Streaming starts the vertical canvas's streams too
when they are set up with keys (else it says what's missing, with a way
to Settings), and stops them with the main one's; the canvas monitor's
menu starts or stops them alone. The status bar adds the vertical
canvas's state (`vertical live for 00:12:34`, `vertical reconnecting`).

## More canvases: a shape per platform (#84)

Beside the main canvas and `[vertical]`, a setup can have up to seven
more canvases (eight with the vertical one), each with its own id, size,
frame rate, scene and destinations: 16:9 to Twitch from the main canvas,
9:16 to YouTube Shorts and TikTok, 1:1 to a feed, at once.

```toml
[[canvases]]
id = "shorts"
name = "YouTube Shorts"
width = 1080
height = 1920
fps = 60                 # the main canvas's if absent
follow_main = true       # false: it switches its own scenes
recording = {}           # record its program too ("{date} {time} shorts")

[canvases.stream]
service = "youtube"
video_bitrate_kbps = 5000

[[canvases.stream.destinations]]
id = "tiktok"
service = "custom"
server = "rtmps://push.example/live"
keyframe_interval_seconds = 1   # each destination may set its own
audio_bitrate_kbps = 128        # rate_control, keyframes and audio too
```

A scene is drawn on a canvas by its arrangement for it,
`[scenes.canvases.shorts]` (`layout`, `items` in that canvas's pixels),
else the main picture letterboxed. Destinations of one canvas with the
same format share one encoder. The CLI has `isocast canvas list|add|set|
remove`, and every stream command takes `--canvas ID`; in MCP, use `call` with
`canvas_add`, `canvas_set`, `canvas_remove` and `canvas` on the stream methods;
Settings › Video (More canvases) and
Stream › Canvas do the same.
Keys are each canvas's own (`canvas:<id>:<destination>:<account>`).
Only a local person can remove a canvas with a stream.
obs-websocket's `GetCanvasList` lists every canvas. Aitum Vertical
Canvas's vendor requests (`aitum-vertical-canvas`) answer in the plugin's
shapes: `width`/`height` pick the first canvas of that size (none
matching is `success: false`); `version`, `current_scene`, `get_scenes`,
`status`, `start|stop|toggle_streaming`, `start|stop|save_backtrack`
(that canvas's replay buffer) work. The engine refuses `update_stream_key`
and `update_stream_server` from obs-websocket. `switch_scene`
switches every canvas that picks its own scenes (one following the main
scene keeps following it). A canvas isn't recorded, paused or given
chapters on its own (the main recording takes every recorded canvas), so
those requests and the virtual camera ones answer `success: false` with
why.
Importing an OBS profile brings Aitum Multistream's outputs (as
destinations) and Vertical Canvas's canvases and outputs; their keys stay
in OBS.

In the app (#120), the canvas monitor at the stage's right shows one extra
canvas at a time; its line's ⌄ menu switches between them and has Edit
<name> Canvas (the editor then edits that canvas's arrangements), Record,
Start/Stop Stream, Start/Stop/Save Replay Buffer and Program/Preview
Projector for the canvas it shows. A scene's right-click menu opens a
Scene Projector on any canvas, and Multiview shows the extra canvases'
programs in its last tiles. On the method table a projector takes
`canvas: ID` (`isocast projector open program --canvas shorts`) and a
multiview `canvases: [ID, …]` (`--canvases shorts,square`; at most half
its scene tiles). The virtual camera shows a canvas's program with
`virtual_camera.target = "canvas"` and `canvas = "shorts"`.

## A stream setup in one call

`isocast template apply stream-starter` makes a scene collection ready to
stream with, from this machine's devices: Starting soon, Live (screen with
camera), Camera, Be right back and Ending.

```sh
isocast template apply stream-starter \
  --handle @you --title "Building a compiler" --chat you \
  --music ~/Music/waiting.m4a --countdown 5 --accent "#6cc5ff"
isocast collection switch stream
```

Every option can be left out. `--dry-run` changes nothing and prints what it
would make (with `--json`, the whole setup). `isocast template list` describes
the options; the methods are `template_list` and `template_apply`.

- The collection in use isn't touched. The new one is switched to only with
  `--switch`, or when none is in use yet. `--merge` adds the scenes to the
  current collection instead: nothing there changes, devices it already
  captures are used as they are, and ids that were taken get a number, listed
  in the result.
- A camera or screen that isn't there or isn't allowed becomes a plain
  placeholder; other missing devices are left out. The result lists both under
  `missing`.
- Scenes are laid out for the canvas's own size, and again for the vertical
  and other canvases there are. Vertical layouts keep clear of where phone apps
  draw their own bars, captions and chat, and leave the chat out: the apps show
  theirs.
- `--accent`, your channel's colour, fills Starting soon, Be right back, Ending
  and the name plate. Without it they are near-black.
- The microphone and desktop audio are heard only in Live and Camera
  (`audio.follow_scene`), so a break never broadcasts the room.
- The countdown starts each time Starting soon goes on air. To go to Live by
  itself when it ends: `isocast cue set --when-countdown-ends countdown
  --switch live` ([cues](cues.md)).

## Cover: hide everything at once

When something private is on screen, **Cover** in the app's Controls dock
hides it from every viewer and mutes the microphones; **Uncover** puts it
back. Settings › Cover has the scene viewers see, the mute and the hotkey.
From the CLI:

```sh
isocast cover on --reason ".env opened"
isocast cover off
isocast cover status
```

`cover on` cuts every canvas to the cover, whatever is on air and in Studio
Mode too: its streams, its recording's program file, program projectors and
the virtual camera (even one showing a source or a scene directly). It ends
any transition and mutes the microphones. Running outputs usually show the
cover within two or three frames. The reply also tells you if the engine
could save the change for a restart. `cover off` shows each canvas's scene
again and lifts the mute; the setup never changes. The method is `cover` (MCP:
`call` with `method: "cover"`), and
the hotkey actions `cover.on`, `cover.off` and `cover.toggle`.

When you uncover a scene with a screen, window or application, viewers keep
seeing the cover (or black) until each of those sources supplies a picture
captured since you uncovered. A virtual camera showing a screen directly
waits too. The microphone mute lifts immediately. Any microphone audio still
queued from before the mute is discarded, even if you change its sync offset.

On macOS, Isocast requests a fresh picture of the same target so even a
motionless screen can return. On X11 it wakes the capture thread for another
read. Windows and PipeWire wait for the next frame from the system. If the
system sends no updates, the cover can stay up until something changes on
screen. PipeWire frames without a reliable capture time can't release the
cover. A timeout never brings back an old picture.

```toml
[cover]
scene = "brb"   # what viewers see; leave it out for black
mute = true     # mute all audio (default)
```

A cover scene can't show a screen, window, application, `rtmp` or `rtsp`
source, not even hidden, or through a nested scene or a mask, and cannot use
active temporal playback (`delay_ms` above 0, `freeze = true`, or `speed`
other than 1.0 on a source with `history_frames` above 0): the setup is
refused. A cover scene renders in full or falls back to solid black. With `mute = true` (the default), all program, stream and preview
audio is muted while ISO files keep recording. When a local person sets
`mute = false`, only microphone sources (`microphone`, `mic`, `audio_input`,
`tone`) stay audible; other audio stays muted. Only a local person may turn
`cover.mute` off, it cannot be changed while Cover is on (uncover first),
and a Cover restored after a restart is always muted.

While it is covered:

- `switch_scene`, `take` and changes to the setup choose what comes back, and
  never uncover. A switch's reply says `covered: true`.
- `status.scene` is the scene that comes back; `status.cover` says what viewers
  see, since when and why. A `cover_changed` event follows each change.
  Each has a `cover.revision` that increases for the life of the daemon.
  Ignore older revisions on other connections. If another change wins
  while a call waits, its reply reports the latest state and a warning.
- `cover.mute` is locked while Cover is on (even for a local person);
  uncover first to change it.
- It stays on until someone turns it off, even if the engine crashes or
  restarts. Outputs and the recovery file share a one-second deadline.
  `shown_after_ms` measures only the outputs. A restart protection warning
  means the last change may not survive a crash. Once storage responds,
  confirm the state you want with `isocast cover on` or `isocast cover off`.
  The toggle hotkey would reverse it.
- A take's manifest lists the covered spans in `covers`.

What it can't do:

- **Recall what was sent.** Pictures and sound still waiting to be sent, usually
  the last quarter of a second, never are; viewers keep the last picture they
  got for that moment. What the service already has, it has.
- **Hide it from your own files.** ISO files keep recording the screen and the
  microphones, and the replay buffer still holds the seconds before.
- **Hide your own previews** of a source, a scene or the staged preview, or a
  projector showing one of those.
- **Keep desktop or app audio live when `mute = false`.** Even with
  `cover.mute = false`, desktop, application, browser and network audio stay
  muted; only microphones, test tones and visible media in the cover scene
  stay audible.

## Hide apps from a screen

On a Mac, a screen source can leave apps out, like Messages or a password
manager. You still see them; preview, program, streams, recordings and the
screen's own ISO file don't. In the app it's **Hide apps** in the source's
Properties. From the CLI:

```sh
isocast app hide Messages              # in every screen source, or --source ID
isocast app hide com.example.notes     # it needn't be running, or installed
isocast app list
isocast app show Messages
```

```toml
[[sources]]
id = "screen"
kind = "display"
hidden_apps = [{ id = "com.apple.MobileSMS", name = "Messages" }]
```

The bundle id decides; the name is for you. Ids that go on from it count too,
so Chrome's web apps go with Chrome, and so does what runs from inside the
app. The methods are `hide_app` and `unhide_app`.

**When a hidden app opens.** macOS leaves out running apps, with every window
they open later, but not one that starts afterwards. So each picture is held
back until Isocast has seen what is running. If a hidden app has just started,
the source keeps its last picture until macOS has confirmed a capture without
that app: about half a second for a small app. If that can't be done, the
source stays on its last picture, tries again and says so; it never falls back
to the whole screen. Changing the list works the same way and never restarts a
recording. If you hide an app that is on the screen and it can't be left out
within two seconds, the source goes black instead, until it can.

**While you record, stream or use the virtual camera**, anyone may add an app,
agents too. Taking one off is restricted: a patch that would is refused, undo
and restore keep the app hidden, a screen source added meanwhile starts with
it hidden, plugins are refused, and the default compact MCP server blocks
`unhide_app` in `call` and `run`. Remove a hidden app in Properties or with
`isocast app show`. MCP always blocks `unhide_app`, and remote CLI/MCP
clients treat it as local-only; agents with local shell access can still run
`isocast app show`.

What still shows:

- **Its notification banners**, which are Notification Center's. Hide that too.
- **Its icon in the Dock**, a minimized window's thumbnail there, and its name
  in the menu bar while it is in front.
- **Its menu bar icon** on macOS 26 and later, where Control Center draws them.
- **Anything it put elsewhere**: a link in a browser, a file on the desktop.
  A password manager's pop-up in a browser is the browser's window, so hiding
  the password manager doesn't hide it. Use Cover for a secret in an app you
  didn't hide.
- **The app on another screen source.** Each one hides its own list.

Its menus, sheets, pop-ups and Open and Save dialogs are its own windows and
go with it. **Its sound isn't changed**: system audio still has it unless
`exclude` on that source leaves it out, and an application audio source of it
goes on.

A window or application source that names the exact hidden app still shows it;
partial names of hidden apps no longer capture, and `device` or raw window
handles are not accepted. While you're on air only you can add one, in the
app or with `isocast`; agents and plugins have to have the app shown first. Windows and
Linux can't leave an app out of a screen, so they refuse the setting. A setup
from a Mac opens there with its list kept and a warning on the source that
those apps would show.

An app that opens, draws and quits again within a tenth of a second could be
missed. Checking takes about 1 ms for each picture while something is hidden,
and nothing otherwise.

## Twitch chat

A `chat` source shows a channel's chat over a transparent background:

```toml
[[sources]]
id = "chat"
kind = "chat"
channel = "you"       # as in twitch.tv/you
width = 480
height = 720
text_size = 28
```

It is read anonymously: no login or key, and nothing can be sent. A message
moderators delete, the messages of someone they time out or ban, and a cleared
chat disappear at once. It reconnects by itself; messages from before a gap
are removed, because deletions during it were missed. Nothing is kept on disk.

A channel that doesn't exist is the source's `error` in `isocast status`; a
connection that is down is its `warning`. Overlays are rendered natively (up
to 8 overlays and 8 channels: single, merged or pinned-only). Twitch emotes
show as still pictures (PNG, WebP, or the first frame of a GIF); Kick and
YouTube emotes stay plain text. To read chat or pin messages from the app, CLI, MCP or scripts
(`isocast chat`, `chat_read`, `chat_pin`, or `isocast mcp --tools chat`),
see [chat.md](chat.md).

## Service presets

Each preset fills in the service's documented ingest server, RTMPS where
the service supports it. A `server` in the setup replaces it (for example
a nearer Twitch ingest from the list below).

| Service | Server | Source |
|---|---|---|
| `twitch` | `rtmps://ingest.global-contribute.live-video.net/app` | Twitch's ingest list, entry "Default" (`url_template_secure`): https://ingest.twitch.tv/ingests; URL format: https://dev.twitch.tv/docs/video-broadcast/ |
| `youtube` | `rtmps://a.rtmps.youtube.com/live2` (port 443) | YouTube's RTMPS ingestion guide (port 443, SNI): https://developers.google.com/youtube/v3/live/guides/rtmps-ingestion and https://support.google.com/youtube/answer/10364924; YouTube Studio shows this address as the RTMPS stream URL |
| `facebook` | `rtmps://rtmp-api.facebook.com/rtmp` | Live Video API, getting started (RTMPS only; the key is everything after `/rtmp/`): https://developers.facebook.com/documentation/live-video-api/getting-started |
| `kick` | none: each channel has its own | Copy the Stream URL from Kick's Creator Dashboard (Channel → Stream URL and Key); Isocast adds the `app` path if it's missing |
| `custom` | `server` | Any RTMP or RTMPS server, or `srt://` (caller mode, bare IP literal) |

Kick and Facebook only take RTMPS; the setup check says so for an
`rtmp://` server. Stream keys pasted into a preset `server` URL are refused
(and stripped when loading older saved setups). On Windows, each
destination's `audio_bitrate_kbps` maps to the nearest of 96, 128, 160 or
192 kb/s with a warning at stream start.

## How it works

- **Encoding.** VideoToolbox H.264, High profile, real time, no B-frames
  (decode order is presentation order, so FLV needs no composition
  offsets), Rec. 709 tags, speed over quality. The engine asks for every
  keyframe itself, on a grid that starts at each connection's first frame
  (a keyframe), so they come exactly every `keyframe_interval_seconds`
  from the start.
  Rate control: `average` is AverageBitRate plus a one-second
  DataRateLimit at the target, so still scenes send far less (a static
  1080p60 card: 150–350 kb/s of 6000); `constant` is VideoToolbox's
  ConstantBitRate, which pads still scenes to exactly the target every
  second, at the cost of overshooting very busy scenes by ~7–17% more.
  `constant` is the default for every service: YouTube's encoder guidance
  asks for CBR (and warns about streams far under their bitrate), and so
  does the usual advice for Twitch; OBS offers the same two modes for the
  Apple encoder (CBR on Apple silicon since OBS 28). Very busy scenes (full-screen noise, fast
  particles) overshoot the target in both modes: the encoder stops raising
  its quantizer near 49. AAC-LC via AudioToolbox at 48 kHz stereo, in its
  constant bitrate mode: every second carries `audio_bitrate_kbps`, even
  silence (the default mode sent ~2 kb/s of a 160 target for silence and
  ingests flagged it); frame times are
  moved back by the encoder's priming, so sound and picture line up.
  On macOS, the default `CrashSafeWriter` uses the same constant-bitrate AAC
  encoder for recordings (128 kb/s per channel; only the legacy
  `ISOCAST_CRASH_SAFE=0` `AVAssetWriter` path keeps `AVAssetWriter`'s default
  bitrate mode).
  When the stream's size isn't the canvas's, the encoder scales.
- **Protocol.** FLV tag bodies (AVC and AAC sequence headers, `onMetaData`)
  over Isocast's RTMP client, written from Adobe's RTMP specification:
  plain handshake, 4096-byte chunks, `connect` (app, tcUrl, flashVer,
  type nonprivate), `releaseStream`, `FCPublish`, `createStream`,
  `publish` (live), and answers to window acknowledgements, peer
  bandwidth and pings. RTMPS uses native-tls (Security.framework's TLS and
  the system's trusted certificates); `ISOCAST_STREAM_CA_FILE` can add one
  more certificate authority for testing against a local server.
- **Queueing.** Encoding and sending run on their own threads; audio and
  video are put in time order. If sending falls more than a second
  behind, queued video other than keyframes is dropped, and new video
  until the next keyframe (so what follows still decodes); keyframes and
  audio stay, up to five seconds. `congestion` in the status is how close
  the queue is to that second. If encoding itself falls behind (the
  media engines are busy, for example with recordings), program frames it
  can't take are skipped; they count in `dropped_frames` too. The tap holds
  at most eight packets, and the H.264 encoder admits at most four frames
  awaiting callbacks, so a stalled stream cannot retain the whole program
  frame pool. Audio lost at the tap is counted immediately, even while the
  encoder is blocked; gaps are filled with bounded chunks of silence.
- **Reconnecting.** After a dropped connection the stream reconnects
  every `delay_seconds`, up to `max_retries` times, and resumes with the
  metadata, sequence headers and a fresh keyframe, its timestamps
  starting again from zero. A first connection that fails is reported at
  once (it is usually the server or key). Each outage gets all of
  `max_retries`: the count starts again whenever the server accepts the
  stream. Connections that drop within 10 s are counted too, and
  `max_retries` of them in a row also end in `failed`, so a server that
  accepts the stream and drops it straight away (as some do for a wrong
  key) isn't retried forever; when the server accepted every connection
  and dropped each one, the error adds a hint to check the key.
- **Stopping.** A stop says goodbye to the server (`FCUnpublish`,
  `deleteStream`); if the server has stopped reading, the connection is
  cut after 0.5 s rather than waiting out the write timeout.

## Testing locally

### Windows native path (qualification in progress)

Windows reuses the RTMP/RTMPS client, destination and canvas routing, shared
live encoders, send queues and reconnect logic above. The native video path
uses H.264 NVENC or Media Foundation, and audio uses Microsoft's AAC-LC MFT.
Matching-size main and portrait streams are exercised by `e2e.py --only
stream --only vertical` on Windows. Live GPU scaling (`ProgramScaler`) is
wired in the Windows live encoder, though live scaling and the combined
recording/stream encoder-admission integration remain separate qualification
items; these short scenarios do not certify either of them.

The native AAC encoder accepts 96, 128, 160 and 192 kb/s. Its configured
average bitrate does not keep simple audio near that rate. For live outputs,
Isocast prefixes standard AAC fill elements when needed, budgeting by encoded
samples rather than wall time. It never truncates the encoder's payload or
changes the decoded audio. Native packets already above budget are preserved,
so this is not a hard peak-bitrate limiter. Recording packets are unchanged.

Windows keys use generic entries in **Windows Credential Manager**, persistent
on this machine for the same user. Target names start with `Isocast/v1/` and
encode the service/account in hexadecimal: Windows compares target names
case-insensitively, but stream paths and destination accounts are case-sensitive.
The current unbundled Windows service is `dev.isocast.unbundled.stream`.
On Windows, keys are not written into setup files, and there is no
plaintext-file fallback (unlike headless Linux; see [Setting it up](#setting-it-up)).
Some network-only SSH or service logons have no credential store (Windows
error 1312); use the signed-in Windows desktop session for storing keys.
The CLI disables console echo before displaying its secret prompt and fails
closed if it cannot do so; piped stdin remains supported.

Positive Credential Manager round-trip and the full streaming acceptance
matrix remain separate from the matching-size media checks above. The
`ISOCAST_STREAM_KEY` test override is not evidence of credential persistence.

### Loopback receiver

Never stream to a real service while testing. An ffmpeg listener stands
in for one:

```sh
ffmpeg -listen 1 -i rtmp://127.0.0.1:19350/live/KEY -c copy out.flv
```

with `server = "rtmp://127.0.0.1:19350/live"` and the key `KEY`. For
RTMPS, put a TLS terminator in front (ffmpeg's `rtmps` listener doesn't
take a certificate), for example
`socat OPENSSL-LISTEN:19351,cert=server.pem,key=server.key,verify=0,fork TCP:127.0.0.1:19350`,
use `rtmps://localhost:19351/live`, and start the daemon with
`ISOCAST_STREAM_CA_FILE` naming the CA that signed `server.pem`.
