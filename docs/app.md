# The desktop app

> **Current engine note:** The shipped 1.0 desktop app is
> `blood/apps/isocast-ui` (installed as `isocast-ui`), covering macOS, Linux
> and Windows, with `--snapshot` for headless layout checks, unified
> selection and group editing, **File › Remote Engines…**, and a Linux system tray
> icon. The notes below describe the earlier `crates/isocast-rune` app and
> the removed web app.

## Search

⌘K (Ctrl+K off the Mac), View → Search… and the magnifier beside Settings in
the Controls dock open a field over the window (`src/palette.rs`). It finds
every menu entry, scene, source, transition, waiting cue, profile, scene
collection, projector, output and setting.

- **Each area lists its own.** An `actions(&App, &mut Vec<Item>)` beside the
  area's buttons names what can be done, over the functions those buttons
  call, so their confirmations and refusals come along. Menu entries come
  from the one table in `src/desktop/menus.rs`, settings from
  `settings::entries`. To make something findable, add an `Item` there, with
  the words people know it by in `also`.
- **An item is one intent, never a toggle.** Mute Mic and Unmute Mic are two
  items. The one that is already so is dimmed, says so ("Muted"), does nothing
  and comes after every row that can be done. When it is what was typed,
  nothing is chosen, so Enter doesn't take the next best. An item runs against
  the state at that moment, looked up by its id.
- **The chosen row is an item, not a place.** It stays chosen when an agent or
  another key changes the list, and when it goes away nothing is chosen.
  With nothing typed nothing is chosen either.
- **With nothing typed**: what was used lately, Cover, scenes, then the rest.
  `running` items (stop, pause, marker) are never among the first five.
- **One press is one action.** Another Return or click within 0.4 s, and a
  held Return, go nowhere: not to what Search was over, nor to what it opened.
- **A bare name never shows or hides anything.** Return takes such a row
  (`by_verb`) by itself only when its verb was typed: "show notes".
- **`careful` items** go on air or end something. One vague word ("stream",
  "start", "rec") never puts them first, and Enter doesn't take one that is
  the only answer; their name, or another name of theirs ("go live"), does.
- **Matching** (`src/palette/find.rs`): word starts, initials ("sr"), the ends
  of compounds ("rate" in Bitrate), other words, then where it lives. Slips
  count only when nothing was typed right. A scene or source whose own name
  starts like that, or has those initials ("brb"), comes first (`about`).
  Of equal answers, what is done during a show (`live`) comes before
  Properties, and those before settings.
- **Speed.** Nothing waits for the engine. While Search is open the docks,
  transport and monitors behind it are drawn again only when they change.

It doesn't open over a sheet, a question or in a projector. In Settings ⌘K
goes to the search there. What was used lately (8 at most) is
`recent_actions` in this computer's `isocast-ui.json`, and goes nowhere else.

## Seeing it

```sh
scripts/snapshot.sh --snapshot out.png [--size WxH] [--scale N] \
  [--state PANEL] [--wait-ms MS]
```

runs `isocast-rune` off screen against a throwaway local engine with
synthetic sources (`scripts/screenshots/offscreen.toml`), then stops the
engine and removes the scratch folder. `ISOCAST_BIN` selects the folder
holding `isocast`, `isocastd` and `isocast-rune` (`target/release` by
default). `isocast-rune` refuses offscreen runs on the default engine and
requires an isolated local `ISOCAST_SOCKET`. `--snapshot` requires
`isocast-rune`'s default `tooling` feature (enabled in dev and
`cargo build --release` builds; `scripts/release.sh` passes
`--no-default-features` and omits it).

Don't use `screencapture` to check the real window: it shows a macOS
privacy prompt on the user's screen.

## Packaging

`scripts/app-dev.sh [--release]` builds `isocast-rune` (the only value
`ISOCAST_APP_TARGET` accepts) as `Isocast.app` (`dev.isocast.app`,
executable `isocast-ui`, distinct from the CLI's `isocast` on a
case-insensitive disk) with `assets/Isocast.icon` compiled by Xcode's
`actool`, signed with `ISOCAST_SIGN_IDENTITY`, else the first Apple
Development identity, else ad hoc. `ISOCAST_APP` says where;
`~/Applications/Isocast.app` by default. The daemon keeps its own signed
bundle (`scripts/sign-dev.sh`).

# The web app (removed)

Since N.3 (2026-10-13) the app is native: a Slint one first, now
`crates/isocast-rune`. The rest of this page is a historical note on the
web app they replaced; `crates/isocast-app` has been removed from the
repository (kept in git history), and its shared `Isocast.icon` and
`LICENSE-lucide` moved to `assets/`.

The web app was a native macOS window whose whole
interface was a web page, a thin client of `isocastd`. It could do nothing
the CLI and MCP couldn't: every change went through the daemon's methods
(`apply`, `switch_scene`, `preview`, `take`, `start`, `stop`, `frame`…).

## Shape

- **Shell** (`src/mac`): an AppKit window with a plain title bar
  ("Isocast — <setup name>", in the interface's colour) over a
  `WKWebView`. Menus, after OBS's where Isocast has the function: the app
  menu (About, Settings… ⌘,, Hide, Quit), File (Show Recordings, Add
  Scene ⇧⌘N, Add Source… ⇧⌘A, Settings), Edit (Undo/Redo, the text
  field's Cut/Copy/Paste, Paste (Duplicate), Transform ▸ with ⌘E ⌘R ⌘F ⌘S
  ⌘D, Order ▸, Filters…, Properties…, Lock Preview, Advanced Audio
  Properties), View (Studio Mode ⇧⌘S, Source Toolbar, Status Bar, Reset
  UI, Full Screen), Docks (Lock Docks, Reset Docks, each dock), Profile
  and Scene Collection (as OBS has them: New…, Duplicate…, Rename…,
  Remove… on the one in use, Import… and Export…, then every profile or
  scene collection in the library, the one in use checked; choosing one
  switches), Tools (Auto-Configuration Wizard…: the first run), Window,
  Help (Keyboard Shortcuts ⌘/: Settings → Hotkeys). Items the interface
  handles reach it as `menu` events by name (`MENU_ACTIONS`); it keeps
  their check marks in step with `menu_state`. Profile and Scene
  Collection change with the library, so the interface fills them
  (`ui/ui/library.js`, `menu_items`), and their entries' `menu` events
  carry the entry's `id`.
- **Files**: `ui/` was built into the binary (`build.rs`) and served at
  `isocast://app/` by a `WKURLSchemeHandler`, so ES modules loaded normally.
  Setting `ISOCAST_UI_DIR` to the removed `ui/` directory served it from
  disk instead, with no rebuild.
- **Calls**: `window.webkit.messageHandlers.isocast.postMessage(json)`
  with `{"method", "params"}` is relayed to the daemon on a worker thread
  (`isocast-client`, pooled connections) and answered through
  `WKScriptMessageHandlerWithReply` as `{"result"}` or
  `{"error": {"code", "message"}}` (code −32099: the daemon can't be
  reached). `{"native": …}` runs a window command: `title`,
  `menu_state`, `menu_items`, `quit`, `window`, `open_file`, `save_file`,
  `reveal`, `open_url`, `read_setup_file`, `library_import_file` (a file
  to import as the `library_import`/`library_import_obs` call that adds
  it), `library_export_file` (`library_get`'s document written as TOML or
  JSON; both with the CLI's code, `isocast_client::library`),
  `connection`, `reconnect`, `ready`, `log`.
- **Events**: one more connection runs `watch`; every event (and the
  shell's own `connection`, `watching`, `menu` and `window` events) reaches
  `window.__isocastEvent`. The app launches the daemon like the CLI does
  and reconnects with back-off.
- **Pictures**: each monitor reads `isocast://app/_frames/<target>?w=<px>&fps=30&id=<n>`
  (`program`, `preview` or a source id) as a stream: the shell opens the
  daemon's `frames` connection and passes its binary records (low-latency
  hardware H.264, see `frames` in `isocast_protocol::api`) to the page as
  they arrive. A worker per monitor (`ui/ui/monitor-worker.js` running
  `monitor-core.js`) reads and decodes them with WebCodecs and writes the
  frames to a `VideoTrackGenerator` whose track a `<video>` over the
  canvas plays: the media player puts frames on screen without the page's
  main thread, which a drag keeps busy (a canvas, even an OffscreenCanvas
  drawn in the worker, only updated as often as the main thread renders).
  Without that, frames are drawn with WebGL (`ui/ui/painter.js`; a 2D
  canvas converted them on the CPU) in the canvas handed to the worker,
  or by the page where a canvas can't move to a worker. Monitors run at
  the canvas's rate (at most 60), as OBS's preview does. A viewer can
  choose 30 fps to save power (Settings → General → Preview Frame Rate, a
  localStorage preference); then, while the user drags, resizes, crops or
  nudges on the canvas editor over a monitor (and 500 ms after), that
  monitor asks for the canvas's rate with `{"native": "frames_rate", "id",
  "fps"}`, which the shell sends down the stream's connection: same
  stream, no new keyframe. Program and preview frames say which setup
  revision they were drawn from (a `revision` record before a frame that
  shows a new one); the monitor tells the canvas editor over it, which
  draws its boxes at that revision's layout (`setupAt` in
  `lib/session.js` keeps recent confirmed setups), so boxes and picture
  move together, as in OBS (on the video route a display frame after the
  frame is handed over, when the player shows it); without a live picture
  the boxes follow the newest setup. A resize asks for the new width; a
  hidden window (covered by another, minimized) lets go, and the picture
  comes back when it shows again. Daemons without `frames` (501), or a stream that can't start
  (no hardware encoder free), fall back to `/_frame/<target>?after=<seq>&w=<px>`:
  JPEG bytes from the `frame` long poll, one request at a time, at most 30
  a second (204 when nothing new came), or PNG snapshots from daemons
  without `frame`. `/_schema.json` is the setup's JSON Schema, from which
  source and filter settings forms are drawn. The native app
  shows pictures without copying instead: `shared_frames`, GPU
  surfaces shared with the daemon (docs/shared-frames.md).

## Interface

Plain ES modules, no build step: Preact 10.29.8 and htm 3.1.1 vendored in
`ui/vendor` (with their licences), Lucide icons and the brand mark in
`ui/ui/icons.js`, and one stylesheet of tokens (`ui/app.css`; the design
language, its tokens and per-component rules are in `docs/design.md`).
Type is the system font, with Instrument Sans (SIL OFL,
the brand's secondary face, also in `ui/vendor`) for brand moments only:
the welcome and first-run titles.

The window is laid out as OBS Studio's default, so someone who knows OBS
finds everything where they expect it (`ui/ui/app.js`):

- **Preview** (`stage.js`): the canvas letterboxed on a dark surround,
  where the scene on air is edited. Studio Mode splits it into Preview
  (edited) and Program, with Transition, quick transitions (Cut, Fade,
  Fade to Black) and the transition's gear in a column between them.
- **Source toolbar** (`source-toolbar.js`): the selected source,
  Properties, Filters, and its type's quick setting.
- **Docks** (`docks.js`), resizable, sizes per viewer (localStorage),
  View → Reset UI and Docks → Reset Docks restore them: Scenes
  (`scenes.js`), Sources (`sources.js`: eye, lock and ISO per row; OBS's
  right-click menu with Order, Transform, Show/Hide Transition, Scale
  Filtering, Blending Mode, Record ISO File, Lock, Filters, Properties),
  Audio Mixer (`mixer.js`: audio-only sources, which play in every
  scene, and the sources with sound the scene on air or in preview shows;
  meters drawn outside Preact, so levels never re-render anything), Scene Transitions (`transitions.js`) and Controls
  (`controls-dock.js`: Start Streaming, Start Recording with marker and
  split while recording, Studio Mode, Settings, Exit).
- **Status bar** (`statusbar.js`): dropped frames, bitrate and health
  while live, LIVE and REC timers (they open the stream's and the
  recording's details), CPU (`status.cpu_percent`) and FPS
  (`status.engine.fps` of the canvas's).
- **Dialogs** (`dialog.js`, one at a time): Properties (`properties.js`:
  a live preview of the source, its settings from the schema, Defaults,
  OK / Cancel that puts it back; settings with known choices are
  dropdowns, `device-fields.js` and `lib/devices.js`: cameras,
  microphones, displays, apps and their windows from `devices`, read
  again when the dialog opens and with ↻; a camera's Resolution and
  Frame rate from the chosen camera's formats, with what Auto picks on
  this canvas and the engine's measured rate under them,
  `received_fps`; a value that isn't there now stays chosen, marked
  "not connected"), Filters (`filters.js`), Edit Transform
  (`transform.js`), Advanced Audio Properties (`audio-props.js`),
  Create/Select Source (`add-source.js`), transition properties, Rename,
  and Settings (`settings.js`: General, Stream, Output, Audio, Video,
  Hotkeys, Advanced over a draft, sent as one patch on Apply or OK).
- The first run (`onboarding.js`, `states.js`) is a dialog over the
  empty window.

- `lib/session.js`: the live setup with optimistic edits. `edit(patch)`
  shows a merge patch at once and sends `apply` patches in order, one at a
  time (a drag's patches with the same key merge, sent at most every
  50 ms); a stale revision is reloaded and the edit retried once; refused
  changes show the daemon's message and revert. ⌘Z/⇧⌘Z undo whole-setup
  states. `lib/patch.js` mirrors the daemon's id-merging patches.
- `lib/transform.js`: Fit, Stretch, Center, Reset and Rotate.
- `ui/canvas.js`: selection, move, resize (Shift keeps the shape),
  Option-drag to crop (in source pixels, from the engine's source sizes),
  snapping to the canvas and other items (⌘ to place freely; Settings →
  General), arrow keys; Edit → Lock Preview stops moves.
