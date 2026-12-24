#!/usr/bin/env python3
"""Does a hidden app ever reach a picture? On a real screen (macOS).

    ISOCAST_DEV_APP=/scratch/Isocast.app scripts/sign-dev.sh BIN/isocastd
    scripts/hidden-apps-proof.py BIN/isocast /scratch/Isocast.app [--rounds 20] [--by-hand 30]
        [--display "a name or id from isocast devices"]

Needs an unlocked desktop, ffmpeg, clang, and Screen Recording allowed for
that app; it never asks for it. It uses an engine, setup and recordings of its
own in a temporary folder, and a tiny app it builds there that shows a magenta
window for each file it is asked to open: it quits and reopens that app, and
counts the recorded frames, in the program and in the screen's own file, that
have magenta in them.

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
import plistlib
import shutil
import signal
import subprocess
import sys
import tempfile
import threading
import time

sys.path.insert(0, str(pathlib.Path(__file__).resolve().parent))
import e2e

FPS = 30
EXPECTED_SOURCES = {"program", "screen"}
APP, NAME = "dev.isocast.testwindow", "MagentaWindow"


def quit_with(code, why):
    print(why, file=sys.stderr)
    sys.exit(code)


def build(root):
    """The app to hide, made in `root`."""
    app = root / f"{NAME}.app"
    (app / "Contents/MacOS").mkdir(parents=True)
    (app / "Contents/Info.plist").write_bytes(plistlib.dumps({
        "CFBundleIdentifier": APP, "CFBundleName": NAME, "CFBundleExecutable": NAME, "CFBundlePackageType": "APPL",
        "NSHighResolutionCapable": True, "CFBundleDocumentTypes": [{
            "CFBundleTypeName": "Any", "CFBundleTypeRole": "Viewer", "LSHandlerRank": "None",
            "LSItemContentTypes": ["public.data"]}]}))
    source = pathlib.Path(__file__).resolve().with_name("hidden-apps-window.m")
    subprocess.run(["clang", "-fobjc-arc", "-framework", "Cocoa", str(source), "-o",
                    str(app / "Contents/MacOS" / NAME)], check=True)
    subprocess.run(["codesign", "--force", "--sign", "-", str(app)], check=True, capture_output=True)
    return app


def document(root, name):
    file = root / f"{name}.txt"
    file.write_text(name)
    return file


def running():
    return [int(p) for p in subprocess.run(["pgrep", "-x", NAME], capture_output=True, text=True).stdout.split()]


def close():
    for pid in running():
        subprocess.run(["kill", "-9", str(pid)])
    e2e.until(lambda: not running(), description=f"{NAME} to quit")


def magenta(path, width=160, height=90):
    """The frames of a movie that show it, by number, and how many there are."""
    raw = subprocess.Popen(["ffmpeg", "-nostdin", "-v", "error", "-xerror", "-i", str(path),
                            "-vf", f"scale={width}:{height}:flags=neighbor",
                            "-fps_mode", "passthrough", "-f", "rawvideo", "-pix_fmt", "rgb24", "-"],
                           stdout=subprocess.PIPE, stderr=subprocess.PIPE)
    err_buf = []
    drain = threading.Thread(target=lambda: err_buf.append(raw.stderr.read()), daemon=True)
    drain.start()
    size, shown, count, partial = width * height * 3, [], 0, 0
    try:
        while True:
            frame = raw.stdout.read(size)
            if not frame:
                break
            if len(frame) != size:
                partial = len(frame)
                break
            hits = sum(r > 170 and g < 100 and b > 170 for r, g, b in zip(frame[::3], frame[1::3], frame[2::3]))
            if hits >= 4:
                shown.append(count)
            count += 1
        code = raw.wait(timeout=60)
    except BaseException:
        raw.kill()
        raw.wait()
        raise
    finally:
        drain.join(timeout=5)
        raw.stdout.close()
        raw.stderr.close()
    err = b"".join(err_buf).decode(errors="replace").strip()
    if code != 0 or err or partial:
        raise RuntimeError(f"ffmpeg failed decoding {path} (exit {code}, trailing {partial} B): {err[-500:]}")
    return shown, count


def stop_pid(pid):
    """Wait for the scratch isocastd to exit, escalating TERM then KILL."""
    if not isinstance(pid, int) or pid <= 0:
        return
    for sig, wait_s in ((None, 15), (signal.SIGTERM, 5), (signal.SIGKILL, 5)):
        if sig is not None:
            try:
                os.kill(pid, sig)
            except (ProcessLookupError, PermissionError):
                return
        deadline = time.monotonic() + wait_s
        while time.monotonic() < deadline:
            try:
                os.kill(pid, 0)
            except ProcessLookupError:
                return
            except PermissionError:
                print(f"cannot inspect scratch engine pid {pid}", file=sys.stderr)
                return
            time.sleep(0.05)
    print(f"scratch engine pid {pid} survived SIGKILL", file=sys.stderr)


def main():
    args = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    args.add_argument("isocast", type=pathlib.Path)
    args.add_argument("app", type=pathlib.Path)
    args.add_argument("--rounds", type=int, default=20)
    args.add_argument("--by-hand", type=int, default=0, metavar="SECONDS")
    args.add_argument("--display", default="main", help="the one to capture")
    args.add_argument("--keep", type=pathlib.Path, help="copy the recordings here")
    args = args.parse_args()
    if running():
        quit_with(2, f"{NAME} is running: another of these is at work")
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
        elapsed = time.monotonic() - began
        report = rpc("stop")
        files = {}
        min_frames = max(1, int(elapsed * FPS * 0.5))
        for file in report.get("files") or []:
            try:
                shown, count = magenta(file["path"])
            except RuntimeError as err:
                quit_with(2, f"{name}: {file.get('source')}: {err}")
            source = file["source"]
            expected = file.get("frames")
            dropped = file.get("dropped_frames")
            files[source] = (shown, count)
            print(f"  {name}: {source}: {len(shown)} of {count} frames show it, {dropped} dropped")
            if count == 0 or expected is None or count != expected:
                quit_with(2, f"{name}: {source}: decoded {count} frames, expected {expected}")
            if count < min_frames:
                quit_with(2, f"{name}: {source}: only {count} frames for a {elapsed:.1f} s take (need >= {min_frames})")
            if dropped is None or dropped != 0:
                failed.append(f"{name}: {source}: {dropped} dropped frames (expected 0)")
        if not files or set(files) != EXPECTED_SOURCES:
            quit_with(2, f"{name}: expected files for {sorted(EXPECTED_SOURCES)}, got {sorted(files)}")
        return files, said, report

    def show(*documents):
        subprocess.run(["open", "-a", str(marker), *map(str, documents)], check=True)

    failed = []
    daemon_pid = None
    try:
        marker = build(root)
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
        daemon_pid = (rpc("status").get("daemon") or {}).get("pid")
        first, second = document(root, "first"), document(root, "second")

        show(first)
        time.sleep(3)
        files, _, _ = take("not hidden", lambda clock: time.sleep(2))
        if set(files) != EXPECTED_SOURCES or not all(shown for shown, _ in files.values()):
            quit_with(2, "the marker isn't in the pictures even unhidden: is its window covered?")

        def hide(clock):
            time.sleep(2)
            rpc("hide_app", {"app": APP})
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
                e2e.until(running, 10, f"{NAME} to launch (round {n + 1})")
                time.sleep([0.3, 1.2, 2][n % 3])
                show(second)
                time.sleep(0.8)
                if not running():
                    quit_with(2, f"{NAME} exited early during round {n + 1}")
        files, _, _ = take(f"{args.rounds} relaunches", relaunch)
        failed += [f"{source}: {len(shown)} frames, first at {shown[0] / FPS:.2f} s"
                   for source, (shown, _) in files.items() if shown]

        if args.by_hand:
            print(f"Now, for {args.by_hand} s: open {NAME}'s menus, a Save sheet and an Open dialog.")
            files, _, report = take("by hand", lambda clock: time.sleep(args.by_hand))
            failed += [f"{source}: by hand" for source, (shown, _) in files.items() if shown]
            sheet = pathlib.Path.cwd() / "hidden-apps-by-hand.png"
            movie = next(f["path"] for f in report["files"] if f["source"] == "screen")
            subprocess.run(["ffmpeg", "-v", "error", "-y", "-i", movie, "-vf", f"fps=20/{args.by_hand},scale=640:-2,tile=4x5",
                            "-frames:v", "1", str(sheet)], check=True)
            print(f"  look at {sheet}: only {NAME}'s name in the menu bar and the Dock may show")
        holds = [json.loads(line).get("fields", {}).get("ms") for log in root.rglob("*.jsonl")
                 for line in log.read_text().splitlines() if "hidden app was left out" in line]
        print("  held the picture for (ms):", sorted(h for h in holds if h is not None))
    finally:
        try:
            close()
        finally:
            if daemon_pid is None:
                try:
                    daemon_pid = (rpc("status").get("daemon") or {}).get("pid")
                except (OSError, ValueError, RuntimeError):
                    pass
            try:
                rpc("shutdown")
            except (OSError, ValueError, RuntimeError) as err:
                print(f"the scratch engine didn't stop by itself: {err}", file=sys.stderr)
            stop_pid(daemon_pid)
        if args.keep:
            shutil.copytree(root, args.keep, dirs_exist_ok=True, ignore=shutil.ignore_patterns("*.sock"))
        shutil.rmtree(root, ignore_errors=True)
    if failed:
        quit_with(1, "FAILED\n  " + "\n  ".join(failed))
    print("PASS: no frame showed it once hidden")


if __name__ == "__main__":
    main()
