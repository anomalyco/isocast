#!/usr/bin/env python3
"""Does a hidden app ever reach a picture? On a real screen (macOS).

    ISOCAST_DEV_APP=/scratch/Isocast.app scripts/sign-dev.sh BIN/isocastd
    scripts/hidden-apps-proof.py BIN/isocast /scratch/Isocast.app [--rounds 20] [--by-hand 30]
        [--display "a name or id from isocast devices"]

Needs an unlocked desktop, ffmpeg, and Screen Recording allowed for that app;
it never asks for it. It uses an engine, setup and recordings of its own in a
temporary folder, and TextEdit, which must not be running: it opens a magenta
picture there, quits and reopens it, and counts the recorded frames, in the
program and in the screen's own file, that have magenta in them.

  1. Not hidden: frames must show it, or the count means nothing.
  2. Hidden during a take: it must go, in the same take, with nothing dropped.
  3. Hidden, then killed and reopened again and again, with a second window
     each time: no frame may show it.
  4. --by-hand: seconds to open its menus, a Save sheet and an Open dialog
     yourself; a contact sheet of that take is left to look at.

Exits 0 if it held, 1 if a frame showed it, 2 if it couldn't tell.
"""
import argparse
import json
import os
import pathlib
import shutil
import struct
import subprocess
import sys
import tempfile
import time
import zlib

sys.path.insert(0, str(pathlib.Path(__file__).resolve().parent))
import e2e

FPS = 30


def quit_with(code, why):
    print(why, file=sys.stderr)
    sys.exit(code)


def png(path, width=1200, height=900):
    def chunk(kind, data):
        return struct.pack(">I", len(data)) + kind + data + struct.pack(">I", zlib.crc32(kind + data))
    rows = (b"\0" + b"\xff\0\xff" * width) * height
    path.write_bytes(b"\x89PNG\r\n\x1a\n" + chunk(b"IHDR", struct.pack(">IIBBBBB", width, height, 8, 2, 0, 0, 0))
                     + chunk(b"IDAT", zlib.compress(rows)) + chunk(b"IEND", b""))


def document(root, name):
    folder = root / f"{name}.rtfd"
    folder.mkdir()
    png(folder / "marker.png")
    (folder / "TXT.rtf").write_text(r"{\rtf1\ansi\ansicpg1252\cocoartf2822 {{\NeXTGraphic marker.png \width12000 "
                                    r"\height9000 \appleattachmentpadding0 \appleembedtype0 \appleaqc" "\n" r"}\'ac}}")
    return folder


def textedit():
    return [int(p) for p in subprocess.run(["pgrep", "-x", "TextEdit"], capture_output=True, text=True).stdout.split()]


def show(*documents):
    subprocess.run(["open", "-a", "TextEdit", *map(str, documents)], check=True)


def close():
    for pid in textedit():
        subprocess.run(["kill", "-9", str(pid)])
    e2e.until(lambda: not textedit(), description="TextEdit to quit")


def magenta(path, width=160, height=90):
    """The frames of a movie that show it, by number, and how many there are."""
    raw = subprocess.Popen(["ffmpeg", "-v", "error", "-i", str(path), "-vf", f"scale={width}:{height}:flags=neighbor",
                            "-f", "rawvideo", "-pix_fmt", "rgb24", "-"], stdout=subprocess.PIPE)
    size, shown, count = width * height * 3, [], 0
    while len(frame := raw.stdout.read(size)) == size:
        hits = sum(r > 170 and g < 100 and b > 170 for r, g, b in zip(frame[::3], frame[1::3], frame[2::3]))
        if hits >= 4:
            shown.append(count)
        count += 1
    return shown, count


def main():
    args = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    args.add_argument("isocast", type=pathlib.Path)
    args.add_argument("app", type=pathlib.Path)
    args.add_argument("--rounds", type=int, default=20)
    args.add_argument("--by-hand", type=int, default=0, metavar="SECONDS")
    args.add_argument("--display", default="main", help="the one TextEdit opens on")
    args.add_argument("--keep", type=pathlib.Path, help="copy the recordings here")
    args = args.parse_args()
    if textedit():
        quit_with(2, "TextEdit is running: quit it first, this kills it over and over")
    root = pathlib.Path(tempfile.mkdtemp(prefix="hidden-", dir="/tmp"))
    env = {k: v for k, v in os.environ.items() if not k.startswith("ISOCAST_")}
    env.update(ISOCAST_DEV_APP=str(args.app.resolve()), ISOCAST_SOCKET=str(root / "d.sock"), ISOCAST_ENGINE="local",
               ISOCAST_SETUP=str(root / "setup.toml"), ISOCAST_PLUGINS=str(root / "plugins"),
               ISOCAST_LOG_DIR=str(root / "logs"), ISOCAST_CALIBRATION="off")

    def cli(*words):
        return subprocess.run([str(args.isocast.resolve()), *words], env=env, check=True, capture_output=True, text=True).stdout

    def rpc(method, params=None):
        with e2e.engine_connection(root / "d.sock", 60) as sock:
            request = {"jsonrpc": "2.0", "id": 1, "method": method, **({"params": params} if params else {})}
            sock.sendall((json.dumps(request) + "\n").encode())
            reply = json.loads(sock.makefile("rb").readline())
        if "error" in reply:
            raise RuntimeError(f"{method}: {reply['error']['message']}")
        return reply["result"]

    def take(name, during):
        """Record while `during` runs; each file's marked frames, by source."""
        rpc("start")
        began = time.monotonic()
        said = during(lambda: time.monotonic() - began)
        report = rpc("stop")
        files = {}
        for file in report["files"]:
            shown, count = magenta(file["path"])
            files[file["source"]] = (shown, count)
            print(f"  {name}: {file['source']}: {len(shown)} of {count} frames show it, {file['dropped_frames']} dropped")
            if file["dropped_frames"]:
                print("    dropped frames: look into them")
        return files, said, report

    failed = []
    try:
        setup = e2e.setup(root, "hevc", iso=True, fps=FPS)
        setup["sources"] = [{"id": "screen", "kind": "display", "display": args.display}]
        setup["scenes"][0]["items"][0]["source"] = "screen"
        setup["recording"]["program"]["audio"] = []
        setup["recording"]["iso"].update(sources=["screen"], audio=[])
        (root / "proof.json").write_text(json.dumps(setup))
        cli("apply", "--revision", "0", str(root / "proof.json"))
        granted = json.loads(cli("permissions", "--json"))["screen_recording"]
        if granted != "granted":
            quit_with(2, f"Screen Recording is {granted} for {args.app}: allow it there first")
        cli("engine", "start")
        first, second = document(root, "first"), document(root, "second")

        show(first)
        time.sleep(3)
        files, _, _ = take("not hidden", lambda clock: time.sleep(2))
        if not all(shown for shown, _ in files.values()):
            quit_with(2, "the marker isn't in the pictures even unhidden: is its window covered, or on another display (--display)?")

        def hide(clock):
            time.sleep(2)
            rpc("hide_app", {"app": "com.apple.TextEdit"})
            at = clock()
            time.sleep(3)
            return at
        files, at, _ = take("hidden during the take", hide)
        for source, (shown, count) in files.items():
            last = (shown[-1] + 1) / FPS if shown else 0
            print(f"    {source}: gone {max(0, last - at) * 1000:.0f} ms after hide_app returned")
            if not shown or shown != list(range(shown[0], shown[-1] + 1)) or last > at + 2:
                failed.append(f"{source}: came back, or never went, after hide_app")

        def relaunch(_clock):
            for n in range(args.rounds):
                close()
                time.sleep([0, 0.05, 0.4][n % 3])
                show(first)
                time.sleep([0.3, 1.2, 2][n % 3])
                show(second)
                time.sleep(0.8)
        files, _, _ = take(f"{args.rounds} relaunches", relaunch)
        failed += [f"{source}: {len(shown)} frames, first at {shown[0] / FPS:.2f} s"
                   for source, (shown, _) in files.items() if shown]

        if args.by_hand:
            print(f"Now, for {args.by_hand} s: open TextEdit's menus, a Save sheet and an Open dialog.")
            files, _, report = take("by hand", lambda clock: time.sleep(args.by_hand))
            failed += [f"{source}: by hand" for source, (shown, _) in files.items() if shown]
            sheet = pathlib.Path.cwd() / "hidden-apps-by-hand.png"
            movie = next(f["path"] for f in report["files"] if f["source"] == "screen")
            subprocess.run(["ffmpeg", "-v", "error", "-y", "-i", movie, "-vf", f"fps=20/{args.by_hand},scale=640:-2,tile=4x5",
                            "-frames:v", "1", str(sheet)], check=True)
            print(f"  look at {sheet}: only TextEdit's name in the menu bar and the Dock may show")
        holds = [json.loads(line).get("fields", {}).get("ms") for log in root.rglob("*.jsonl")
                 for line in log.read_text().splitlines() if "hidden app was left out" in line]
        print("  held the picture for (ms):", sorted(h for h in holds if h is not None))
    finally:
        close()
        try:
            rpc("shutdown")
        except (OSError, ValueError, RuntimeError) as err:
            print(f"the scratch engine didn't stop by itself: {err}", file=sys.stderr)
        if args.keep:
            shutil.copytree(root, args.keep, dirs_exist_ok=True, ignore=shutil.ignore_patterns("*.sock"))
        shutil.rmtree(root, ignore_errors=True)
    if failed:
        quit_with(1, "FAILED\n  " + "\n  ".join(failed))
    print("PASS: no frame showed it once hidden")


if __name__ == "__main__":
    main()
