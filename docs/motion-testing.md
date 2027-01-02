# Motion testing

Three checks of the desktop app that need no person watching:

| Question | Where | When |
|---|---|---|
| Does everything fit, and can it be reached? Does what is dragged end where the pointer let go? | `crates/isocast-rune/src/checks/` | in `cargo test`, so in every gate |
| Does a drag end there in a real window, with a real engine? | `scripts/motion.sh --drag` | by hand, after changing how something is dragged |
| Does the window keep up with its display? | `scripts/motion.sh --live` | before every release |

## Layout and dragging (in every gate)

`cargo test -p isocast-rune checks::` runs the app's own window without a screen: Rune's
`Runtime`, the real view and fonts, a clock that only the test moves, and a stand-in engine
(`desk.rs`) that takes edits as the real one does. It reads the element tree (each element's box,
the part of it that shows, whether its words were cut), never pictures.

**Layout** (`checks/layout.rs`): each state is opened once, and its window resized to 960×620,
1280×800, 1920×1080, 3440×640 and 980×2000 with everything still open. The states: nothing set up,
no scenes, no engine, a normal setup, live and recording, Studio Mode, a vertical canvas, forty
scenes, sources and channels with long names, every page of Settings, Properties of nine kinds of
source, the other sheets, a menu and Search. At each size, with every list at its top and at its
end (`checks/look.rs`):

- no text or control has zero size, and text that doesn't fit is shortened on purpose, not cut off;
- none sticks out of the panel, sheet, button or list around it, or out of the window;
- no two overlap, other than layers meant to lie over others (`LAYERS`);
- every control shows, a press in its middle reaches it, and a list scrolls to its last one.

Back at 1280×800 everything has to be where it is in a window opened at that size.

**Dragging** (`checks/drag.rs`): the panel dividers (also in the smallest window), the volume and
balance sliders, an item in the picture and its handles (also in Studio Mode), and rows of scenes
and sources. Pressing moves nothing, the thing stays with the pointer all the way and ends where it
let go, and nothing moves after that. Let go outside the window, it stays where it last was. Escape
puts it back. Resizing the window during a drag leaves nothing held.

A failure is a sentence with the state, the size and the element:

    Studio Mode, 960×620: “26%” (canvas:zoom) and “View” (canvas:view) overlap by 12×14 points
    split-0-1 in a normal setup, 1280×800: 1.6 points from the pointer, 2.6 points into the drag

A new sheet or page of its own goes in the list in `layout.rs`; Settings pages are found by themselves.

## Dragging in a real window

`scripts/motion.sh --drag` (scripts/motion/drag.py) takes about 20 seconds on a Mac with a desktop
session. It drags two dividers, a fader (twice, once until Escape), an item in the picture and a
scene in the app's own window, against a scratch engine, and compares where each ended with Rune's
`--trace` and the engine's setup. It covers what the stand-in can't: the window's own input path and
the real engine's answers. It measures no times, so a busy machine is fine. Input is replayed inside
the app, so neither check covers macOS handing the mouse to the window, nor a person resizing a real
one.

## Live window (before every release)

`scripts/motion.sh --live` (scripts/motion/live.py) answers one question about
the app that ships: does its window keep up with the display while a preview
runs? An offscreen check can't: there, no display decides when a frame may
start. 0.0.11 and 0.0.12 passed every check there was and drew at about 27
frames a second on Ryan's Mac.

It takes about 40 seconds on a Mac with a desktop session (over ssh is fine):

```sh
scripts/motion.sh --live --bin DIR [--out DIR] [--payload rust|blood] [--allow-untimed]
scripts/motion/live.py --selfcheck                 # its arithmetic, on known frames; no window
```

The release binaries run as they are, in a real window, against an engine,
setup and layout in a temporary folder. `--payload` defaults to
`ISOCAST_RELEASE_PAYLOAD` or `scripts/release-payload.sh`, and `live.py`
checks `ui --version` and `cli --help` so a mixed bin directory cannot pick the other payload:
`rust` expects `isocast`, `isocastd` and `isocast-rune` (or a non-Blood
`isocast-ui`); `blood` expects `isocast-ctl` (or `isocast`),
`isocastd-blood` (or `isocastd`) and `isocast-ui-blood` (or a Blood
`isocast-ui`), never `isocast-rune`. Input is replayed inside the app
(`--window-script`), so the pointer never moves and no permission is
needed. `--trace` says when each frame was drawn, which press it acted
on and, where the display reports it, when it was shown. On the Blood app,
`--size`, `--trace` and `--window-script` are opt-in and do no work or
allocation when omitted; the dialog step opens Settings (Blood's New scene
edits inline in the dock footer), and `--trace` also records each new
picture or meter update when it is handed to its native layer (or uploaded
on Linux), so missing pictures and frozen meters count directly. Three
rounds, and each part is judged by its median round, so one stall on a busy
Mac doesn't decide it.

| Part | What happens | Drawn, of the frames due | Late | Press |
|---|---|---|---|---|
| Moving picture, nothing else | a full-canvas test pattern, 3 s | at least 95% | at most 5% | |
| A dialog opening | New Scene, 0.3 s, twice | at least 95% | at most 5% | looks pressed and acts within 2 refreshes |
| A 300 ms wipe | a luma wipe between two moving scenes, twice | at least 95% | at most 5% | acts within 2 refreshes |
| A fast hover | 90 moves at 120 Hz over the docks | at least 95% | at most 5% | |
| Meters, still picture | speech-like sound, 2.5 s | at least 90% | at most 5% | |

A frame is late when it comes more than one refresh after the one before. A
button acts as it comes up, like every button on a Mac, so "acts" is counted
from there. How long a finger stays down is not the app's.

**Why 59 fps.** The canvas runs at 59 on a 60 Hz display, so pictures come at
every moment of a refresh, once a second. At 60 they come at the same moment
for a whole run and at another in the next, and a fault that needs a certain
moment shows in one run and hides in five.

**Why these limits.** Measured on 2026-12-22 on the Mac Studio (60 Hz), with
builds and the soak running beside it (load 9 to 61 on 30 cores):

| | 0.0.12, seven runs | with the fixes, seven runs |
|---|---|---|
| Moving picture: late | 7.8 to 10.5% | 0.0% |
| Moving picture: drawn, of those due | 92 to 94% | 100% |
| Other parts: late | 0 to 4.9% | 0 to 2.9% |
| Acts after the button comes up (four runs each) | 0.6 to 0.9 refreshes | 0.5 to 1.2 |

5% late is above the most a good build showed on that busy machine and below
the least the bad one did. 59 pictures on 60 refreshes make 1.7% late by
themselves when every one is on time. Two refreshes for a press is what it
takes to wait for the next refresh and draw one frame; more is the app
waiting for something.

**What a pass doesn't show.** The Studio's display never says when a frame was
shown, as a headless or virtual one doesn't, and the check says so. The times
are then when the app drew, not when anyone saw it. Nor does its display send its
ticks late, as a busier one may. Before Rune 400f33b a tick with less than a
quarter of a refresh left was dropped, and where every tick came that late the
window showed every second refresh, animations included. With each tick
delivered 12.8 ms late, 0.0.12 draws 30.3 frames a second and this app 59.7. So
run it on a Mac with a real monitor when there is one, best at the scaling
people use.

With previews on layers (`"preview_video_layer": true`, docs/shared-frames.md)
a new picture draws no frame. On Rust, Rune's `--trace` has the window draw one
for each all the same, so there a pass says that the window keeps up, not that
every picture reaches the screen: a build that showed 41 to 50 of 60 passed.
On Blood, previews and meters are traced at each new handoff to the native
layer instead of forcing idle chrome redraws; pinned `pkg/ui` v0.0.28 and
`CALayer` do not report display scanout `present_ms`, so Blood runs pass
`--allow-untimed` and measure draw and layer-handoff times.

Never on a hosted runner: it has a virtual display and shares its GPU, so its
frame times mean nothing. The script refuses to run there; `--selfcheck`
opens no window and runs anywhere.
