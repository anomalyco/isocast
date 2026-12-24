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
# `longest_ms` (~5 refreshes at 60 Hz) catches single multi-frame stalls (including
# at a window's start or end) that `late` and `rate` would average out.
LIMITS = {
    "rest": {"late": 0.05, "rate": 0.95, "longest_ms": 80.0},
    "dialog": {"late": 0.05, "rate": 0.95, "longest_ms": 80.0, "press": 2.0, "down": 2.0},
    "wipe": {"late": 0.05, "rate": 0.95, "longest_ms": 80.0, "press": 2.0},
    "hover": {"late": 0.05, "rate": 0.95, "longest_ms": 80.0},
    "meters": {"late": 0.05, "rate": 0.90, "longest_ms": 80.0},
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
        log.close()
    if not ended:
        raise RuntimeError("the app closed early:\n" + (work / "app.log").read_text()[-1500:])
    rows = []
    for line in trace.read_text().splitlines():
        try:
            rows.append(json.loads(line))
        except ValueError:
            break  # cut off as the app closed
    return rows


def _is_numeric(value):
    return isinstance(value, (int, float)) and not isinstance(value, bool) and math.isfinite(value)


def measure(rows, parts, allow_untimed=False):
    """Numbers for each part of each round, in refreshes and shares, and what the times are of."""
    header = next((r for r in rows if r.get("type") == "header"), {})
    refresh = 1000 / float(header.get("hz") or 60)
    frames = [r for r in rows if "t" in r]
    if len(frames) < 100:
        raise RuntimeError(f"only {len(frames)} frames were drawn")
    # Rune writes numeric present_ms (including 0.0) when a drawable reached the glass,
    # null when Metal skipped it, and omits it when untimed. Never fall back to draw
    # times once any frame is numeric, so skipped frames can't hide as headless.
    numeric = [float(r["present_ms"]) for r in frames if _is_numeric(r.get("present_ms"))]
    if numeric:
        shown = True
        all_times = sorted(numeric)
    elif allow_untimed:
        shown = False
        all_times = [float(r["t"]) for r in frames]
    else:
        raise RuntimeError("no frame reported a numeric present_ms (headless or virtual display); "
                           "pass --allow-untimed to measure draw times only")
    out = {}
    for part, a, length, press in parts:
        # The script's clock and the trace's (both t and present_ms) start at frame 0.
        a, length = a * 1000, length * 1000
        b = a + length
        inside = [r for r in frames if a <= r["t"] <= b]
        times = [p for p in all_times if a <= p <= b]
        skipped = sum(1 for r in inside if "present_ms" in r and r["present_ms"] is None) if shown else 0
        # Pictures come at the canvas's rate, so on a faster display not every refresh has one.
        pictures = part in ("rest", "wipe")
        step = refresh * (math.ceil(1000 / 60 / refresh - 0.01) if pictures else 1)
        due = length * min(CANVAS_FPS / 1000, 1 / refresh) if pictures else length / refresh
        late_gap = step + refresh / 2
        if times:
            interior = [y - x for x, y in zip(times, times[1:])]
            edges = [times[0] - a, b - times[-1]]
            # Include late boundary gaps without letting tiny normal edges dilute `late`.
            gaps = interior + [g for g in edges if g > late_gap] or edges
            longest = max(interior + edges)
        else:
            gaps = [length]
            longest = length
        found = {
            "rate": min(1.0, len(times) / due),
            "late": sum(g > late_gap for g in gaps) / len(gaps),
            "longest_ms": longest,
            "skipped": skipped,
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
        if "longest_ms" in limits and median["longest_ms"] > limits["longest_ms"]:
            bad.append(f"longest gap {median['longest_ms']:.0f} ms, limit {limits['longest_ms']:.0f} ms")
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

    rests = [(p[1] * 1000, (p[1] + p[2]) * 1000) for p in parts if p[0] == "rest"]

    def make(step, wait, hz=60, pictures=None, mode="timed", offset=0.0, skip=None, drop=None):
        presses = [(p[1] + HOLD) * 1000 + wait for p in parts if p[3]]
        still = [(p[1] * 1000, (p[1] + p[2]) * 1000) for p in parts if p[0] in ("rest", "wipe")]
        rows, t, idx = [{"type": "header", "hz": hz}], 0.0, 0
        while t < steps[-1]["t"] * 1000:
            if not (drop and drop(t)):
                row = {"t": t, "tk": [[1, "press", 1]]}
                if mode == "timed":
                    row["present_ms"] = None if (skip and skip(idx, t)) else t + offset
                elif mode == "null":
                    row["present_ms"] = None
                if presses and t >= presses[0]:
                    row["ev"] = ["press x"]
                    presses.pop(0)
                rows.append(row)
            idx += 1
            t += pictures if pictures and any(a <= t < b for a, b in still) else step
        return rows

    def run_case(*a, allow_untimed=False, **kw):
        found, shown, _ = measure(make(*a, **kw), parts, allow_untimed=allow_untimed)
        return judge(found)[1], shown

    def rejected(mode):
        try:
            measure(make(1000 / 60, 0, mode=mode), parts)
        except RuntimeError:
            return True
        return False

    def in_rest(lo, hi):
        return lambda t: any(a + lo <= t < a + hi for a, _ in rests)

    good, good_shown = run_case(1000 / 60, 0)
    shifted, _ = run_case(1000 / 60, 0, offset=20.0)
    half, _ = run_case(1000 / 30, 0)
    slow, _ = run_case(1000 / 60, 120)
    fast, _ = run_case(1000 / 120, 0, 120, 1000 / 60)
    fast_half, _ = run_case(1000 / 60, 0, 120, 1000 / 30)
    skip10, s10_shown = run_case(1000 / 60, 0, skip=lambda i, _t: i % 10 == 0, allow_untimed=True)
    skip30, s30_shown = run_case(1000 / 60, 0, skip=lambda i, _t: i % 10 < 3, allow_untimed=True)
    burst, _ = run_case(1000 / 60, 0, skip=lambda _i, t: in_rest(1000, 1170)(t))
    untimed, u_shown = run_case(1000 / 60, 0, mode="omit", allow_untimed=True)
    stalls = [run_case(1000 / 60, 0, drop=in_rest(lo, hi))[0] for lo, hi in ((0, 140), (1200, 1340), (2860, 3001))]
    ok = (not good and good_shown and not shifted and len(half) == 10
          and len(slow) == 2 and all("acted" in s for s in slow)
          and not fast and len(fast_half) >= 10
          and s10_shown and bool(skip10) and s30_shown and bool(skip30)
          and any("longest gap" in s for s in burst)
          and rejected("null") and rejected("omit") and not untimed and not u_shown
          and all(any("longest gap" in s for s in st) for st in stalls))
    print("selfcheck", "passed" if ok else f"FAILED: {good} {shifted} {half} {slow} {fast} {fast_half} {stalls}")
    return 0 if ok else 1


def main():
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("--bin", type=Path, default=REPO / "target/release")
    ap.add_argument("--out", type=Path)
    ap.add_argument("--rounds", type=int, default=3)
    ap.add_argument("--allow-untimed", action="store_true",
                    help="fall back to draw times when zero frames report a numeric present_ms (headless/virtual)")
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
            found, shown, refresh = measure(rows, parts, allow_untimed=args.allow_untimed)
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