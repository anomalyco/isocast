#!/usr/bin/env python3
"""Does the window keep up with its display while a preview runs? (scripts/motion.sh --live;
docs/motion-testing.md, "Live window".) Run it on a test Mac before a release is tagged.

    scripts/motion/live.py [--bin DIR] [--out DIR] [--rounds N]

Opens the app in a real window for about 40 seconds, with a scratch engine and layout of its own.
Input is replayed inside the app: the real pointer is never moved and no permission is needed.
Each round: a moving picture and nothing else, two dialogs, two 300 ms wipes, a fast hover, and
moving meters beside a still picture. Every frame the app draws is timed (Rune's --trace).

Prints a table and writes OUT/live.json. Exits 0 when every limit holds, 3 when one is broken, 1
when it couldn't be measured.
"""

import argparse
import json
import math
import os
import random
import shutil
import statistics
import struct
import subprocess
import sys
import tempfile
import threading
import wave
from pathlib import Path

HERE = Path(__file__).resolve().parent
sys.path.insert(0, str(HERE))
import engine  # noqa: E402

REPO = HERE.parent.parent
# One less than the display's 60: the pictures come at every moment of a refresh, once a second.
# At 60 they would all come at the same one, a different one in each run, and most hide the fault.
CANVAS_FPS = 59
WIPE = 0.3
# How long the button is held. A click acts as it comes up, as everywhere on a Mac.
HOLD = 0.05
# Each press comes this much further into a refresh than the last.
SPREAD = 0.0053
LEAD = 3.0

# What each part may do, over the median round. `late` is the share of frames that came more than
# one refresh after the one before; `rate` is frames drawn for each one due; `press` is refreshes
# from the button coming up to the frame that acts on it, and `down` from it going down to the
# frame that shows it pressed. Measured on 2026-12-22, see docs/motion-testing.md.
LIMITS = {
    "rest": {"late": 0.05, "rate": 0.95},
    "dialog": {"late": 0.05, "rate": 0.95, "press": 2.0, "down": 2.0},
    "wipe": {"late": 0.05, "rate": 0.95, "press": 2.0},
    "hover": {"late": 0.05, "rate": 0.95},
    "meters": {"late": 0.05, "rate": 0.90},
}
WORDS = {
    "rest": "moving picture, nothing else",
    "dialog": "a dialog opening",
    "wipe": "a 300 ms wipe",
    "hover": "a fast hover",
    "meters": "meters, still picture",
}


def sound(path):
    """Four seconds of bursts that rise and fall like speech."""
    rate, noise = 48000, random.Random(1)
    with wave.open(str(path), "wb") as out:
        out.setnchannels(2)
        out.setsampwidth(2)
        out.setframerate(rate)
        data = bytearray()
        for i in range(rate * 4):
            t = i / rate
            loud = abs(math.sin(math.pi * 2.5 * t)) ** 2 * (0.35 + 0.3 * math.sin(2 * math.pi * 0.75 * t))
            data += struct.pack("<h", int(noise.uniform(-1, 1) * loud * 20000)) * 2
        out.writeframes(bytes(data))


def setup(work):
    def scene(id, name, *items):
        rows = "".join(f'[[scenes.items]]\nid = "{id}-{s}"\nsource = "{s}"\nrect = {{ x = {x}, y = {y}, width = {w}, height = {h} }}\n'
                       for s, x, y, w, h in items)
        return f'[[scenes]]\nid = "{id}"\nname = "{name}"\n{rows}'
    return f"""version = 1
name = "Live window test"
canvas = {{ width = 1920, height = 1080, fps = {CANVAS_FPS} }}
transition = {{ kind = "luma_wipe", duration_ms = {int(WIPE * 1000)} }}
[recording]
folder = "{work}/recordings"
program = {{ encoder = {{ codec = "hevc" }}, audio = ["sound"] }}
[governor]
enabled = false
[[sources]]
id = "one"
name = "Camera"
kind = "test_pattern"
[[sources]]
id = "two"
name = "Guest"
kind = "test_pattern"
[[sources]]
id = "card"
name = "Card"
kind = "color"
color = "#2a4d6e"
[[sources]]
id = "sound"
name = "Sound"
kind = "media"
files = ["{work}/sound.wav"]
loop = true
""" + scene("wide", "Wide", ("one", 0, 0, 1920, 1080)) \
        + scene("close", "Close", ("two", 0, 0, 1920, 1080), ("one", 1392, 704, 480, 270)) \
        + scene("still", "Still", ("card", 0, 0, 1920, 1080), ("sound", 0, 0, 1920, 1080))


def script(rounds):
    """The input to replay, and what to measure: (part, start, seconds, whether a press begins it)."""
    steps, parts, t = [], [], LEAD

    def tap(at, key):
        steps.append({"t": round(at, 4), "type": "tap", "key": key, "hold": HOLD})

    def away(at):
        steps.append({"t": round(at, 4), "type": "move", "x": 640, "y": 6})

    away(0.5)
    for _ in range(rounds):
        parts.append(("rest", t, 3, False))
        t += 3.2
        for _ in range(2):
            t += SPREAD
            parts.append(("dialog", t, 0.3, True))
            tap(t, "scenes:add")
            steps.append({"t": round(t + 0.6, 4), "type": "key", "name": "Escape"})
            t += 1.2
        for name in ("close", "wide"):
            t += SPREAD
            parts.append(("wipe", t, WIPE + 0.1, True))
            tap(t, f"scene:{name}")
            t += 1.1
        parts.append(("hover", t, 0.75, False))
        for i in range(90):
            steps.append({"t": round(t + i / 120, 4), "type": "move", "x": 20 + (i * 41) % 700, "y": 560 + (i * 17) % 150})
        away(t + 0.8)
        t += 1.1
        tap(t, "scene:still")
        away(t + 0.1)
        parts.append(("meters", t + 1, 2.5, False))
        t += 3.6
        tap(t, "scene:wide")
        away(t + 0.1)
        t += 1.2
    steps.append({"t": round(t, 4), "type": "mark", "name": "end"})
    return sorted(steps, key=lambda s: s["t"]), parts


def play(ui, env, work, steps):
    (work / "script.json").write_text(json.dumps(steps))
    trace, log = work / "trace.jsonl", open(work / "app.log", "w")
    app = subprocess.Popen([str(ui), "--size", "1280x800", "--native", "--trace", str(trace),
                            "--window-script", str(work / "script.json")],
                           env=env, stdout=subprocess.PIPE, stderr=log, text=True)
    timer = threading.Timer(steps[-1]["t"] + 30, app.kill)
    timer.start()
    ended = False
    try:
        for line in app.stdout:
            if line.startswith("rune-script-error"):
                raise RuntimeError(line.strip())
            if line.startswith("rune-mark end"):
                ended = True
                break
    finally:
        timer.cancel()
        app.terminate()
        try:
            app.wait(10)
        except subprocess.TimeoutExpired:
            app.kill()
            app.wait()
    if not ended:
        raise RuntimeError("the app closed early:\n" + (work / "app.log").read_text()[-1500:])
    rows = []
    for line in trace.read_text().splitlines():
        try:
            rows.append(json.loads(line))
        except ValueError:
            break  # cut off as the app closed
    return rows


def measure(rows, parts):
    """Numbers for each part of each round, in refreshes and shares, and what the times are of."""
    header = next((r for r in rows if r.get("type") == "header"), {})
    refresh = 1000 / float(header.get("hz") or 60)
    frames = [r for r in rows if "t" in r]
    if len(frames) < 100:
        raise RuntimeError(f"only {len(frames)} frames were drawn")
    # A display that shows frames says when. One that doesn't (a headless or virtual one) leaves
    # only when the app drew them, which says nothing of what reached the glass.
    shown = sum(1 for r in frames if r.get("present_ms")) > len(frames) * 0.8
    at = (lambda r: r.get("present_ms") or r["t"]) if shown else (lambda r: r["t"])
    out = {}
    for part, a, length, press in parts:
        # The script's clock and the trace's both start as the first frame is drawn.
        a, length = a * 1000, length * 1000
        inside = [r for r in frames if a <= r["t"] <= a + length]
        times = [at(r) for r in inside]
        gaps = [y - x for x, y in zip(times, times[1:])] or [length]
        # Pictures come at the canvas's rate, so on a faster display not every refresh has one.
        pictures = part in ("rest", "wipe")
        step = refresh * (math.ceil(1000 / 60 / refresh - 0.01) if pictures else 1)
        due = length * min(CANVAS_FPS / 1000, 1 / refresh) if pictures else length / refresh
        found = {
            "rate": min(1.0, len(times) / due),
            "late": sum(g > step + refresh / 2 for g in gaps) / len(gaps),
            "longest_ms": max(gaps),
        }
        if press:
            acts = next((r for r in inside if any("press" in str(e) for e in r.get("ev", []))), None)
            found["press"] = (acts["t"] - a) / refresh - HOLD * 1000 / refresh if acts else math.inf
            look = next((r for r in inside if any("press" in str(k) for k in r.get("tk", []))), None)
            found["down"] = (look["t"] - a) / refresh if look else math.inf
        out.setdefault(part, []).append(found)
    return out, shown, refresh


def judge(found):
    lines, broken = [], []
    for part, limits in LIMITS.items():
        rounds = found.get(part, [])
        if not rounds:
            broken.append(f"{WORDS[part]}: never measured")
            continue
        median = {k: statistics.median(r[k] for r in rounds) for k in rounds[0]}
        bad = []
        if median["late"] > limits["late"]:
            bad.append(f"{median['late']:.0%} of frames late, limit {limits['late']:.0%}")
        if median["rate"] < limits["rate"]:
            bad.append(f"{median['rate']:.0%} of the frames due, limit {limits['rate']:.0%}")
        if "press" in limits and median["press"] > limits["press"]:
            bad.append(f"acted {median['press']:.1f} refreshes after the button came up, limit {limits['press']:.0f}")
        if "down" in limits and median["down"] > limits["down"]:
            bad.append(f"looked pressed after {median['down']:.1f} refreshes, limit {limits['down']:.0f}")
        press, down = (f"{median[k]:.1f}" if k in limits else "-" for k in ("press", "down"))
        lines.append(f"{'FAIL' if bad else 'pass'}  {WORDS[part]:<30}{median['rate']:>7.0%}{median['late']:>8.1%}{median['longest_ms']:>9.0f}{down:>8}{press:>8}")
        broken += [f"{WORDS[part]}: {b}" for b in bad]
    return lines, broken


def selfcheck():
    """Known frames: one each refresh passes, one every second refresh fails, a slow answer fails, and
    so on a 120 Hz display, where a picture every second refresh is all there are."""
    steps, parts = script(3)

    def broken(step, wait, hz=60, pictures=None):
        presses = [(p[1] + HOLD) * 1000 + wait for p in parts if p[3]]
        still = [(p[1] * 1000, (p[1] + p[2]) * 1000) for p in parts if p[0] in ("rest", "wipe")]
        rows, t = [{"type": "header", "hz": hz}], 0.0
        while t < steps[-1]["t"] * 1000:
            row = {"t": t, "present_ms": None, "tk": [[1, "press", 1]]}
            if presses and t >= presses[0]:
                row["ev"] = ["press x"]
                presses.pop(0)
            rows.append(row)
            t += pictures if pictures and any(a <= t < b for a, b in still) else step
        return judge(measure(rows, parts)[0])[1]

    good, half, slow = broken(1000 / 60, 0), broken(1000 / 30, 0), broken(1000 / 60, 120)
    fast, fast_half = broken(1000 / 120, 0, 120, 1000 / 60), broken(1000 / 60, 0, 120, 1000 / 30)
    ok = (not good and len(half) == 10 and len(slow) == 2 and all("acted" in s for s in slow)
          and not fast and len(fast_half) >= 10)
    print("selfcheck", "passed" if ok else f"FAILED: {good} {half} {slow} {fast} {fast_half}")
    return 0 if ok else 1


def main():
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("--bin", type=Path, default=REPO / "target/release")
    ap.add_argument("--out", type=Path)
    ap.add_argument("--rounds", type=int, default=3)
    ap.add_argument("--selfcheck", action="store_true", help="check the arithmetic on known frames (no window)")
    args = ap.parse_args()
    if args.selfcheck:
        sys.exit(selfcheck())
    if os.environ.get("GITHUB_ACTIONS"):
        sys.exit("live.py: a hosted runner has no real display and shares its GPU, so its frame times mean nothing. Run this on a test Mac.")
    cli = args.bin / "isocast"
    ui = next((args.bin / n for n in ("isocast-rune", "isocast-ui") if (args.bin / n).exists()), None)
    if not ui or not cli.exists() or not (args.bin / "isocastd").exists():
        sys.exit(f"live.py: {args.bin} needs isocast, isocastd and isocast-rune")
    work = Path(tempfile.mkdtemp(prefix="isocast-motion-live."))
    env = engine.engine_env(work, "live")
    env.update(ISOCAST_ENGINE="local", ISOCAST_DEV_APP=str(work / "none.app"), ISOCAST_PLUGINS=str(work / "plugins"),
               ISOCAST_UI_PREFS=str(work / "layout.json"), RUNE_PREFS_DIR=str(work / "prefs"))
    try:
        sound(work / "sound.wav")
        (work / "setup.toml").write_text(setup(work))
        engine.apply(cli, env, work / "setup.toml")
        engine.run([cli, "engine", "start"], env)
        engine.run([cli, "scene", "wide", "--cut"], env)
        steps, parts = script(args.rounds)
        load = os.getloadavg()[0]
        try:
            rows = play(ui, env, work, steps)
            found, shown, refresh = measure(rows, parts)
        except RuntimeError as why:
            print(f"live.py: not measured: {why}", file=sys.stderr)
            sys.exit(1)
        lines, broken = judge(found)
        version = engine.run([cli, "--version"], env).stdout.strip()
        print(f"{version}, {1000 / refresh:.0f} Hz, {args.rounds} rounds, load {load:.1f} on {os.cpu_count()} cores")
        print(f"      {'median round':<30}{'drawn':>7}{'late':>8}{'longest':>9}{'looks':>8}{'acts':>8}")
        print(f"      {'':<30}{'of due':>7}{'':>8}{'ms':>9}{'pressed':>8}{'':>8}")
        print("\n".join(lines))
        if not shown:
            print("note: this display never says when a frame was shown (headless or virtual), so these are the "
                  "times the app drew. A pass here doesn't show what a real screen does: also run it on one.")
        for b in broken:
            print("broken:", b)
        if args.out:
            out = engine.own_dir(args.out.resolve())
            engine.write(out / "live.json", json.dumps({"version": version, "refresh_ms": refresh, "shown": shown, "load": load,
                                                        "limits": LIMITS, "rounds": found, "broken": broken}, indent=1))
            engine.write(out / "trace.jsonl", "".join(json.dumps(r) + "\n" for r in rows))
        sys.exit(3 if broken else 0)
    finally:
        engine.shutdown(env)
        shutil.rmtree(work, ignore_errors=True)


if __name__ == "__main__":
    main()