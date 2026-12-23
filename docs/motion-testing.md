# Motion testing

Does the app's window keep up with its display? One check answers that, on a
Mac with a desktop session, before every release:

```sh
scripts/motion.sh --live --bin target/release
```

Nothing checks yet that what you drag follows the pointer. The headless and
real-window harness that did (GitHub #24), and the layout audit of every
screen (#107), drove the old Slint app through flags only it had, and went
with it. Their last version is in git history before that removal.

## Live window (before every release)

`scripts/motion.sh --live` (scripts/motion/live.py) answers one question about
the app that ships: does its window keep up with the display while a preview
runs? An offscreen check can't: there, no display decides when a frame may
start. 0.0.11 and 0.0.12 passed every check there was and drew at about 27
frames a second on Ryan's Mac.

It takes about 40 seconds on a Mac with a desktop session (over ssh is fine):

```sh
scripts/motion.sh --live --bin DIR [--out DIR]     # DIR: isocast, isocastd, isocast-rune
scripts/motion/live.py --selfcheck                 # its arithmetic, on known frames; no window
```

The release binaries run as they are, in a real window, against an engine,
setup and layout in a temporary folder. Input is replayed inside the app
(Rune's `--window-script`), so the pointer never moves and no permission is
needed. Rune's `--trace` says when each frame was drawn, which press it acted
on and, where the display reports it, when it was shown. Three rounds, and
each part is judged by its median round, so one stall on a busy Mac doesn't
decide it.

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

Never on a hosted runner: it has a virtual display and shares its GPU, so its
frame times mean nothing. The script refuses to run there; `--selfcheck`
opens no window and runs anywhere.
