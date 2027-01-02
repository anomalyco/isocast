"""Build-time only. The downloaded kit needs neither Python nor a compiler."""
import argparse
import functools
import hashlib
import http.server
import json
import os
from pathlib import Path
import platform
import plistlib
import re
import shutil
import subprocess as sp
import sys
import tarfile
import tempfile
import threading
import urllib.request
import zipfile

HERE = Path(__file__).resolve().parent
ROOT = HERE.parents[1]
EDGE = "https://github.com/anomalyco/isocast/releases/download/edge"
TARGETS = ("macos-arm64", "linux-x86_64", "linux-aarch64", "windows-x64")
WIN = sys.platform == "win32"
SUFFIX = ".exe" if WIN else ""
REQUIRED_FONTS = (
    "MonaSans-Regular.ttf", "MonaSans-Light.ttf", "MonaSans-Medium.ttf",
    "MonaSans-SemiBold.ttf", "HubotSans-Medium.ttf", "MartianMono-ExtraLight.ttf",
)
WGPU_LICENSE_URL = "https://raw.githubusercontent.com/gfx-rs/wgpu-native/v29.0.1.1/LICENSE.MIT"
WGPU_LICENSE_SHA = "c7fea58d1cfe49634cd92e54fc10a9d871f4b275321a4cd8c09e449122caaeb4"
MAC_APP_ID = "dev.isocast.hwtest.app"
MAC_ENGINE_ID = "dev.isocast.hwtest.engine"
MAC_USAGE = {
    "NSCameraUsageDescription": "Isocast records cameras and capture cards into your scenes and recordings.",
    "NSMicrophoneUsageDescription": "Isocast records microphones and audio interfaces into your scenes and recordings.",
    "NSScreenCaptureUsageDescription": "Isocast captures the displays, windows and desktop audio you select for scenes and recordings.",
    "NSAudioCaptureUsageDescription": "Isocast records the system or app audio you choose for your scenes and recordings.",
    "NSLocalNetworkUsageDescription": "Isocast streams to servers on your local network, such as an RTMP server on another computer.",
    "NSBonjourServices": ["_isocast._tcp"],
}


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


def workspace_version():
    text = (ROOT / "Cargo.toml").read_text("utf-8")
    m = re.search(r'(?ms)^\[workspace\.package\].*?^version\s*=\s*"([^"]+)"', text)
    if not m:
        raise ValueError("cannot read workspace version from Cargo.toml")
    return m.group(1)


def write_archive(stage, temp, prefix, out_dir):
    ext = "zip" if WIN else "tar.gz"
    archive = temp / ("pkg." + ext)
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
    digest = sha(archive)
    name = f"{prefix}-{digest[:16]}.{ext}"
    shutil.copyfile(archive, out_dir / name)
    print(name, digest)
    return name, digest


def copy_fonts(binary, dest):
    src = binary / "fonts"
    if not all((src / f).is_file() and (src / f).stat().st_size > 0 for f in REQUIRED_FONTS):
        src = ROOT / "assets/fonts"
    missing = [f for f in REQUIRED_FONTS if not ((src / f).is_file() and (src / f).stat().st_size > 0)]
    if missing:
        raise ValueError(f"missing bundled fonts in {src}: {', '.join(missing)}")
    dest.mkdir(parents=True, exist_ok=True)
    for item in sorted(src.iterdir()):
        if item.is_file() and (item.suffix == ".ttf" or item.name.startswith("LICENSE-")):
            shutil.copyfile(item, dest / item.name)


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


def check_daemon_identity(binary, commit):
    daemon = binary / ("isocastd-blood" + SUFFIX)
    identity = json.loads(sp.check_output([daemon, "--build-identity"], timeout=15))
    if identity["commit"] != commit:
        raise ValueError("daemon identity does not match the requested revision")
    return daemon


def pack(opts):
    target = host()
    binary = opts.bin.resolve()
    check_daemon_identity(binary, opts.commit)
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
        fonts = stage / "fonts"
        fonts.mkdir()
        for name in [
            "MonaSans-Regular.ttf", "MonaSans-Light.ttf", "MonaSans-Medium.ttf",
            "MonaSans-SemiBold.ttf", "HubotSans-Medium.ttf", "MartianMono-ExtraLight.ttf",
            "LICENSE-mona-sans", "LICENSE-hubot-sans", "LICENSE-martian-mono",
        ]:
            shutil.copyfile(ROOT / "assets/fonts" / name, fonts / name)
        # GPU-free smoke for the very same parser and clip shipped in the kit.
        checked = sp.check_output([stage / ("isocast-take-qa" + SUFFIX), "inspect",
                                   stage / "clip.mp4", "--json"], timeout=20)
        if not json.loads(checked)["ok"]:
            raise ValueError("bundled movie failed inspection")
        (stage / "COMMIT").write_bytes((opts.commit + "\n").encode("ascii"))
        write_archive(stage, temp, f"isocast-hwtest-{target}-{opts.commit}", opts.out)


def stage_mac_app(binary, daemon, stage):
    # Matches scripts/release.sh's nested bundle layout, with distinct bundle
    # IDs, ad-hoc hardened runtime + camera/mic entitlements, and no Sparkle
    # updater or CMIO camera system extension.
    version = workspace_version()
    app = stage / "Isocast Hands-On.app"
    engine = app / "Contents/Helpers/Isocast Engine.app"
    for d in (app / "Contents/MacOS", app / "Contents/Helpers", app / "Contents/Resources",
              engine / "Contents/MacOS", engine / "Contents/Helpers", engine / "Contents/Resources"):
        d.mkdir(parents=True, exist_ok=True)
    ui_dst = app / "Contents/MacOS/isocast-ui"
    proj_dst = app / "Contents/Helpers/isocast-projector"
    eng_dst = engine / "Contents/MacOS/isocastd"
    web_dst = engine / "Contents/Helpers/isocast-browser"
    shutil.copy(binary / "isocast-ui-blood", ui_dst)
    shutil.copy(binary / "isocast-projector", proj_dst)
    shutil.copy(daemon, eng_dst)
    shutil.copy(binary / "isocast-browser", web_dst)
    for exe_path in (ui_dst, proj_dst, eng_dst, web_dst):
        exe_path.chmod(0o755)
    for src_plist, dst_bundle, ident, label, exe_name in (
        (ROOT / "crates/isocast-rune/Info.plist", app, MAC_APP_ID, "Isocast Hands-On", "isocast-ui"),
        (ROOT / "crates/isocast-daemon/Info.plist", engine, MAC_ENGINE_ID, "Isocast Hands-On Engine", "isocastd"),
    ):
        p = plistlib.loads(src_plist.read_bytes())
        p.pop("NSSystemExtensionUsageDescription", None)
        for key in ("SUFeedURL", "SUPublicEDKey", "SUEnableAutomaticChecks",
                    "CFBundleIconFile", "CFBundleIconName"):
            p.pop(key, None)
        p.update(MAC_USAGE)
        p.update(
            CFBundleIdentifier=ident, CFBundleName=label, CFBundleDisplayName=label,
            CFBundleExecutable=exe_name, CFBundleShortVersionString=version,
            CFBundleVersion="1", LSMinimumSystemVersion="14.4",
            LSArchitecturePriority=["arm64"],
        )
        if ident == MAC_APP_ID:
            # Only a LaunchServices relaunch sees this; the app then exits.
            p["LSEnvironment"] = {"ISOCAST_HWTEST_RELAUNCH": "1"}
        (dst_bundle / "Contents/Info.plist").write_bytes(plistlib.dumps(p))
    # Omit assets/Isocast.icon: Icon Composer bundles require Xcode 26 on
    # macOS 26, whereas hwtest.yml builds on macos-15.
    copy_fonts(binary, app / "Contents/Resources/fonts")
    for name in ("LICENSE-MIT", "LICENSE-APACHE", "THIRD_PARTY_NOTICES"):
        shutil.copyfile(ROOT / name, app / "Contents/Resources" / name)
    sign = ["codesign", "--force", "--sign", "-", "--timestamp=none", "--options", "runtime"]
    ent = str(ROOT / "scripts/release-app-entitlements.plist")
    sp.run([*sign, str(web_dst)], check=True)
    sp.run([*sign, str(proj_dst)], check=True)
    sp.run([*sign, "--entitlements", ent, str(engine)], check=True)
    sp.run([*sign, "--entitlements", ent, str(app)], check=True)
    sp.run(["codesign", "--verify", "--deep", "--strict", str(app)], check=True)


def pack_app(opts):
    target = host()
    binary = opts.bin.resolve()
    daemon = check_daemon_identity(binary, opts.commit)
    with tempfile.TemporaryDirectory() as scratch:
        temp = Path(scratch)
        stage = temp / "app"
        stage.mkdir()
        if target == "macos-arm64":
            stage_mac_app(binary, daemon, stage)
        elif target.startswith("linux"):
            for src_name, dst_name in (
                ("isocast-ui-blood", "isocast-ui"),
                ("isocast-projector", "isocast-projector"),
                ("isocast-browser", "isocast-browser"),
            ):
                dst = stage / dst_name
                shutil.copy(binary / src_name, dst)
                dst.chmod(0o755)
            copy_fonts(binary, stage / "fonts")
            notice = stage / "fonts/LICENSE-wgpu-native"
            existing = binary / "LICENSE-wgpu-native"
            if existing.is_file():
                shutil.copyfile(existing, notice)
            else:
                sp.run(["curl", "-q", "--proto", "=https", "-fsSL", "--retry", "3",
                        "--max-time", "120", "-o", notice, WGPU_LICENSE_URL], check=True)
            if sha(notice) != WGPU_LICENSE_SHA:
                raise ValueError("LICENSE-wgpu-native checksum mismatch")
        else:
            for src_name, dst_name in (
                ("isocast-ui-blood.exe", "isocast-ui.exe"),
                ("isocast-projector.exe", "isocast-projector.exe"),
                ("isocast-browser.exe", "isocast-browser.exe"),
            ):
                shutil.copy(binary / src_name, stage / dst_name)
            copy_fonts(binary, stage / "fonts")
            for name in ("dxcompiler.dll", "dxil.dll", "DXC-LICENSE-LLVM.txt"):
                src = binary / name
                if not src.is_file():
                    raise ValueError(f"missing staged DXC runtime file: {src} (run scripts/windows/stage-dxc.ps1)")
                shutil.copyfile(src, stage / name)
            if opts.crt:
                crt_dir = opts.crt.resolve()
                dlls = sorted(crt_dir.glob("*.dll"))
                if not dlls:
                    raise ValueError(f"no CRT DLLs found in {crt_dir}")
                for dll in dlls:
                    shutil.copyfile(dll, stage / dll.name)
            shutil.copyfile(ROOT / "blood/apps/isocast-browser-win/LICENSE-WebView2", stage / "LICENSE-WebView2")
            shutil.copyfile(ROOT / "blood/apps/isocastd-win/LICENSE-libopus", stage / "LICENSE-libopus")
        for name in ("LICENSE-MIT", "LICENSE-APACHE", "THIRD_PARTY_NOTICES"):
            shutil.copyfile(ROOT / name, stage / name)
        shutil.copyfile(HERE / "handson.html", stage / "handson.html")
        (stage / "COMMIT").write_bytes((opts.commit + "\n").encode("ascii"))
        for item in stage.rglob("*"):
            low = item.name.lower()
            if "openh264" in low or "sparkle" in low or low.endswith(".systemextension"):
                raise ValueError(f"forbidden file in hands-on archive: {item}")
        write_archive(stage, temp, f"isocast-hwtest-app-{target}-{opts.commit}", opts.out)


def find_verified(folder, prefix, ext):
    archive, = folder.glob(f"{prefix}*.{ext}")
    digest = sha(archive)
    if archive.name != f"{prefix}{digest[:16]}.{ext}":
        raise ValueError("archive name or digest mismatch")
    return archive, digest


def render(folder, commit, base=EDGE, single=None, require_app=True):
    pins = {"BASE": base, "COMMIT": commit}
    for target in TARGETS:
        if single and target != single:
            pins[target] = pins[target + "-sha"] = "unused"
            pins[target + "-app"] = pins[target + "-app-sha"] = "unused"
            continue
        ext = "zip" if target == "windows-x64" else "tar.gz"
        archive, digest = find_verified(folder, f"isocast-hwtest-{target}-{commit}-", ext)
        pins[target], pins[target + "-sha"] = archive.name, digest
        app_prefix = f"isocast-hwtest-app-{target}-{commit}-"
        if require_app or list(folder.glob(f"{app_prefix}*.{ext}")):
            app_arc, app_digest = find_verified(folder, app_prefix, ext)
            pins[target + "-app"], pins[target + "-app-sha"] = app_arc.name, app_digest
        else:
            pins[target + "-app"] = pins[target + "-app-sha"] = "unused"
    for script in ("hwtest.ps1", "hwtest.sh"):
        if single and (script.endswith(".ps1") != WIN):
            continue
        data = (HERE / script).read_text("ascii")
        for key, value in pins.items():
            data = data.replace("@" + key + "@", value)
        if re.search(r"@[A-Za-z0-9_-]+@", data):
            raise ValueError("unexpanded launcher placeholder")
        (folder / script).write_bytes(data.encode("ascii"))


def run_headless(cmd, env):
    res = sp.run(cmd, env=env, stdin=sp.DEVNULL, stdout=sp.PIPE, stderr=sp.STDOUT,
                 encoding="utf-8", errors="replace", timeout=30)
    if res.returncode != 0:
        raise RuntimeError(f"{cmd} exited {res.returncode}:\n{res.stdout[-1500:]}")
    return res.stdout


def smoke_app(base, app_archive, app_digest, commit, work, env):
    target = host()
    downloaded = work / app_archive.name
    with urllib.request.urlopen(f"{base}/{app_archive.name}", timeout=60) as resp:
        downloaded.write_bytes(resp.read())
    if sha(downloaded) != app_digest:
        raise ValueError("downloaded app archive checksum mismatch")
    app_dir = work / "app"
    app_dir.mkdir()
    if WIN:
        with zipfile.ZipFile(downloaded) as z:
            z.extractall(app_dir)
    else:
        with tarfile.open(downloaded) as tar:
            tar.extractall(app_dir, filter="data")
    if (app_dir / "COMMIT").read_text("ascii").strip() != commit:
        raise ValueError("app archive COMMIT mismatch")
    if not (app_dir / "handson.html").is_file():
        raise ValueError("app archive missing handson.html")
    for item in app_dir.rglob("*"):
        low = item.name.lower()
        if "openh264" in low or "sparkle" in low or low.endswith(".systemextension"):
            raise ValueError(f"forbidden file in app archive: {item}")
    if target == "macos-arm64":
        bundle = app_dir / "Isocast Hands-On.app"
        engine = bundle / "Contents/Helpers/Isocast Engine.app"
        run_headless(["codesign", "--verify", "--deep", "--strict", str(bundle)], env)
        for b, want_id in ((bundle, MAC_APP_ID), (engine, MAC_ENGINE_ID)):
            info = plistlib.loads((b / "Contents/Info.plist").read_bytes())
            if info.get("CFBundleIdentifier") != want_id:
                raise ValueError(f"unexpected bundle id in {b}: {info.get('CFBundleIdentifier')}")
            for key in ("NSCameraUsageDescription", "NSMicrophoneUsageDescription",
                        "NSScreenCaptureUsageDescription", "NSAudioCaptureUsageDescription"):
                if not info.get(key):
                    raise ValueError(f"missing {key} in {b}")
            ent_xml = sp.check_output(["codesign", "-d", "--entitlements", "-", "--xml", str(b)],
                                      stderr=sp.DEVNULL, timeout=15)
            ent = plistlib.loads(ent_xml)
            for key in ("com.apple.security.device.camera", "com.apple.security.device.audio-input"):
                if ent.get(key) is not True:
                    raise ValueError(f"missing entitlement {key} in {b}")
        eng_id = json.loads(run_headless([str(engine / "Contents/MacOS/isocastd"), "--build-identity"], env))
        if eng_id.get("commit") != commit:
            raise ValueError("bundled macOS engine commit mismatch")
        bare = {k: v for k, v in env.items() if k not in ("ISOCAST_HWTEST", "ISOCAST_HANDSON_DIR")}
        bare.update(ISOCAST_SOCKET=str(work / "bare.sock"), ISOCAST_SETUP=str(work / "bare.toml"),
                    ISOCAST_LOG_DIR=str(work / "bare.logs"), ISOCAST_LAYOUTS=str(work / "bare.layouts"),
                    ISOCAST_SECRET_STORE="file")
        run_headless([str(engine / "Contents/MacOS/isocastd")], bare)
        ui = bundle / "Contents/MacOS/isocast-ui"
        run_headless([str(ui)], {**bare, "ISOCAST_HWTEST_RELAUNCH": "1"})
        proj = bundle / "Contents/Helpers/isocast-projector"
        web = engine / "Contents/Helpers/isocast-browser"
        fonts = bundle / "Contents/Resources/fonts"
    else:
        ui = app_dir / ("isocast-ui" + SUFFIX)
        proj = app_dir / ("isocast-projector" + SUFFIX)
        web = app_dir / ("isocast-browser" + SUFFIX)
        fonts = app_dir / "fonts"
    for f in REQUIRED_FONTS:
        if not (fonts / f).is_file() or (fonts / f).stat().st_size == 0:
            raise ValueError(f"app archive missing font {f}")
    if target.startswith("linux"):
        if not (fonts / "LICENSE-wgpu-native").is_file():
            raise ValueError("app archive missing LICENSE-wgpu-native")
        for b in (ui, proj, web):
            libs = run_headless(["ldd", "-r", str(b)], env)
            if re.search(r"not found|undefined symbol|libwgpu_native", libs):
                raise RuntimeError(f"bad dynamic linkage for {b.name}:\n{libs[-1500:]}")
        run_env = {**env, "LD_BIND_NOW": "1", "ISOCAST_FONTS": str(fonts)}
        web_out = run_headless([str(web), "--sandbox-status"], run_env)
        if "sandbox" not in web_out:
            raise ValueError(f"unexpected browser sandbox status: {web_out!r}")
    else:
        run_env = {**env, "ISOCAST_FONTS": str(fonts)}
        if WIN:
            for name in ("dxcompiler.dll", "dxil.dll", "DXC-LICENSE-LLVM.txt",
                         "LICENSE-WebView2", "LICENSE-libopus"):
                if not (app_dir / name).is_file():
                    raise ValueError(f"app archive missing {name}")
        web_out = run_headless([str(web), "--version"], run_env)
        if "isocast-browser" not in web_out:
            raise ValueError(f"unexpected browser version: {web_out!r}")
    ui_out = run_headless([str(ui), "--version"], run_env)
    if not re.search(r"isocast-ui \S+ \(blood\)", ui_out):
        raise ValueError(f"unexpected app version: {ui_out!r}")
    proj_out = run_headless([str(proj), "--version"], run_env)
    if "isocast-projector" not in proj_out:
        raise ValueError(f"unexpected projector version: {proj_out!r}")
    print(f"app smoke ok: {ui_out.strip()} | {proj_out.strip()} | {web_out.strip()}")


def smoke(opts):
    # Download and verify the actual archive. Do not require a physical GPU
    # or device permissions on hosted runners.
    with tempfile.TemporaryDirectory() as tmp:
        folder = Path(tmp)
        target = host()
        ext = "zip" if WIN else "tar.gz"
        archive, _ = find_verified(opts.out, f"isocast-hwtest-{target}-{opts.commit}-", ext)
        shutil.copyfile(archive, folder / archive.name)
        app_matches = list(opts.out.glob(f"isocast-hwtest-app-{target}-{opts.commit}-*.{ext}"))
        app_archive = app_digest = None
        if app_matches:
            app_archive, app_digest = find_verified(opts.out, f"isocast-hwtest-app-{target}-{opts.commit}-", ext)
            shutil.copyfile(app_archive, folder / app_archive.name)
        elif not opts.no_app:
            raise ValueError(f"missing hands-on app archive for {target} {opts.commit}")
        seen = []

        class RecordingHandler(http.server.SimpleHTTPRequestHandler):
            def do_GET(self):
                seen.append(self.path)
                super().do_GET()

        handler = functools.partial(RecordingHandler, directory=str(folder))
        with http.server.ThreadingHTTPServer(("127.0.0.1", 0), handler) as server:
            base = f"http://127.0.0.1:{server.server_port}"
            render(folder, opts.commit, base, target, require_app=app_archive is not None)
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
                if app_archive and any(app_archive.name in p for p in seen):
                    raise RuntimeError("default kit run unexpectedly downloaded the hands-on app archive")
                # Check CLI version in a cutover-safe way (isocast-ctl or isocast).
                kit_check = folder / "kit-check"
                kit_check.mkdir()
                if WIN:
                    with zipfile.ZipFile(archive) as z:
                        z.extract("isocast-ctl.exe", kit_check)
                else:
                    with tarfile.open(archive) as tar:
                        tar.extract("isocast-ctl", kit_check, filter="data")
                cli_out = run_headless([str(kit_check / ("isocast-ctl" + SUFFIX)), "--version"], env)
                if not re.match(r"^isocast(?:-ctl)? \d+\.\d+\.\d+", cli_out.strip()):
                    raise ValueError(f"unexpected CLI version: {cli_out!r}")
                if app_archive:
                    app_work = folder / "app-smoke"
                    app_work.mkdir()
                    smoke_app(base, app_archive, app_digest, opts.commit, app_work, env)
            finally:
                server.shutdown()


if __name__ == "__main__":
    cli = argparse.ArgumentParser()
    cli.add_argument("action", choices=("pack", "pack-app", "smoke", "render"))
    cli.add_argument("out", type=Path)
    cli.add_argument("--commit", default=os.environ.get("ISOCAST_BUILD_COMMIT", ""))
    cli.add_argument("--bin", type=Path)
    cli.add_argument("--blood", type=Path)
    cli.add_argument("--licenses", type=Path)
    cli.add_argument("--crt", type=Path)
    cli.add_argument("--no-app", action="store_true")
    options = cli.parse_args()
    if not re.fullmatch("[0-9a-f]{40}", options.commit):
        cli.error("expected a full commit SHA")
    options.out.mkdir(parents=True, exist_ok=True)
    if options.action == "render":
        render(options.out, options.commit)
    elif options.action == "pack":
        pack(options)
    elif options.action == "pack-app":
        pack_app(options)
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
