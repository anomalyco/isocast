#!/usr/bin/env python3
"""release-finalize.py never touches another platform's release assets (a fake
GitHub, no calls). Run by scripts/gate.sh and by the Windows workflow."""
import importlib.util, json
from pathlib import Path
spec = importlib.util.spec_from_file_location("release", Path(__file__).resolve().parents[1] / "release-finalize.py")
release = importlib.util.module_from_spec(spec)
spec.loader.exec_module(release)
assert release.release_title("0.0.19") == "Isocast 0.0.19 Alpha"
assert release.release_title("0.10.0") == "Isocast 0.10.0 Alpha"
assert release.release_title("1.0.0") == "Isocast 1.0.0"
assert release.release_title("10.0.0") == "Isocast 10.0.0"
import hashlib, os, tempfile
mac = {"Isocast-1.2.3-arm64.dmg", "Isocast-1.2.3-arm64.dmg.sha256", "appcast.xml"}
windows = release.windows_asset_names("1.2.3")
win_unsigned = release.windows_unsigned_asset_names("1.2.3")
win_legacy = release.windows_legacy_unsigned_asset_names("1.2.3")
win_exe = "Isocast-1.2.3-windows-x64-setup.exe"
win_zip = "Isocast-1.2.3-windows-x64-portable.zip"
linux = {"SHA256SUMS", *release.linux_packages("1.2.3")}
current = {}
def read_only(*args, **kwargs):
    assert args[:2] == ("gh", "api") and "--method" not in args
    return json.dumps(current)
release.command = read_only
for names, accepted in [(mac, True), (mac | windows, True), (mac | win_unsigned, True),
                        (mac | linux, True), (mac | linux | windows, True),
                        (mac | linux | win_unsigned, True),
                        (mac | linux | win_legacy, True),
                        (mac | win_legacy | {win_zip}, False),
                        (mac | (linux - {"SHA256SUMS"}), False),
                        (mac | {"SHA256SUMS"}, False),
                        (mac | {win_exe}, False),
                        (mac | {win_exe + ".sha256"}, False),
                        (mac | win_unsigned | {"appcast-windows.xml"}, False),
                        (mac | {"appcast-windows.xml"}, False),
                        (mac | windows | {"unexpected.exe"}, False)]:
    current = {"tag_name": "v1.2.3", "draft": False,
               "assets": [{"name": name} for name in names]}
    try:
        _, assets = release.published_release("v1.2.3", mac, allow_windows=True)
    except ValueError:
        assert not accepted
    else:
        assert accepted and set(assets) == names
def forbidden(*args, **kwargs):
    raise AssertionError("draft replacement must stop before signing or writing")
release.command = forbidden
release.appcast = forbidden
release.release_notes = lambda version: "Qualification notes"
for win_set in (windows, win_unsigned):
    release.all_releases = lambda s=win_set: [{"tag_name": "v1.2.3", "draft": True,
                                    "assets": [{"name": name} for name in mac | s]}]
    try:
        release.draft_release(Path("unused"), {"version": "1.2.3"}, [], replace=True)
    except ValueError as error:
        assert "Windows assets" in str(error)
    else:
        raise AssertionError("Mac-only replacement accepted a Windows draft")
with tempfile.TemporaryDirectory() as tmp:
    art = Path(tmp) / "art"
    out = Path(tmp) / "out"
    art.mkdir()
    exe_bytes = b"fake-unsigned-windows-installer"
    digest = hashlib.sha256(exe_bytes).hexdigest()
    zip_bytes = b"fake-unsigned-windows-portable"
    zip_digest = hashlib.sha256(zip_bytes).hexdigest()
    (art / win_exe).write_bytes(exe_bytes)
    (art / (win_exe + ".sha256")).write_text(f"{digest}  {win_exe}\n", encoding="ascii")
    os.environ["ISOCAST_WINDOWS_ARTIFACTS"] = str(art)
    # Missing portable zip must be rejected before any GitHub call.
    try:
        release.attach_windows(out, "1.2.3", dry_run=True)
    except ValueError as error:
        assert "incomplete" in str(error)
    else:
        raise AssertionError("attach_windows accepted missing portable zip")
    (art / win_zip).write_bytes(zip_bytes)
    (art / (win_zip + ".sha256")).write_text("0" * 64 + f"  {win_zip}\n", encoding="ascii")
    try:
        release.attach_windows(out, "1.2.3", dry_run=True)
    except ValueError as error:
        assert "does not match" in str(error)
    else:
        raise AssertionError("attach_windows accepted a bad portable checksum")
    (art / (win_zip + ".sha256")).write_text(f"{zip_digest}  {win_zip}\n", encoding="ascii")
    release.attach_windows(out, "1.2.3", dry_run=True)
    # Corrupt checksum must be rejected before any GitHub call.
    (art / (win_exe + ".sha256")).write_text("0" * 64 + f"  {win_exe}\n", encoding="ascii")
    try:
        release.attach_windows(out, "1.2.3", dry_run=True)
    except ValueError as error:
        assert "does not match" in str(error)
    else:
        raise AssertionError("attach_windows accepted a bad checksum")
    (art / (win_exe + ".sha256")).write_text(f"{digest}  {win_exe}\n", encoding="ascii")
    # Mock full attachment to a Mac+Linux draft and verify idempotent body update.
    draft_state = {
        "id": 42, "tag_name": "v1.2.3", "draft": True,
        "body": "Release notes\n\n**Full Changelog**: https://example.test",
        "assets": [{"id": i, "name": n, "size": 10 + i, "digest": f"sha256:{i:064x}"}
                   for i, n in enumerate(sorted(mac | linux), start=1)],
    }
    release.all_releases = lambda: [draft_state]
    def fake_gh(*args, **kwargs):
        if args[:3] == ("gh", "api", "repos/anomalyco/isocast/releases/42"):
            return json.dumps(draft_state)
        if args[:3] == ("gh", "release", "upload"):
            p = Path(args[4])
            raw = p.read_bytes()
            entry = {"id": 100 + len(draft_state["assets"]), "name": p.name,
                     "size": len(raw), "digest": "sha256:" + hashlib.sha256(raw).hexdigest()}
            draft_state["assets"] = [a for a in draft_state["assets"] if a["name"] != p.name] + [entry]
            return ""
        if args[:5] == ("gh", "api", "--method", "PATCH", "repos/anomalyco/isocast/releases/42"):
            if args[5:] == ("-f", "tag_name=v1.2.3", "-F", "draft=true", "-F", "prerelease=true",
                            "-f", "name=NOT READY: Isocast 1.2.3"):
                draft_state.update(draft=True, prerelease=True, name="NOT READY: Isocast 1.2.3")
                return json.dumps(draft_state)
            assert args[5:8] == ("-f", "tag_name=v1.2.3", "-f") and args[8].startswith("body=")
            draft_state["body"] = args[8].removeprefix("body=")
            return json.dumps(draft_state)
        raise AssertionError(f"unexpected gh call: {args}")
    release.command = fake_gh
    draft_state.update(prerelease=False, name="Isocast 1.2.3")
    release.attach_windows(out, "1.2.3", dry_run=False)
    assert draft_state["prerelease"] is True and draft_state["name"].startswith(release.HOLD)
    assert win_unsigned <= {a["name"] for a in draft_state["assets"]}
    assert "**Windows install (unsigned)**" in draft_state["body"]
    assert "More info -> Run anyway" in draft_state["body"]
    assert draft_state["body"].index("**Windows install (unsigned)**") < draft_state["body"].index("**Full Changelog**")
    # Running again is idempotent (no duplicate heading).
    body_before = draft_state["body"]
    release.attach_windows(out, "1.2.3", dry_run=False)
    assert draft_state["body"] == body_before
    # Refuses to overwrite a draft that already has signed Windows assets.
    draft_state["assets"].append({"id": 999, "name": "appcast-windows.xml", "size": 5, "digest": "sha256:" + "a" * 64})
    try:
        release.attach_windows(out, "1.2.3", dry_run=False)
    except ValueError as error:
        assert "signed/unknown Windows assets" in str(error)
    else:
        raise AssertionError("attach_windows allowed clobbering signed Windows assets")
    # attach_linux also accepts a draft that already carries unsigned Windows assets.
    lroot = Path(tmp) / "linux_art"
    for name, relpath in release.linux_packages("1.2.3").items():
        p = lroot / relpath
        p.parent.mkdir(parents=True, exist_ok=True)
        p.write_bytes(f"pkg-{name}".encode())
    os.environ["ISOCAST_LINUX_ARTIFACTS"] = str(lroot)
    draft_state["assets"] = [
        {"id": i, "name": n, "size": 10 + i, "digest": f"sha256:{i:064x}"}
        for i, n in enumerate(sorted(mac | win_unsigned), start=1)
    ]
    draft_state["body"] = "Release notes\n\n**Windows install (unsigned)**\n\nWin note\n\n**Full Changelog**: https://example.test"
    draft_state.update(prerelease=False, name="Isocast 1.2.3")
    release.attach_linux(out, "1.2.3", dry_run=False)
    sums = (out / "linux/SHA256SUMS").read_bytes()
    assert b"\r" not in sums and sums.count(b"\n") == len(release.linux_packages("1.2.3"))
    assert draft_state["prerelease"] is True and draft_state["name"].startswith(release.HOLD)
    assert linux <= {a["name"] for a in draft_state["assets"]}
    assert win_unsigned <= {a["name"] for a in draft_state["assets"]}
    assert "**Linux install and update**" in draft_state["body"]
    assert "**Windows install (unsigned)**" in draft_state["body"]
print("Mac-only/signed/unsigned Windows sets and attachment checks passed")

# A draft is held until its checks passed: only --mark-ready, for the tag's own
# commit and with every package attached, makes it publishable.
commit = "a" * 40
patched = []


def ready_gh(*args, **kwargs):
    if args[:2] == ("gh", "api") and "commits/refs/tags/" in args[2]:
        return json.dumps({"sha": commit})
    assert args[:5] == ("gh", "api", "--method", "PATCH", "repos/anomalyco/isocast/releases/42"), args
    patched.append(args)
    held.update(prerelease=False, name="Isocast 1.2.3")
    return ""


release.command = ready_gh
held = {"id": 42, "tag_name": "v1.2.3", "draft": True, "prerelease": True, "name": "NOT READY: Isocast 1.2.3",
        "html_url": "https://example.test", "assets": []}
release.all_releases = lambda: [held]
for names, sha, draft, why in [(mac | linux | win_unsigned, "b" * 40, True, "not the checked"),
                               (mac | linux | win_unsigned, commit, False, "missing or published"),
                               (mac | win_unsigned, commit, True, "incomplete"), (mac | linux, commit, True, "incomplete"),
                               (mac | linux | win_legacy, commit, True, "incomplete"),
                               (mac | linux | win_unsigned | {"stray.exe"}, commit, True, "incomplete")]:
    held.update(draft=draft, assets=[{"name": name} for name in names])
    try:
        release.mark_ready("1.2.3", sha)
    except ValueError as error:
        assert why in str(error), error
    else:
        raise AssertionError(f"marked ready despite: {why}")
assert not patched and held["prerelease"]
held.update(draft=True, assets=[{"name": name} for name in mac | linux | win_unsigned])
release.mark_ready("1.2.3", commit)
assert len(patched) == 1 and "prerelease=false" in patched[0] and "draft=true" in patched[0]
# --verify-tag rejects a tag that moved away from metadata["source_commit"].
try:
    release.draft_release(Path("unused"), {"version": "1.2.3", "source_commit": "b" * 40}, [], verify_tag=True)
except ValueError as error:
    assert "not the built commit" in str(error), error
else:
    raise AssertionError("draft_release --verify-tag accepted a mismatched tag commit")
print("A held draft is marked ready only complete and for the tag's own commit")

# A green Rust tree cannot cover a missing or failing Blood build. Simulate
# both tagged payloads without relying on the checkout used by the publisher.
def check_release_workflows():
    import base64, sys
    from unittest.mock import patch
    sys.path.insert(0, str(Path(__file__).resolve().parents[2] / ".github/scripts"))
    import release_ready as ready

    commit = "c" * 40

    def run(file):
        return dict(path=".github/workflows/" + file, event="push", head_sha=commit, id=1,
                    created_at="2027-01-01", status="completed", conclusion="success", html_url=file)

    runs = [run(f) for f in ready.ci_gate.WORKFLOW_FILES.values()]
    selector = {"content": base64.b64encode(b"payload=blood\n").decode()}
    replies = {
        f"repos/test/actions/runs?head_sha={commit}&per_page=100": {"workflow_runs": runs},
        f"repos/test/contents/scripts?ref={commit}": [{"name": "release-payload.sh"}],
        f"repos/test/contents/scripts/release-payload.sh?ref={commit}": selector,
    }
    with patch.object(ready.ci_gate, "api", replies.__getitem__):
        assert ready.check("test", commit)[0] == ready.WAIT
        runs.append(run("blood.yml"))
        assert ready.check("test", commit)[0] == ready.PASS
        runs[-1]["conclusion"] = "failure"
        assert ready.check("test", commit)[0] == ready.RED
        ready.release_workflows.cache_clear()
        selector["content"] = base64.b64encode(b"payload=rust\n").decode()
        assert ready.check("test", commit)[0] == ready.PASS
        ready.release_workflows.cache_clear()

check_release_workflows()
print("Release readiness follows the tagged payload")

# macOS release.sh dry-run checks: default Rust, default + Blood bundle (with
# isocast-run), Blood engine (Blood isocast-vst3 + isocast-browser, no Cargo
# isocast-vst3 / dSYM), and all-Blood (zero Cargo builds).
import platform, subprocess, sys
if sys.platform == "darwin" and platform.machine() == "arm64":
    repo_root = Path(__file__).resolve().parents[2]
    release_sh = repo_root / "scripts/release.sh"
    base_env = {
        k: v for k, v in os.environ.items()
        if not k.startswith("ISOCAST_")
    }
    base_env["PATH"] = f"{Path(sys.executable).parent}:{base_env.get('PATH', '')}"

    def dry_run_release(**overrides):
        env = {**base_env, **overrides}
        proc = subprocess.run(
            ["bash", str(release_sh), "--dry-run", "--ad-hoc", "--output", "/tmp/isocast-dry-run-unused"],
            cwd=repo_root, env=env, capture_output=True, text=True, timeout=30,
        )
        assert proc.returncode == 0, (overrides, proc.stdout, proc.stderr)
        return proc.stdout

    out_default = dry_run_release()
    assert "-p isocast-daemon --bin isocastd -p isocast-vst3 --bin isocast-vst3" in out_default
    assert "blood/build-all.sh" not in out_default
    assert "--only isocast-run" not in out_default
    assert "/work/companions/isocast-run" not in out_default

    out_bundle = dry_run_release(ISOCAST_BLOOD_BUNDLE="1")
    assert "--only log-relay --only projector --only mcp --only isocast-run" in out_bundle
    assert "/Contents/MacOS/isocast-run" in out_bundle
    assert "-p isocast-vst3 --bin isocast-vst3" in out_bundle

    out_blood_eng = dry_run_release(ISOCAST_ENGINE_TARGET="isocastd-blood")
    assert "--only isocastd --only isocast-browser --only isocast-vst3" in out_blood_eng
    assert "-p isocast-vst3" not in out_blood_eng
    assert "-p isocast-daemon" not in out_blood_eng
    assert "/work/blood/isocast-vst3" in out_blood_eng
    assert "release-vst3-entitlements.plist" in out_blood_eng

    out_all_blood = dry_run_release(
        ISOCAST_APP_TARGET="isocast-ui-blood",
        ISOCAST_ENGINE_TARGET="isocastd-blood",
        ISOCAST_CLI_TARGET="isocast-ctl",
        ISOCAST_BLOOD_BUNDLE="1",
    )
    assert "cargo build" not in out_all_blood
    assert "--only isocast-vst3" in out_all_blood
    assert "--only isocast-run" in out_all_blood
    print("macOS release.sh dry-run selector checks passed")
