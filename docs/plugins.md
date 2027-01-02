# Plugins

A plugin is a folder with an `isocast-plugin.toml` manifest. It says what
the plugin provides and which permissions it needs. Isocast never gives a
plugin more than it asked for and you granted.

```sh
isocast plugin add examples/plugins/deck          # lists what it asks for
isocast plugin add examples/plugins/deck --allow  # grants exactly that, installs it
isocast plugin list                               # state, grant, where its log is
isocast plugin remove deck
```

`--link` runs a plugin from its folder instead of a copy, for developing
it. Installing a newer version upgrades in place (without a new grant when
permissions are equal or narrower, except VST2); the same or an older
version needs `--force`. Only a person on the engine computer can add,
inspect, enable, disable or remove plugins; MCP agents cannot.

There are two tiers today.

## Process plugins (any language)

A process plugin is a program Isocast starts, keeps running and restarts
if it crashes. It talks to the engine with the same JSON-RPC method table
as the CLI, one message per line, on the Unix socket in its
`ISOCAST_SOCKET` environment variable.

```toml
id = "deck"
name = "Deck"
version = "0.1.0"
api = 1
description = "Stream Deck-style buttons for scenes, Record, Marker and Split."
license = "MIT OR Apache-2.0"

[permissions]
methods = ["get", "status", "watch", "switch_scene", "marker", "split", "start", "stop"]

[process]
command = ["python3", "deck.py"]
autostart = true
```

- It may call only the methods in `permissions.methods`; anything else is
  refused. Twenty-four methods can't be granted at all (defined in
  `UNGRANTABLE` in `blood/pkg/isocast/library/plugins.blood`):
  - **Plugins:** `plugin_add`, `plugin_set_enabled` (could install or enable
    plugins with broader grants) and `plugin_remove`.
  - **VST3 plugin windows:** `vst3_open_editor` and `vst3_close_editor`.
  - **obs-websocket:** `websocket_enable` and `websocket_disable`. The
    obs-websocket server acts outside any plugin's grant: it answers a fixed
    list of supported obs-websocket requests and treats clients as network
    callers (local-only machine methods are refused, paths are limited to
    the shared folders in `isocast roots`, and screenshots and frames are
    refused while Cover is on). A plugin still must not turn it on, change
    its address or password, or turn off the server your OBS tools use.
    (Any local program that reaches an obs-websocket server already turned
    on without a password gets that same show-control access; keep a
    password on it.)
  - **Remote control and shared folders:** `remote_enable`, `remote_disable`,
    `remote_pair_begin`, `remote_pair_finish`, `remote_revoke` and
    `folder_roots_set`.
  - **Stream keys:** `stream_key_set` and `stream_key_clear`.
  - **Virtual camera:** `virtual_camera_install` and
    `virtual_camera_remove`.
  - **OS prompts and sharing picker:** `request_permissions`,
    `open_permission_settings` and `screen_pick`.
  - **Engine, diagnostics and calibration:** `shutdown` (unconditional
    stop), `debug_set`, `machine_calibrate` and `machine_cancel`.

  A manifest that asks for any of these is refused, and a grant saved by an
  older version is ignored for them. Even when listed in a grant, the engine
  also refuses four options reserved for a local user at call time: `bug_report` with `submit`,
  `library_import_obs` with `stream_key`, `speed_test` with `allow_live`,
  and `take_export_nle` with `replace`.
- Process plugins run on macOS only today. There Isocast runs them in a
  sandbox: they can write only to their own data folder, have no network
  unless granted, cannot open cameras or microphones, and cannot read
  recordings unless granted (below). Linux and Windows refuse a plugin with
  a `[process]` section; use a plugin without a process on those platforms.
- `permissions.network` and `permissions.files` are supported (except for
  VST2 plugins). File grants are read-only and bound to the canonical path
  resolved at grant time, so access ends if the target moves or passes
  through a symlink. Plugins need `permissions.network` to open HTTP/HTTPS
  browser pages; local plugin browser pages work only on macOS, must live in
  the plugin's own `code` or `data` folder, and have no network access
  without a network grant.
- If it exits five times in five minutes, it is turned off until you enable
  it again (restarts back off up to 60 seconds).

Example: [examples/plugins/deck](../examples/plugins/deck), a page on
`127.0.0.1` with a button per scene plus Record, Marker and Split, in plain
Python with only the standard library.

### Live chat

Ask for `methods = ["chat_read"]` to read viewer names and messages from
every connected channel. With network access a plugin can send chat to
other computers. Treat messages as untrusted text.

Call `chat_read` with `{}`, then pass the reply's `next` as `after` with
`wait_seconds: 30`. Drop older matching messages on a removal. Clear your
view if `missed` is true. Keep chat in memory only, and don't print it: what
a plugin prints is in its log, which bug reports include. See
[Chat](chat.md) for the fields and limits.

### Recordings

A plugin that works with recorded files asks for them:

```toml
[permissions]
methods = ["watch", "list_projects", "rename_project"]
recordings = "write"   # or "read"
```

| Grant | It may |
|---|---|
| none | nothing: the recordings folders are unreadable, wherever they are |
| `read` | read every file in the recordings folders |
| `write` | read, and **create new files** inside a project folder (a transcript, an export) |

`write` never lets it change, rename or delete a file that exists, its own
included: the sandbox (Seatbelt's `file-write-create`) lets a process make
a new plain file or folder and write the file through the handle that made
it, and nothing else. Write a file in one go (or write a new one to replace
it). It can only create inside a project folder (one named `<date> <time>
…` with Isocast's project file in it), never links (symbolic or hard),
manifests (`*.session.json`), `*.partial` files or Isocast's own `.isocast*`
files. No plugin can hard-link a recording, whatever its grant. The
recordings folders are the live setup's `recording.folder` and those
recorded into lately (by the engine or `isocast record`). A sandbox can't
change while its process runs, so when a recording starts in a folder its
sandbox doesn't have yet (or, for `write`, a folder named like a project
but without Isocast's project file has appeared since), Isocast restarts
the plugin's process with the folders as they are then
(`plugin_changed`, `restarted`); it may miss that recording's `started`
and `project_created` events, so read `list_projects` when it starts.
Isocast also looks at the folders every 5 seconds, so one only a
standalone `isocast record` used, or a folder named like a project made
while idle, gets its rules within about 5 seconds.

A plugin can't add a recordings folder, since that would widen its own
sandbox and every other plugin's. A folder it gives must be a recordings
folder already, or a project folder in one: `start`'s `folder`, a
`recording.folder` it sets with `apply`, `start`'s `setup` or
`init_setup`, the recordings folder of a profile it imports with
`library_import` or `library_import_obs`, and the path of a hotkey it
binds or changes (with `hotkeys_set`, `apply`, or in an imported
profile): the folder of `program.screenshot`'s `args.path`. A hotkey fires later,
maybe when you press its keys, as your request rather than the plugin's,
so it is checked when it is saved. Bindings it leaves as they were (yours)
aren't checked. A hotkey a plugin fires with `hotkeys_input` counts as the
plugin's request too. Anything else is refused with
`-32002` (not permitted), and the error lists the folders it may use. The
paths are compared as written, not resolved, so a link the plugin made in
its own folder doesn't count as a recordings folder. `~/Movies/Isocast`
(`~/Videos/Isocast` on Linux and Windows), the default, is always allowed.
The CLI, the app and MCP can still record
anywhere, and a folder they use becomes a recordings folder for the
plugins too. A plugin may still switch to a profile the user made
(`library_switch`), whatever folder that profile records to.

### Projects

Every recording session writes into its own **project folder** in the
recordings folder, `<YYYY-MM-DD HH-MM-SS> Untitled/`: every take's program
and ISO files, their manifests (`….session.json`, listing files relative
to themselves). A hidden
`.isocast-project.json` gives it a stable id (`20261014-153012`); its name
is the folder's name after the date and time. `list_projects` lists them;
`rename_project` (refused while a recording writes into it)
renames the folder to `<date> <time> <name>` in one step (atomic on APFS
and HFS+; on exFAT a check and a rename), so a plugin can name a take once `take_finished`
or `stopped` says it is done. Recordings from before project folders stay
where they are.

### Events

A plugin granted `watch` gets every state change as it happens, with ids
and, where there are files, their paths, so it never has to poll. Ask only
for what you need: `{"method": "watch", "params": {"kinds": ["take_finished",
"project_renamed"]}}` (`isocast watch --kinds/--except` on the CLI). Each
arrives once, as `{"jsonrpc":"2.0","method":"event","params":{"type":…}}`.

| Event (`type`) | When | Fields |
|---|---|---|
| `started` | a recording's first take began, or a split began a new take | `files`, `take`, `manifest`, `folder`, `project`, `cause` (`start`, `split`), `begins_at` (split) |
| `take_finished` | a take's files are finished (stop, split, or failure) | `take`, `manifest`, `files`, `folder`, `project`, `status` (`complete`, `failed`, `interrupted`), `duration_seconds`, `errors` |
| `stopped` | a recording ended, or failed to start | `report` (every take and file), `error`, `project`, `folder` |
| `recording_paused` | a recording paused or resumed | `recording` (`paused`, `elapsed_seconds`, `paused_seconds`), `project` |
| `marker` | a marker was added | `label`, `take`, `time_seconds`, `project` |
| `project_created` | a recording made a new project folder (as its first take began) | `project` (`id`, `name`, `folder`, `created_at`, `takes`, `files`) |
| `project_renamed` | a project was renamed | `project` (after), `old_name`, `old_folder` |
| `scene_changed` | a scene went on air | `scene`, `take`, `time_seconds`, `transition` |
| `preview_changed` / `preview_cleared` | studio mode's preview changed / was cleared | `scene` |
| `stream` | the stream connected, went live, is reconnecting, failed or stopped | `stream` (`state`, counters) |
| `chat_changed` | more chat to read with `chat_read` | `next` only; `watch` grants no chat text |
| `setup_changed` | a setup change was applied | `revision` (`get` reads it) |
| `library_changed` | a scene collection or profile was made, renamed, deleted, imported or switched | `action`, `kind`, `id`, `collection`, `profile` |
| `device_changed` | a camera, microphone, display or audio output appeared or went | `action` (`added`, `removed`), `kind`, `id`, `name` |
| `source_changed` | a live source started opening, runs, or failed | `status` |
| `engine_changed` | the live engine started or stopped | `running` |
| `plugin_changed` | a plugin was added, removed, enabled, disabled, crashed or restarted | `id`, `action`, `state`, `process` |
| `data_changed` | data keys were set or deleted | `revision`, `keys` |
| `hotkey_fired` | a hotkey ran its action | `binding`, `action`, `source`, `phase`, `error` |
| `virtual_camera` | the virtual camera's state changed | `camera` |
| `warning` | something needs attention (dropped frames, a failed save) | `message` |
| `status` | live counters, about once a second while recording | `live` |
| `levels` | audio levels, about 20 times a second | `levels` |

Fields added later are optional: a plugin should ignore fields it doesn't
know.

## WebAssembly audio filters

A WebAssembly plugin adds 48 kHz stereo audio filters that run inside the
engine's built-in WebAssembly interpreter on macOS, Linux and Windows, next
to the built-in ones (interface in [wit/plugin.wit](../wit/plugin.wit)).

```toml
[[audio_filters]]
id = "gain"
component = "gain.wasm"
params.gain_db = { type = "f32", default = 0.0, min = -30.0, max = 30.0, doc = "How much louder, in dB." }
```

Use one in a source's audio filters as `<plugin id>/<filter id>`:

```toml
[[sources]]
id = "music"
kind = "tone"
audio_filters = [{ kind = "gain/gain", gain_db = -6 }]
```

A component gets nothing but the plugin interface: no files, network or
clocks. Up to 16 instances run at once; each is limited to 64 MiB of memory,
5 million fuel and 50 ms per call. A filter that traps or exceeds its limit
passes dry audio for that block; after three failures in 60 seconds it is
turned off until reconfigured or reinstalled. A WebAssembly filter cannot
share a source or sidechain key with a VST3 or VST2 filter and is turned off
with a warning if it does. Native VST3 plugins are hosted separately via
`isocast-vst3` on macOS, Linux and Windows (up to 16 active filters), and
Linux also supports opt-in VST2 stereo effects whose SHA-256 matches both an
explicit grant and `ISOCAST_VST2_SHA256`.

Example: [examples/plugins/gain](../examples/plugins/gain), a gain and a
sidechain ducker in Rust (`build.sh` rebuilds them; the built `.wasm` files
are included).

## Coming

- Shader filters written in WGSL.
- WebAssembly sources (video and audio made by a plugin).
- Plugin node types for scenes.

The full design is in [scenes-as-code.md](scenes-as-code.md), section 7.
