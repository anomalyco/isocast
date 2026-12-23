#!/usr/bin/env python3
"""Does what is dragged end where the pointer let go, in a real window with a real engine?
(scripts/motion.sh --drag; docs/motion-testing.md, "Dragging".)

    scripts/motion/drag.py [--bin DIR] [--out DIR]

Opens the app for about 15 seconds with a scratch engine and layout of its own. Input is replayed
inside the app: the real pointer is never moved. A divider, a fader, an item in the picture and a
scene are dragged; one divider is let go outside the window, and Escape ends one drag. Where things
were comes from Rune's --trace, what the engine was told from its setup. Nothing is timed, so a
busy machine changes nothing.

Exits 0 when everything ended where it should, 3 when something didn't, 1 when it couldn't be
measured.
"""

import argparse
import json
import shutil
import sys
import tempfile
from pathlib import Path

HERE = Path(__file__).resolve().parent
sys.path.insert(0, str(HERE))
import engine  # noqa: E402
import live  # noqa: E402

SIZE = "in a normal setup, 1280×800"
LEAD = 4.0
KNOB = 6  # the fader's radius
GAIN = -30.0
BOX = (720, 405, 480, 270)  # in the middle of the canvas, where a drag of the picture takes hold


def setup(work):
    def scene(id, *items):
        rows = "".join(f'[[scenes.items]]\nsource = "{s}"\nrect = {{ x = {x}, y = {y}, width = {w}, height = {h} }}\n'
                       for s, x, y, w, h in items)
        return f'[[scenes]]\nid = "{id}"\nname = "{id.title()}"\n{rows}'
    return f"""version = 1
name = "Drag test"
canvas = {{ width = 1920, height = 1080, fps = 30 }}
[recording]
folder = "{work}/recordings"
program = {{ encoder = {{ codec = "hevc" }}, audio = ["mic"] }}
[[sources]]
id = "card"
name = "Card"
kind = "color"
color = "#2a4d6e"
[[sources]]
id = "box"
name = "Box"
kind = "color"
color = "#c04080"
[[sources]]
id = "mic"
name = "Mic"
kind = "tone"
audio = {{ gain_db = {GAIN} }}
""" + scene("one", ("card", 0, 0, 1920, 1080), ("box", *BOX)) + scene("two") + scene("three")


def script():
    """The input to replay, and when each drag began and was over."""
    steps, times, t = [], {}, LEAD

    def drag(name, key, dx, dy, escape=False):
        nonlocal t
        steps.append({"t": t, "type": "drag", "key": key, "dx": dx, "dy": dy, "dur": 0.5})
        if escape:
            steps.append({"t": round(t + 0.3, 3), "type": "key", "name": "Escape", "code": "Escape"})
        # With nothing held, moving on moves nothing.
        for n in range(5):
            steps.append({"t": round(t + 0.9 + n * 0.02, 3), "type": "move", "x": 200 + 100 * n, "y": 300 + 60 * n})
        times[name] = (t, t + 0.7, t + 1.5)
        t = round(t + 1.6, 3)

    drag("divider", "split-0-1", 30, 0)
    drag("outside", "split-3-4", 3000, 200)
    drag("fader", "mixer:gain_db:mic", 25, 0)
    drag("escape", "mixer:gain_db:mic", -40, 0, escape=True)
    drag("item", "canvas:surface", -90, -40)
    drag("scene", "scene:one", 0, 66)
    steps.append({"t": round(t + 1, 3), "type": "mark", "name": "end"})
    return steps, times


class Trace:
    """Where each keyed element was in each frame."""

    def __init__(self, rows):
        self.frames, names, rects = [], {}, {}
        for row in rows:
            if "t" not in row:
                continue
            for meta in row.get("m", []):
                names[meta["id"]] = meta["nm"]
            for gone in row.get("g", []):
                rects.pop(gone, None)
            for id, x, y, w, h, *_ in row.get("e", []):
                rects[id] = (x, y, w, h)
            self.frames.append((row["t"] / 1000, bool(row.get("k")), {names[id]: r for id, r in rects.items()}))

    def at(self, t, key):
        """KEY's box in the last frame drawn by T."""
        frames = [f for f in self.frames if f[0] <= t] or self.frames[:1]
        found = [r for name, r in frames[-1][2].items() if name.split("/")[-len(key.split("/")):] == key.split("/")]
        if not found:
            raise RuntimeError(f"no {key} in the window {t:.1f} s in")
        return found[0]

    def held(self, t, until):
        return any(held for at, held, _ in self.frames if t <= at <= until)


def problems(trace, times, after):
    """Everything that didn't end where it should, a sentence each."""
    out = []

    def close(what, is_, should, slack, unit):
        if abs(is_ - should) > slack:
            out.append(f"{what} {SIZE}: ends at {is_:.1f} {unit}, not {should:.1f}")

    def middle(t, key):
        x, _, w, _ = trace.at(t, key)
        return x + w / 2

    for name, (start, let_go, over) in times.items():
        if not trace.held(start, let_go):
            raise RuntimeError(f"the press for “{name}” never reached the window")
        if trace.held(let_go, over):
            out.append(f"“{name}” {SIZE}: the window still holds the pointer after it was let go")

    start, let_go, over = times["divider"]
    close("split-0-1", middle(let_go, "split-0-1"), middle(start, "split-0-1") + 30, 1.5, "points")
    close("split-0-1, with nothing held,", middle(over, "split-0-1"), middle(let_go, "split-0-1"), 0.5, "points")
    start, let_go, over = times["outside"]
    if middle(let_go, "split-3-4") <= middle(start, "split-3-4"):
        out.append(f"split-3-4 {SIZE}: doesn’t follow the pointer out of the window")
    close("split-3-4, let go outside the window,", middle(over, "split-3-4"), middle(let_go, "split-3-4"), 0.5, "points")

    width = trace.at(times["fader"][1], "mixer:gain_db:mic")[2] - 2 * KNOB
    gain = next(s for s in after["sources"] if s["id"] == "mic")["audio"]["gain_db"]
    # Pressed in the middle of its track, the knob goes there first.
    close("mixer:gain_db:mic, dragged and then dragged again until Escape,", gain, -60 + 60 * (0.5 + 25 / width), 60 / width * 1.5, "dB")

    zoom = trace.at(times["item"][1], "canvas:program/view/picture")[2] / 1920
    scene = next(s for s in after["scenes"] if s["id"] == "one")
    rect = next(i for i in scene["items"] if i.get("source") == "box")["rect"]
    close("The box in the picture", rect["x"], BOX[0] - 90 / zoom, 1.5 / zoom, "canvas pixels across")
    close("The box in the picture", rect["y"], BOX[1] - 40 / zoom, 1.5 / zoom, "canvas pixels down")

    order = [s["id"] for s in after["scenes"]]
    if order != ["two", "three", "one"]:
        out.append(f"scene:one {SIZE}: let go under “three”, the scenes are {order}")
    return out


def main():
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("--bin", type=Path, default=live.REPO / "target/release")
    ap.add_argument("--out", type=Path, help="keep the trace here")
    args = ap.parse_args()
    cli = args.bin / "isocast"
    ui = next((args.bin / n for n in ("isocast-rune", "isocast-ui") if (args.bin / n).exists()), None)
    if not ui or not cli.exists() or not (args.bin / "isocastd").exists():
        sys.exit(f"drag.py: {args.bin} needs isocast, isocastd and isocast-rune")
    work = Path(tempfile.mkdtemp(prefix="isocast-motion-drag."))
    env = engine.engine_env(work, "drag")
    env.update(ISOCAST_ENGINE="local", ISOCAST_DEV_APP=str(work / "none.app"), ISOCAST_PLUGINS=str(work / "plugins"),
               ISOCAST_UI_PREFS=str(work / "layout.json"), RUNE_PREFS_DIR=str(work / "prefs"))
    try:
        (work / "setup.toml").write_text(setup(work))
        engine.apply(cli, env, work / "setup.toml")
        engine.run([cli, "engine", "start"], env)
        engine.run([cli, "scene", "one", "--cut"], env)
        steps, times = script()
        try:
            rows = live.play(ui, env, work, steps)
            if args.out:
                engine.write(engine.own_dir(args.out.resolve()) / "drag.jsonl", "".join(json.dumps(r) + "\n" for r in rows))
            after = json.loads(engine.run([cli, "get", "--json"], env).stdout)
            found = problems(Trace(rows), times, after.get("setup", after))
        except RuntimeError as why:
            print(f"drag.py: not measured: {why}", file=sys.stderr)
            sys.exit(1)
        for problem in found:
            print("broken:", problem)
        if not found:
            print(f"{len(times)} drags {SIZE}: everything ended where it was let go")
        sys.exit(3 if found else 0)
    finally:
        engine.shutdown(env)
        shutil.rmtree(work, ignore_errors=True)


if __name__ == "__main__":
    main()
