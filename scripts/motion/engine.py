"""A scratch engine for live.py: its own socket, setup and folder, started, used and shut down
without touching the user's. Files go only where nothing but a plain file of ours can be."""

import json
import os
import signal
import subprocess
import sys
import tempfile
import time
from pathlib import Path


def write(path, text):
    """Write PATH without following a link: refuse a symlink or anything
    but a plain file there, write a new temporary file beside it, then
    rename it over PATH (a rename replaces the name, not a link's target)."""
    path = Path(path)
    if path.is_symlink() or (path.exists() and not path.is_file()):
        sys.exit(f"live.py: {path} is a link or not a plain file; not writing it")
    fd, tmp = tempfile.mkstemp(dir=path.parent, prefix=".motion-tmp.")
    try:
        os.fchmod(fd, 0o644)
        with os.fdopen(fd, "w") as f:
            f.write(text)
        os.replace(tmp, path)
    except BaseException:
        os.unlink(tmp)
        raise


def own_dir(path):
    """PATH as a folder of ours: made if missing, refused if a link."""
    path = Path(path)
    if path.is_symlink() or (path.exists() and not path.is_dir()):
        sys.exit(f"live.py: {path} is a link or not a folder; not writing there")
    path.mkdir(parents=True, exist_ok=True)
    return path


def run(cmd, env, check=True, **kw):
    out = subprocess.run([str(c) for c in cmd], env=env, capture_output=True, text=True, **kw)
    if check and out.returncode != 0:
        sys.exit(f"live.py: {' '.join(map(str, cmd))} failed:\n{out.stderr or out.stdout}")
    return out


def engine_env(work, name):
    return dict(os.environ, ISOCAST_CALIBRATION="off", ISOCAST_SOCKET=str(work / f"{name}.sock"),
                ISOCAST_SETUP=str(work / f"{name}-live.toml"),
                ISOCAST_MONITOR_SILENT="1")


def apply(cli, env, setup):
    rev = json.loads(run([cli, "get", "--json"], env, check=False).stdout or "{}").get("revision", 0)
    run([cli, "apply", "--revision", rev, setup], env)


def owned(folder):
    """isocastd processes (an engine, its log relay) with a file open in
    `folder`: the CLI launches the engine detached, so it isn't our child."""
    out = subprocess.run(["lsof", "-a", "-c", "isocastd", "-t", "+D", str(folder)],
                         capture_output=True, text=True)
    return sorted({int(p) for p in out.stdout.split()})


def shutdown(env):
    """Shut the engine down and make sure it and its relay are gone."""
    sock = env["ISOCAST_SOCKET"]
    folder = Path(sock).parent
    if os.path.exists(sock):
        subprocess.run(["nc", "-U", "-w", "5", sock], input='{"jsonrpc":"2.0","id":1,"method":"shutdown"}\n',
                       capture_output=True, text=True, timeout=10)
    for sig in (None, signal.SIGTERM, signal.SIGKILL):
        end = time.time() + 5
        while owned(folder) and time.time() < end:
            time.sleep(0.2)
        pids = owned(folder)
        if not pids:
            return
        for pid in pids:
            if sig is not None:
                try:
                    os.kill(pid, sig)
                except ProcessLookupError:
                    pass
