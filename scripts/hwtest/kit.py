"""Build-time only. The downloaded kit needs neither Python nor a compiler."""
import argparse
import functools
import hashlib
import http.server
import json
import os
from pathlib import Path
import platform
import re
import shutil
import subprocess as sp
import sys
import tarfile
import tempfile
import threading
import zipfile

HERE = Path(__file__).resolve().parent
ROOT = HERE.parents[1]
EDGE = "https://github.com/anomalyco/isocast/releases/download/edge"
TARGETS = ("macos-arm64", "linux-x86_64", "linux-aarch64", "windows-x64")
WIN = sys.platform == "win32"
SUFFIX = ".exe" if WIN else ""


def sha(path):
    return hashlib.sha256(path.read_bytes()).hexdigest()


def host():
    arch = platform.machine().lower()
    if WIN:
        assert arch in ("amd64", "x86_64")
        return "windows-x64"
    if sys.platform == "darwin":
        assert arch == "arm64"
        return "macos-arm64"
    assert sys.platform == "linux" and arch in ("x86_64", "aarch64")
    return "linux-" + arch


def aac(stage):
    # Same Debian binary and attribution as bundle_aac in package-linux.sh.
    cpu, expected = {
        "x86_64": ("amd64", "58677862f52f5246ed2f77c0329552b5a2ee714989044a1e1790cb373d0fa90b"),
        "aarch64": ("arm64", "b86d13dae80e35813d01492f4056aa924b08b41698468ab1d17425860f3d0151"),
    }[platform.machine()]
    deb = stage.parent / "vo.deb"
    url = f"https://deb.debian.org/debian/pool/main/v/vo-aacenc/libvo-aacenc0_0.1.3-2_{cpu}.deb"
    sp.run(["curl", "-q", "--proto", "=https", "-fsSL", "--retry", "2", "--max-time", "100",
            "-o", deb, url], check=True)
    if sha(deb) != expected:
        raise ValueError("vo-aacenc checksum mismatch")
    lib = stage / "lib"
    lib.mkdir()
    data = stage.parent / "data.tar.xz"
    with data.open("wb") as out:
        sp.run(["ar", "p", deb, "data.tar.xz"], stdout=out, check=True)
    with tarfile.open(data) as tar:
        for dest, src in [("libvo-aacenc.so.0", f"lib/{platform.machine()}-linux-gnu/libvo-aacenc.so.0.0.4"),
                          ("NOTICE-vo-aacenc", "share/doc/libvo-aacenc0/copyright")]:
            (lib / dest).write_bytes(tar.extractfile("./usr/" + src).read())


def pack(opts):
    target = host()
    binary = opts.bin.resolve()
    daemon = binary / ("isocastd-blood" + SUFFIX)
    identity = json.loads(sp.check_output([daemon, "--build-identity"], timeout=15))
    if identity["commit"] != opts.commit:
        raise ValueError("daemon identity does not match the requested revision")
    with tempfile.TemporaryDirectory() as scratch:
        temp = Path(scratch)
        stage = temp / "kit"
        stage.mkdir()
        compiler = opts.blood.resolve()
        for src in [*HERE.glob("*.blood"), HERE / "package.lock", HERE / "meter.c"]:
            shutil.copyfile(src, temp / src.name)
        runner = stage / ("hwprobe" + SUFFIX)
        for args in (["pkg", "fetch"], ["load", "."],
                     ["build", "--release", "--opt", "z", "--lto", "off", "hwprobe.main", "-o", runner]):
            sp.run([compiler, *args], cwd=temp, check=True)
        if not WIN:
            sp.run(["strip", runner], check=True)
            if sys.platform == "darwin":
                sp.run(["codesign", "--force", "--sign", "-", runner], check=True)
        # Positive list: no DLL directories, build logs, user files or OpenH264.
        names = ["isocastd-blood", "isocast-ctl", "isocast-take-qa"]
        if target.startswith("linux"):
            names.extend(["vaapi-smoke", "isocast-media"])
            aac(stage)
            shutil.copyfile(ROOT / "packaging/linux/CISCO_H264_LICENSE.txt", stage / "CISCO_H264_LICENSE.txt")
            shutil.copyfile(HERE / "cisco.sh", stage / "cisco.sh")
            # isocastd-blood invokes sibling isocast-ui --x11-pick for its X11
            # fallback when no ScreenCast portal is available.
            picker = stage / "isocast-ui"
            picker.write_bytes(
                b'#!/bin/sh\n'
                b'if [ "$#" -ne 1 ] || [ "$1" != --x11-pick ]; then exit 2; fi\n'
                b'exec "${0%/*}/hwprobe" --x11-pick\n'
            )
            picker.chmod(0o755)
        for name in names:
            shutil.copy(binary / (name + SUFFIX), stage)
        for name in ["LICENSE-MIT", "LICENSE-APACHE", "THIRD_PARTY_NOTICES"]:
            shutil.copyfile(ROOT / name, stage / name)
        toolchain = opts.licenses.resolve()
        for name in ["LICENSE", "THIRD-PARTY-NOTICES.md", "UNICODE-LICENSE.txt"]:
            shutil.copyfile(toolchain / name, stage / ("BLOOD-" + name))
        shutil.copyfile(HERE / "README.md", stage / "README.md")
        shutil.copyfile(ROOT / "website/public/media/solstice-loop.mp4", stage / "clip.mp4")
        # GPU-free smoke for the very same parser and clip shipped in the kit.
        checked = sp.check_output([stage / ("isocast-take-qa" + SUFFIX), "inspect",
                                   stage / "clip.mp4", "--json"], timeout=20)
        if not json.loads(checked)["ok"]:
            raise ValueError("bundled movie failed inspection")
        (stage / "COMMIT").write_bytes((opts.commit + "\n").encode("ascii"))
        ext = "zip" if WIN else "tar.gz"
        archive = temp / ("kit." + ext)
        files = sorted(p for p in stage.rglob("*") if p.is_file())
        if WIN:
            with zipfile.ZipFile(archive, "w", compression=zipfile.ZIP_DEFLATED) as z:
                for f in files:
                    z.write(f, f.relative_to(stage).as_posix())
        else:
            with tarfile.open(archive, "w:gz") as tar:
                for f in files:
                    tar.add(f, f.relative_to(stage).as_posix())
        # A repeated build of the same SHA may differ (signatures, timestamps).
        # Never replace bytes referenced by a launcher already in circulation.
        name = f"isocast-hwtest-{target}-{opts.commit}-{sha(archive)[:16]}.{ext}"
        shutil.copyfile(archive, opts.out / name)
        print(name, sha(archive))


def render(folder, commit, base=EDGE, single=None):
    pins = {"BASE": base, "COMMIT": commit}
    for target in TARGETS:
        if single and target != single:
            pins[target] = pins[target + "-sha"] = "unused"
            continue
        ext = "zip" if target == "windows-x64" else "tar.gz"
        prefix = f"isocast-hwtest-{target}-{commit}-"
        archive, = folder.glob(f"{prefix}*.{ext}")
        digest = sha(archive)
        if archive.name != f"{prefix}{digest[:16]}.{ext}":
            raise ValueError("archive name or digest mismatch")
        pins[target], pins[target + "-sha"] = archive.name, digest
    for script in ("hwtest.ps1", "hwtest.sh"):
        if single and (script.endswith(".ps1") != WIN):
            continue
        data = (HERE / script).read_text("ascii")
        for key, value in pins.items():
            data = data.replace("@" + key + "@", value)
        if re.search(r"@[A-Za-z0-9_-]+@", data):
            raise ValueError("unexpanded launcher placeholder")
        (folder / script).write_bytes(data.encode("ascii"))


def smoke(opts):
    # Download and verify the actual archive. Do not require a physical GPU
    # or device permissions on hosted runners.
    with tempfile.TemporaryDirectory() as tmp:
        folder = Path(tmp)
        archive, = opts.out.glob(f"isocast-hwtest-{host()}-{opts.commit}-*")
        shutil.copyfile(archive, folder / archive.name)
        handler = functools.partial(http.server.SimpleHTTPRequestHandler, directory=str(folder))
        with http.server.ThreadingHTTPServer(("127.0.0.1", 0), handler) as server:
            base = f"http://127.0.0.1:{server.server_port}"
            render(folder, opts.commit, base, host())
            threading.Thread(target=server.serve_forever, daemon=True).start()
            try:
                if WIN:
                    cmd = ["powershell.exe", "-NoProfile", "-NonInteractive", "-Command",
                           f"$ErrorActionPreference='Stop'; & ([scriptblock]::Create((irm '{base}/hwtest.ps1'))) --only doctor"]
                else:
                    cmd = ["sh", "-c", f"curl -q -fsSL '{base}/hwtest.sh' | sh -s -- --only doctor"]
                env = {k: v for k, v in os.environ.items() if k.lower() != "psmodulepath"}
                commands = [cmd]
                if WIN and shutil.which("pwsh.exe"):
                    commands.append(["pwsh.exe", *cmd[1:]])
                for launch in commands:
                    report = folder / "isocast-hwtest.md"
                    report.unlink(missing_ok=True)
                    result = sp.run(launch, cwd=folder, env=env, timeout=180, stdout=sp.PIPE,
                                    stderr=sp.STDOUT, encoding="utf-8", errors="replace")
                    print(result.stdout, end="")
                    md = report.read_text("utf-8") if report.exists() else ""
                    if result.returncode or opts.commit not in md or "| doctor | PASS |" not in md:
                        raise RuntimeError(f"{launch[0]} exited {result.returncode}; expected doctor PASS "
                                           f"for {opts.commit}\n{result.stdout[-3000:]}")
            finally:
                server.shutdown()


if __name__ == "__main__":
    cli = argparse.ArgumentParser()
    cli.add_argument("action", choices=("pack", "smoke", "render"))
    cli.add_argument("out", type=Path)
    cli.add_argument("--commit", default=os.environ.get("ISOCAST_BUILD_COMMIT", ""))
    cli.add_argument("--bin", type=Path)
    cli.add_argument("--blood", type=Path)
    cli.add_argument("--licenses", type=Path)
    options = cli.parse_args()
    if not re.fullmatch("[0-9a-f]{40}", options.commit):
        cli.error("expected a full commit SHA")
    options.out.mkdir(parents=True, exist_ok=True)
    if options.action == "render":
        render(options.out, options.commit)
    elif options.action == "pack":
        pack(options)
    else:
        try:
            smoke(options)
        except Exception as error:
            tail = str(error)
            if isinstance(error, sp.TimeoutExpired) and error.output:
                tail += "\n" + error.output[-3000:].decode("utf-8", errors="replace")
            if os.environ.get("GITHUB_ACTIONS"):
                escaped = tail[-3500:].replace("%", "%25").replace("\r", "%0D").replace("\n", "%0A")
                print(f"::error::Hardware test smoke failed: {escaped}", flush=True)
            raise
