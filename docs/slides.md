# Slides and projection

Each scene collection can store and run a live **service**: an ordered list of
songs, scripture and announcements. The engine keeps the service and current
slide across restarts, backs up the previous service before replacing or
unloading it, and publishes the live text into standard data-bound text
sources.

For a ready-made setup, apply the `church-venue` template in the app or with
`isocast template apply church-venue` (creates a new scene collection).

## Building and running a service

In the app, open the **Slides** dock and click **Open Slides** (or open
**View › Search…** and choose **Slides operator**) to create a service, import
ChordPro or
plain-text songs, paste a song into the editor, reorder items while staying
live, transpose chords, clear text, or black out.

From the CLI (or MCP `call`), the engine exposes `slides_*` methods:

```sh
isocast call slides_load '{"new":true,"name":"Sunday"}'
isocast call slides_import '{"path":"/path/to/song.cho"}'
isocast call slides_get '{}'
isocast call slides_next '{}'
isocast call slides_prev '{}'
isocast call slides_go '{"item":0,"slide":2}'
isocast call slides_stage '{"chords":true,"transpose_by":2,"message":"5 min left"}'
isocast call slides_clear '{"all":true}'
isocast call slides_blackout '{"on":true}'
isocast call slides_save '{"path":"/path/to/sunday.json"}'
```

Other methods are `slides_edit` (edit or reorder items), `slides_layer` (set
the audience visibility layer), `slides_add_text` (insert data-bound text
sources into a scene for a `role`), and `slides_open_outputs` (open or close
configured projector outputs). Watchers receive `slides_changed` summary
events without slide text or file paths.

Presenters can also step with hotkeys, OSC or MIDI; OSC and MIDI next/previous
commands step the active service when one is loaded, and fall back to
`slides.index` otherwise.

## Data keys for text sources

Use **Add to scene** (`slides_add_text`) or bind any `text` source or inline
text item's `data` field to one of these keys:

| Key | Contents |
|---|---|
| `slides.audience` | Current audience slide text |
| `slides.audience.footer` | Copyright or footer line |
| `slides.lower_third` | Current lower-third page |
| `slides.stage` | Combined stage view (chords above lyrics) |
| `slides.stage.current` | Current slide for the stage display |
| `slides.stage.next` | Next slide preview |
| `slides.stage.notes` | Presenter notes |
| `slides.stage.message` | Live stage message |
| `slides.layer` | Active audience layer name |

## Projectors and display outputs

Projector windows run on macOS, Linux (Wayland with X11 fallback) and Windows
(D3D11). Open any program, preview, scene, source or multiview window with
`isocast projector open|close|list`, or declare up to 16 `display_outputs` in
the setup (with `canvas_id`, `display_id`, `scene`, `fit`, `confidence`,
`keep_running_when_hidden`) and open or close them together:

```sh
isocast call slides_open_outputs '{}'
isocast call slides_open_outputs '{"close":true}'
```

A local blackout (`slides_blackout`) blacks out public outputs while leaving
the stage (confidence) output visible. Open projectors and remembered
placements are saved in `projectors.json`; up to 16 fullscreen projectors can
wait for a disconnected display and reopen when it returns.

## Permissions and limits

- Only a person on the engine computer can read or write slide files
  (`slides_load` with `path`, `slides_import` with `path`, `slides_save`),
  edit `display_outputs`, or call `slides_open_outputs`.
- Paired remote `operator` clients can present; `admin` clients can also edit.
  Plugins cannot control slides.
- Limits: up to 128 items, 512 slides per item, 64 KiB per imported text,
  4,096 total slides, and 2 MiB per service file.
- Projector windows are opaque (no alpha keying). The in-app slide editor does
  not yet select, copy or delete across lines.
