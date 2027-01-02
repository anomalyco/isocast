#!/usr/bin/env python3
"""Does the window keep up with its display while a preview runs? (scripts/motion.sh --live;
docs/motion-testing.md, "Live window".) Run it on a test Mac before a release is tagged.

    scripts/motion/live.py [--bin DIR] [--out DIR] [--rounds N] [--payload rust|blood]

Opens the app in a real window for about 40 seconds, with a scratch engine and layout of its own.
Input is replayed inside the app: the real pointer is never moved and no permission is needed.
Each round: a moving picture and nothing else, two dialogs, two 300 ms wipes, a fast hover, and
moving meters beside a still picture. Every frame (and on Blood, each native-layer picture or
meter handoff) is timed via --trace. Selects the Rust or Blood app from --payload,
ISOCAST_RELEASE_PAYLOAD, or scripts/release-payload.sh.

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
program = {{ encoder = {{ codec = "{"hevc" if sys.platform == "darwin" else "h264"}" }}, audio = ["sound"] }}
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


def default_payload(selector=None):
    """Release payload from ISOCAST_RELEASE_PAYLOAD or scripts/release-payload.sh."""
    env_val = os.environ.get("ISOCAST_RELEASE_PAYLOAD", "").strip()
    if env_val:
        if env_val not in ("rust", "blood"):
            raise RuntimeError(f"ISOCAST_RELEASE_PAYLOAD must be rust or blood (got {env_val!r})")
        return env_val
    path = selector or (REPO / "scripts/release-payload.sh")
    found = []
    for raw in path.read_text().splitlines():
        line = raw.strip()
        if line.startswith("payload="):
            found.append(line.split("=", 1)[1].strip().strip('"\''))
    if len(found) != 1 or found[0] not in ("rust", "blood"):
        raise RuntimeError(f"could not read a single payload=rust|blood from {path}")
    return found[0]


def _bin_version(path):
    out = subprocess.run([str(path), "--version"], capture_output=True, text=True, timeout=10)
    if out.returncode != 0:
        raise RuntimeError(f"{path} --version exited {out.returncode}: {(out.stderr or out.stdout).strip()}")
    return out.stdout.strip()


def _is_blood_cli(path):
    """Both CLIs print `isocast <version>`; only the Blood CLI exposes ISOCAST_NO_AUTOSTART."""
    out = subprocess.run([str(path), "--help"], capture_output=True, text=True, timeout=10)
    if out.returncode != 0:
        raise RuntimeError(f"{path} --help exited {out.returncode}: {(out.stderr or out.stdout).strip()}")
    return "ISOCAST_NO_AUTOSTART" in out.stdout


def select_binaries(bin_dir, payload):
    """Pick (cli, daemon, ui) for `payload` only, rejecting the other UI in a mixed directory."""
    bin_dir = Path(bin_dir)
    if payload == "blood":
        cli = next((bin_dir / n for n in ("isocast-ctl", "isocast") if (bin_dir / n).is_file()), None)
        daemon = next((bin_dir / n for n in ("isocastd-blood", "isocastd") if (bin_dir / n).is_file()), None)
        ui = next((bin_dir / n for n in ("isocast-ui-blood", "isocast-ui") if (bin_dir / n).is_file()), None)
        if not (cli and daemon and ui):
            raise RuntimeError(f"{bin_dir} needs isocast-ctl (or isocast), isocastd-blood (or isocastd) "
                               "and isocast-ui-blood (or isocast-ui) for payload=blood")
        ver = _bin_version(ui)
        if "(blood)" not in ver:
            raise RuntimeError(f"{ui} is not the Blood UI (got {ver!r}); refusing to run it for payload=blood")
        if not _is_blood_cli(cli):
            raise RuntimeError(f"{cli} is not the Blood CLI; refusing to run it for payload=blood")
        return cli, daemon, ui
    if payload == "rust":
        cli = bin_dir / "isocast"
        daemon = bin_dir / "isocastd"
        ui = next((bin_dir / n for n in ("isocast-rune", "isocast-ui") if (bin_dir / n).is_file()), None)
        if not (ui and cli.is_file() and daemon.is_file()):
            raise RuntimeError(f"{bin_dir} needs isocast, isocastd and isocast-rune")
        ver = _bin_version(ui)
        if "(blood)" in ver:
            raise RuntimeError(f"{ui} is the Blood UI (got {ver!r}); refusing to run it for payload=rust")
        if _is_blood_cli(cli):
            raise RuntimeError(f"{cli} is the Blood CLI; refusing to run it for payload=rust")
        return cli, daemon, ui
    raise RuntimeError(f"unknown payload {payload!r} (expected rust or blood)")


def script(rounds, payload="rust"):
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
            # Blood's New scene edits inline in the dock footer; Settings opens a real modal sheet
            # (default page Output, no device or permission prompts).
            tap(t, "settings" if payload == "blood" else "scenes:add")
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


def play(ui, env, work, steps, payload="rust"):
    (work / "script.json").write_text(json.dumps(steps))
    trace, log = work / "trace.jsonl", open(work / "app.log", "w")
    cmd = [str(ui), "--size", "1280x800"]
    if payload == "rust":
        cmd.append("--native")
    cmd += ["--trace", str(trace), "--window-script", str(work / "script.json")]
    err_prefix = "isocast-script-error" if payload == "blood" else "rune-script-error"
    end_prefix = "isocast-mark end" if payload == "blood" else "rune-mark end"
    app = subprocess.Popen(cmd, env=env, stdout=subprocess.PIPE, stderr=log, text=True)
    timer = threading.Timer(steps[-1]["t"] + 30, app.kill)
    timer.start()
    ended = False
    try:
        for line in app.stdout:
            if line.startswith(err_prefix):
                raise RuntimeError(line.strip())
            if line.startswith(end_prefix):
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


def _window_stats(times, a, b, refresh, pictures):
    length = b - a
    # Pictures come at the canvas's rate, so on a faster display not every refresh has one.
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
    return min(1.0, len(times) / due), sum(g > late_gap for g in gaps) / len(gaps), longest


def _series_times(items, shown):
    if shown:
        return sorted(float(r["present_ms"]) for r in items if _is_numeric(r.get("present_ms")))
    return sorted(float(r["t"]) for r in items)


def measure(rows, parts, allow_untimed=False):
    """Numbers for each part of each round, in refreshes and shares, and what the times are of."""
    header = next((r for r in rows if r.get("type") == "header"), {})
    refresh = 1000 / float(header.get("hz") or 60)
    is_blood = header.get("app") == "blood"
    if is_blood:
        dropped = sum(int(r.get("count", 0)) for r in rows if r.get("type") == "dropped")
        if dropped:
            raise RuntimeError(f"native trace buffer dropped {dropped} events")
        chrome = [r for r in rows if r.get("kind") == "frame" and "t" in r]
        video = [r for r in rows if r.get("kind") == "video" and r.get("slot", 1) == 1 and "t" in r]
        meters = [r for r in rows if r.get("kind") == "meter" and "t" in r]
        frames = chrome + video + meters
    else:
        frames = [r for r in rows if "t" in r]
        chrome = frames
        video = meters = []
    if len(frames) < 100:
        raise RuntimeError(f"only {len(frames)} frames were drawn")
    # Rune writes numeric present_ms (including 0.0) when a drawable reached the glass,
    # null when Metal skipped it, and omits it when untimed. Never fall back to draw
    # times once any frame is numeric, so skipped frames can't hide as headless.
    numeric = [float(r["present_ms"]) for r in frames if _is_numeric(r.get("present_ms"))]
    if numeric:
        shown = True
    elif allow_untimed:
        shown = False
    else:
        raise RuntimeError("no frame reported a numeric present_ms (headless or virtual display, "
                           "or untimed draw/layer-handoff trace); "
                           "pass --allow-untimed to measure draw times only")
    layers = bool(header.get("layers"))
    if is_blood:
        chrome_times = _series_times(chrome, shown)
        video_times = _series_times(video, shown)
        meter_times = _series_times(meters, shown)
    else:
        all_times = sorted(numeric) if shown else [float(r["t"]) for r in frames]
    out = {}
    for part, a, length, press in parts:
        # The script's clock and the trace's (both t and present_ms) start at frame 0.
        a, length = a * 1000, length * 1000
        b = a + length
        inside = [r for r in chrome if a <= r["t"] <= b]
        if is_blood:
            # On Blood, new preview pictures and meter updates are traced when handed to the
            # native layer (or uploaded on Linux), so missing pictures/updates count directly.
            # With behind-chrome native layers, video runs on its own queue/thread and chrome is
            # demand-driven: dialog checks video plus chrome down/press and overlapping draw_ms;
            # hover takes the worse of video and chrome so a main-thread stall cannot hide behind
            # an unblocked video layer.
            if part == "meters":
                src, pictures = meter_times, False
            elif part in ("rest", "wipe") or layers:
                src, pictures = video_times, True
            else:
                src, pictures = chrome_times, False
            times = [p for p in src if a <= p <= b]
            rate, late, longest = _window_stats(times, a, b, refresh, pictures)
            if layers and part == "hover":
                c_times = [p for p in chrome_times if a <= p <= b]
                c_rate, c_late, c_longest = _window_stats(c_times, a, b, refresh, False)
                rate, late, longest = min(rate, c_rate), max(late, c_late), max(longest, c_longest)
            draws = [float(r["draw_ms"]) for r in chrome
                     if _is_numeric(r.get("draw_ms")) and r["t"] >= a and r["t"] - float(r["draw_ms"]) <= b]
            if draws:
                longest = max(longest, max(draws))
            if part == "hover" and not inside:
                rate, late, longest = 0.0, 1.0, length
            skipped = sum(1 for r in inside if "present_ms" in r and r["present_ms"] is None) if shown else 0
            found = {
                "rate": rate,
                "late": late,
                "longest_ms": longest,
                "skipped": skipped,
                "chrome_frames": len(inside),
                "max_draw_ms": max(draws) if draws else 0.0,
            }
        else:
            times = [p for p in all_times if a <= p <= b]
            skipped = sum(1 for r in inside if "present_ms" in r and r["present_ms"] is None) if shown else 0
            rate, late, longest = _window_stats(times, a, b, refresh, part in ("rest", "wipe"))
            found = {
                "rate": rate,
                "late": late,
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
    # Blood layer-trace checks: missing pictures, frozen meters, dead hover and dropped trace rows.
    b_steps, b_parts = script(3, payload="blood")
    end_ms = b_steps[-1]["t"] * 1000

    def make_blood(video_step=1000 / 59, meter_step=1000 / 60, press_wait=4.0, hover_chrome=True, dropped=0):
        rows = [{"type": "header", "hz": 60, "app": "blood", "layers": True}]
        t = 0.0
        while t < end_ms:
            rows.append({"kind": "video", "slot": 1, "t": t})
            t += video_step
        t = 0.0
        while meter_step and t < end_ms:
            rows.append({"kind": "meter", "t": t})
            t += meter_step
        for part, a, _ln, press in b_parts:
            if press:
                rows.append({"kind": "frame", "t": a * 1000 + 2.0, "draw_ms": 1.5, "tk": [[1, "press", 1]]})
                rows.append({"kind": "frame", "t": (a + HOLD) * 1000 + press_wait, "draw_ms": 2.0, "ev": ["press x"]})
            elif part == "hover" and hover_chrome:
                ht = a * 1000
                h_step = 1000 / 60 if hover_chrome is True else hover_chrome
                while ht <= (a + _ln) * 1000:
                    rows.append({"kind": "frame", "t": ht, "draw_ms": 1.0})
                    ht += h_step
        if dropped:
            rows.append({"type": "dropped", "count": dropped, "t": 100.0})
        return rows

    def run_blood(**kw):
        return judge(measure(make_blood(**kw), b_parts, allow_untimed=True)[0])[1]

    b_good = run_blood()
    b_miss_vid = run_blood(video_step=1000 / 45)
    b_miss_mtr = run_blood(meter_step=1000 / 30)
    b_no_mtr = run_blood(meter_step=0)
    b_slow = run_blood(press_wait=120.0)
    b_no_hover = run_blood(hover_chrome=False)
    b_slow_hover = run_blood(hover_chrome=1000 / 30)
    b_drop_err = False
    try:
        measure(make_blood(dropped=3), b_parts, allow_untimed=True)
    except RuntimeError:
        b_drop_err = True
    b_untimed_err = False
    try:
        measure(make_blood(), b_parts, allow_untimed=False)
    except RuntimeError:
        b_untimed_err = True

    # Mixed bin directory selection: never pick the other payload's UI.
    sel_ok = True
    with tempfile.TemporaryDirectory(prefix="isocast-motion-sel.") as td:
        td = Path(td)

        def stub(name, text, help_text="Usage: isocast"):
            p = td / name
            p.write_text(f"#!/bin/sh\nif [ \"$1\" = --help ]; then echo '{help_text}'; else echo '{text}'; fi\n")
            p.chmod(0o755)

        blood_help = "Usage: isocast --no-start (ISOCAST_NO_AUTOSTART=1)"
        stub("isocast", "isocast 0.0.19")
        stub("isocastd", "isocastd 0.0.19")
        stub("isocast-ctl", "isocast 0.0.19", blood_help)
        stub("isocastd-blood", "isocastd 0.0.19")
        stub("isocast-rune", "Isocast 0.0.19 (Rune)")
        stub("isocast-ui-blood", "isocast-ui 0.0.19 (blood)")
        sel_ok = sel_ok and select_binaries(td, "rust")[2].name == "isocast-rune"
        sel_ok = sel_ok and select_binaries(td, "blood") == (td / "isocast-ctl", td / "isocastd-blood", td / "isocast-ui-blood")
        (td / "isocast-ui-blood").unlink()
        stub("isocast-ui", "Isocast 0.0.19 (Rune)")
        try:
            select_binaries(td, "blood")
            sel_ok = False
        except RuntimeError:
            pass
        (td / "isocast-rune").unlink()
        stub("isocast-ui", "isocast-ui 0.0.19 (blood)")
        sel_ok = sel_ok and select_binaries(td, "blood")[2].name == "isocast-ui"
        try:
            select_binaries(td, "rust")
            sel_ok = False
        except RuntimeError:
            pass
        (td / "isocast-ctl").unlink()
        try:
            select_binaries(td, "blood")
            sel_ok = False
        except RuntimeError:
            pass
        stub("isocast", "isocast 0.0.19", blood_help)
        sel_ok = sel_ok and select_binaries(td, "blood")[0].name == "isocast"
        stub("isocast-rune", "Isocast 0.0.19 (Rune)")
        try:
            select_binaries(td, "rust")
            sel_ok = False
        except RuntimeError:
            pass
        sel_ok = sel_ok and default_payload() in ("rust", "blood")

    ok = (ok and not b_good and bool(b_miss_vid) and bool(b_miss_mtr) and bool(b_no_mtr)
          and len(b_slow) == 2 and bool(b_no_hover) and bool(b_slow_hover) and b_drop_err and b_untimed_err and sel_ok)
    print("selfcheck", "passed" if ok else f"FAILED: {good} {shifted} {half} {slow} {fast} {fast_half} {stalls} "
          f"blood=({b_good}, {b_miss_vid}, {b_miss_mtr}, {b_no_mtr}, {b_slow}, {b_no_hover}, {b_drop_err}, {b_untimed_err}, {sel_ok})")
    return 0 if ok else 1


def main():
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("--bin", type=Path, default=REPO / "target/release")
    ap.add_argument("--out", type=Path)
    ap.add_argument("--rounds", type=int, default=3)
    ap.add_argument("--payload", choices=("rust", "blood"),
                    help="which app to drive (default: ISOCAST_RELEASE_PAYLOAD or scripts/release-payload.sh)")
    ap.add_argument("--allow-untimed", action="store_true",
                    help="fall back to draw times when zero frames report a numeric present_ms (headless/virtual)")
    ap.add_argument("--selfcheck", action="store_true", help="check the arithmetic on known frames (no window)")
    args = ap.parse_args()
    if args.selfcheck:
        sys.exit(selfcheck())
    if os.environ.get("GITHUB_ACTIONS"):
        sys.exit("live.py: a hosted runner has no real display and shares its GPU, so its frame times mean nothing. Run this on a test Mac.")
    try:
        payload = args.payload or default_payload()
        cli, daemon, ui = select_binaries(args.bin, payload)
    except RuntimeError as why:
        sys.exit(f"live.py: {why}")
    work = Path(tempfile.mkdtemp(prefix="isocast-motion-live."))
    env = engine.engine_env(work, "live")
    env.update(ISOCAST_ENGINE="local", ISOCAST_DEV_APP=str(work / "none.app"), ISOCAST_PLUGINS=str(work / "plugins"),
               ISOCAST_UI_PREFS=str(work / "layout.json"), RUNE_PREFS_DIR=str(work / "prefs"))
    if payload == "blood":
        env.update(ISOCAST_DAEMON=str(daemon.resolve()), ISOCAST_LAYOUTS=str(work / "layouts.txt"),
                   ISOCAST_LOG_DIR=str(work / "logs"), ISOCAST_SECRET_STORE="file")
        if not env.get("ISOCAST_FONTS") and (REPO / "assets/fonts").is_dir():
            bundled = [ui.parent / "fonts", ui.parent / "../Resources/fonts", ui.parent / "../share/isocast/fonts"]
            if not any(p.is_dir() for p in bundled):
                env["ISOCAST_FONTS"] = str(REPO / "assets/fonts")
    try:
        sound(work / "sound.wav")
        (work / "setup.toml").write_text(setup(work))
        engine.apply(cli, env, work / "setup.toml")
        engine.run([cli, "engine", "start"], env)
        engine.run([cli, "scene", "wide", "--cut"], env)
        steps, parts = script(args.rounds, payload=payload)
        load = os.getloadavg()[0]
        try:
            rows = play(ui, env, work, steps, payload=payload)
            found, shown, refresh = measure(rows, parts, allow_untimed=args.allow_untimed)
        except RuntimeError as why:
            print(f"live.py: not measured: {why}", file=sys.stderr)
            sys.exit(1)
        lines, broken = judge(found)
        version = engine.run([cli, "--version"], env).stdout.strip()
        print(f"{version} ({payload}), {1000 / refresh:.0f} Hz, {args.rounds} rounds, load {load:.1f} on {os.cpu_count()} cores")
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
            engine.write(out / "live.json", json.dumps({"version": version, "payload": payload, "ui": ui.name, "refresh_ms": refresh, "shown": shown, "load": load,
                                                        "limits": LIMITS, "rounds": found, "broken": broken}, indent=1))
            engine.write(out / "trace.jsonl", "".join(json.dumps(r) + "\n" for r in rows))
        sys.exit(3 if broken else 0)
    finally:
        engine.shutdown(env)
        shutil.rmtree(work, ignore_errors=True)


if __name__ == "__main__":
    main()