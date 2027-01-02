# Scenes as code

A scene is plain data in the setup. You can write it by hand, have an agent
patch it, or build it in the app; all three produce the same document.
This page covers what works today: layout, live data and keyframe
animations. Every field is in the [setup reference](setup-reference.md).

The longer design, including what is not built yet (TSX authoring, external
APIs, plugin nodes), is in [scenes-as-code.md](scenes-as-code.md). Custom
WGSL `shader` filters and transitions are not supported by the Blood engine;
finite `enter`/`exit` item animations are supported (up to 10 s total).

## Items

A scene is a list of items, drawn back to front. An item shows one of:

- a video `source`, by id;
- another `scene`, by id (a nested scene);
- `content`: text or an image the engine draws from settings, without a
  source (no ISO file, opens nothing);
- nothing: a box that is just its `style` (a background, border, radius,
  shadow).

Any item can hold `children`, which move, scale, rotate and fade with it.

`style.transform` moves, scales, turns and flips an item about its centre,
after layout. A flip mirrors everything the item draws (its picture,
children, border and shadow), so a camera that comes in mirrored is fixed
with `transform = { flip_horizontal = true }`. ISO files keep the source
as captured.

## Layout

Place an item with `rect` (canvas pixels), or with `layout`: CSS flexbox,
grid, block and absolute positioning, in snake case. Lengths are pixels or
percentages. Layout runs when something changes, never per frame.

```toml
[[scenes]]
id = "talk"
name = "Talk"
layout = { display = "flex", padding = 48, gap = 48 }

[[scenes.items]]
source = "screen"
layout = { flex_grow = 3, flex_basis = 0 }
fit = "contain"

[[scenes.items]]
source = "camera"
layout = { flex_grow = 1, flex_basis = 0, aspect_ratio = 0.5625 }
fit = "cover"
style = { radius = 24 }
```

`isocast get --resolved` prints where layout put every item.

## Live data

The engine keeps a data store: values by dotted key, like `score.home`.
Text shows a key with `data = "key"` and changes as soon as the value does.
Setting data never changes the setup.

```toml
[[scenes.items]]
id = "score"
rect = { x = 64, y = 64, width = 400, height = 80 }
content = { kind = "text", data = "score.home", size = 64 }
```

```sh
isocast data set score.home 3
isocast data set score.home 4 --persist   # keep it with the scene collection
isocast data get                          # every key
```

Agents, plugins and scripts call `data_get` and `data_set` (via MCP `call`
or `run`). Watchers get a `data_changed` event.

## Keyframes

Define keyframe sets once, at the top level, then play them on items. This
is CSS's `@keyframes` and `animation`: stops at 0 to 1, easing, iterations,
direction and fill.

```toml
[[keyframes]]
id = "slide-in"
frames = [
  { at = 0, translate = ["-120%", 0], opacity = 0 },
  { at = 1, translate = [0, 0], opacity = 1 },
]

[[scenes.items]]
id = "lower-third"
rect = { x = 64, y = 900, width = 900, height = 120 }
style = { background = "#000000cc", radius = 16 }
animations = [{ keyframes = "slide-in", duration_ms = 400, easing = "ease_out" }]
```

Animatable properties: `translate`, `scale`, `rotate`, `opacity`,
`background`, `border_color`, `border_width`, `radius`, `crop` and
`shadow`.

An animation runs on a clock, set by `start`:

- `on_air` (the default): from when the item's scene comes on air (or into
  studio mode's preview), again each time;
- `shown`: from when the item appears or is made visible;
- `clock`: on the engine's clock, which never restarts, so loops stay in
  step across scene switches and recordings.

Easing is a name (`linear`, `ease_in`, `ease_out`, `ease_in_out`), a
`cubic_bezier`, or `steps`. Animations are evaluated once per canvas
tick, for animated properties only.

## Masks

Three filter kinds mask a source's picture (#115): `shape_mask`
(rectangle with a radius per corner, circle, ellipse, polygon, star,
heart), `gradient_mask` (linear or radial, with stops) and `source_mask`
(another source's or scene's live picture, by its luminance, alpha or one
channel, in step with the program). Positions and sizes are fractions of
the picture, radii and feathers its pixels. Stack them; `combine` says
how each joins those before it. Their numbers animate with stops of
their own:

```toml
[[sources]]
id = "camera"
kind = "camera"
filters = [
  { id = "round", kind = "shape_mask", shape = "circle", width = 0.6, height = 0.9, feather = 4 },
  { id = "wipe", kind = "source_mask", mask_source = "wipe-video", channel = "luminance",
    animations = [{ duration_ms = 2000, iterations = "infinite", frames = [{ at = 1, scale = 1.2 }] }] },
]
```

A source mask's source runs while what it masks does.

To place a shape mask by hand, double-click its source on the picture. Edit
Mask in the source's menu or Search does the same, and so does Edit on
Picture in Filters. For a source in a group, choose it in Sources first. The
mask's box then has the handles its item had, with the same keys and
snapping, and one more past its top that turns it (Shift: in steps of 15°).
Arrow keys move it. Escape or a click beside the mask gives the item its
handles back.

The mask is the source's, so it changes wherever the source is shown. Its
box shows its own numbers, not its animations. It can't be placed on the
picture where an item is placed by `layout`, or while a filter after the
mask scrolls or undistorts the picture: its numbers are in Filters.

## Zoom to the mouse

One press enlarges a screen source around the mouse and follows it; the next
puts it back (macOS). Select the source and press the magnifier beside its
Properties, use its menu or Search, bind `source.zoom_to_mouse`
([hotkeys.md](hotkeys.md)), or:

```sh
isocast zoom screen        # in, or out again
isocast zoom screen off
```

MCP has `zoom_to_mouse`, the API `mouse_zoom`; `status.zoomed` lists what is
zoomed. The source's Properties, or the setup, say how:

```toml
[[sources]]
id = "screen"
kind = "display"
mouse_zoom = { amount = 2.0, follow = true, clicks = false }
```

`amount` is 1.1 to 10. `clicks` draws a ring on each press while zoomed.
Reading the mouse and its presses needs no permission.

Every scene, canvas, stream, preview and projector that shows the source
zooms. Its own ISO file, and a projector of the source by itself, stay
whole. Like Cover, being zoomed is the engine's state, not the setup's:
it makes no revision, and it is off when the engine starts.

How it moves:

- In and out on a critically damped spring: 0.4 s, never past its end. A
  press midway turns round from where the picture is.
- Nothing moves while the pointer stays in the middle half of the picture.
  Past that the picture follows on a softer spring, only as far as brings
  the pointer back to the edge of that middle, so a resting hand never
  shakes it.
- The picture stays inside what the item's crop leaves of the screen. A
  source's own filters come first: a mask grows with the picture it is on,
  its handles with it, and what it hides stays hidden. An item's corners, border and place on
  the canvas don't change.
- An item that fills its box, such as a screen on a tall canvas, can look
  anywhere on the screen once zoomed, not only at the part it shows at rest.
- Something laid over part of a screen, or a mask on a scene, stays put while
  the screen under it is zoomed, so what it covered can move out from under
  it: to keep something out of sight, use
  [Hide apps](streaming.md#hide-apps-from-a-screen), a crop or a mask on the
  source itself.

What happens when things change while it is zoomed:

| | |
|---|---|
| The pointer goes to another display | The picture holds still. Zoomed while it is away: where the pointer last was, or the middle |
| The display is unplugged | As without zoom: its last picture holds for a few seconds, then the source is blank. It is zoomed again when the display is back |
| The display's resolution changes | The pointer is placed by its share of the display, so it stays right |
| The source is hidden, or its scene leaves the air | Still on. Shown again after half a second or more, it is zoomed at the pointer at once, with no pan |
| The scene switches | Still on. A scene showing the same part of the screen carries on from the same place |
| Cover | Still on under it, and at the pointer once uncovered |
| Its settings change | It eases to them |

A take keeps enough to change the zoom afterwards: its manifest has
`zooms` (each span's source, times, amount and whether it followed), and
`pointer` names a file beside it, `<name>.pointer.jsonl`, with the pointer's
path as fractions of the screen. That file is only added to, a line every
half second, so a crash loses no more than that. The path is kept from the
take's start for a source with `mouse_zoom` set, and otherwise from its
first zoom in that take, or not at all.

Where the mouse went and what it clicked while Cover was on is left out:
viewers saw none of it, and the zoom starts again at the pointer when Cover
ends. Over a [hidden app](streaming.md#hide-apps-from-a-screen) the path goes
on. It names no app, and the zoom follows the pointer there in the recorded
picture too.

Windows (a `window` source) can't zoom to the mouse, because a window moves
under the pointer. Engines on Windows and Linux refuse, saying so; a Linux
desktop doesn't tell apps where the pointer is.

## Changing scenes from code

Read the setup and its revision, plan a change, then apply it at that
revision. Lists of sources, scenes and items merge by id, so a patch names
only what changes:

```sh
isocast get --json                        # the setup and its revision
isocast plan --patch '{"scenes":[{"id":"talk","items":[{"id":"score","visible":false}]}]}'
isocast apply --revision 12 --patch '...'
```

Over MCP, use `overview` (or `call` with `get` and `plan`) and `apply`.

## Limits

- Setups are capped at 4 MiB, 1,024 visible layers per scene (counting
  nested scenes, masks and overlays) and 8 levels of scene nesting; circular
  or deeper scenes are refused.
- Image, slideshow, text, filter (mask and LUT) and transition file paths
  are used verbatim without trimming leading or trailing spaces.
- Still images are refused as `media` sources; use `image` or `slideshow`.
- Cover scenes refuse active temporal playback (`delay_ms` above 0,
  `freeze = true`, or `speed` other than 1.0 on a source with
  `history_frames` above 0).
