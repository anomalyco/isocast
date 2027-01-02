#!/usr/bin/env python3
"""The gate: what has to pass on the exact merged tree before it lands.

    scripts/gate.sh [REF]        test REF (default: this branch) merged with main
    scripts/gate.sh --here       test this clean checkout as it is (merge-pr.sh)
    scripts/gate.sh --only P,P   run some parts while working; no evidence
    scripts/gate.sh --list       the parts, and where each one runs

It runs on our machines through remote-build.sh, never on this one. The build
host compiles and runs everything that a busy machine can't upset. The quiet
host runs what measures time (the engine end to end, the clock contracts) with
the binaries built there: it waits for a low load first, and a failure on a
host that got busy meanwhile is no verdict, never a pass. The hosts are in
scripts/gate-hosts.json (ISOCAST_GATE_BUILD, ISOCAST_GATE_QUIET override it).

A green run of the required parts writes $ISOCAST_CI_DIR/gate/<tree>.json: the tree's
hash as each host computed it from the files it tested, the parts, hosts and
times. merge-pr.sh lands nothing without it, and reuses it for the same tree.
A test part that fails is run once more; a pass then is recorded with the first
failure. Exit status: 0 green, 1 red, 3 no verdict (a host was unreachable,
full or busy: run it again).
"""

import argparse
import contextlib
import fcntl
import glob
import json
import os
import re
import shlex
import shutil
import signal
import socket
import subprocess
import sys
import tempfile
import threading
import time

SCRIPTS = os.path.dirname(os.path.abspath(__file__))
REPO = os.path.dirname(SCRIPTS)
CI_DIR = os.environ.get("ISOCAST_CI_DIR", "/Volumes/IsocastBuild/ci")
LANE = os.environ.get("ISOCAST_GATE_LANE", "gate")
GREEN, RED, NO_VERDICT = 0, 1, 3
# remote-build.sh's own exit codes, and ssh's: the command never got a verdict.
HOST_TROUBLE = (3, 69, 75, 76, 130, 143, 255)
# How idle the quiet host's CPUs must be (percent), and how long to wait for it.
QUIET_IDLE = 75
QUIET_WAIT = 20 * 60
# Compiler jobs on the build host, which others use too.
JOBS = "16"
# Test threads, about what a hosted runner has. With one per core of a 30-core
# host the daemon's tests starve each other of the one snapshot renderer a
# process has, and fail (3 of 3 runs; 0 of 7 with 4 or 8).
TEST_THREADS = "4"

# Scenarios a Mac over SSH may skip: other platforms', and one that needs its
# encoders under real pressure (hw-batch runs it). Any other skip is a failure.
MAY_SKIP = re.compile(r"(win|linux)_.*|oracle_governor")

# What tests, merges, signs and publishes: merge-pr.sh wants --allow-workflow-changes
# for these. scripts/e2e.py is intentionally omitted because routine feature PRs edit it.
DEFINITION = (
    ".github", ":(glob)**/.gitattributes",
    "scripts/gate.py", "scripts/gate.sh", "scripts/gate-hosts.json", "scripts/remote-build.sh",
    "scripts/b", "scripts/blood-toolchain.sh", "blood/.blood-version", "blood/toolchain.sha256",
    "scripts/merge-pr.sh", "scripts/pr_flow.py", "scripts/publish-snapshot.sh",
    "scripts/ci.sh", "scripts/pr.sh", "scripts/prs.sh",
    "scripts/windows/typecheck.sh", "scripts/linux/typecheck.sh", "scripts/stand-in-cc.py",
    "scripts/third-party-notices.sh", "scripts/reference-docs.py",
    "scripts/release.sh", "scripts/release-finalize.py",
    "scripts/release-entitlements.plist", "scripts/release-app-entitlements.plist",
    "scripts/release-vst3-entitlements.plist",
    "scripts/sign-dev.sh", "scripts/vcam-package.py", "scripts/build-camera-extension.sh",
    "scripts/sparkle", "scripts/dmg",
    "scripts/windows/package.ps1", "scripts/windows/installer.iss",
    "scripts/windows/winsparkle.ps1", "scripts/windows/stage-dxc.ps1",
    "scripts/package-linux.sh", "scripts/package-deb.sh", "scripts/package-rpm.sh",
)


# Files read by blood/mcp/gen_openrpc.py and scripts/reference-docs.py outside
# blood/. Staging packages writes into the source directory, so run the entire
# build on a scratch copy.
BLOOD_INPUTS = (
    "docs/openrpc.json", "docs/scene-design.md",
    "Cargo.toml",
    "crates/isocast-cli/src/mcp.rs", "crates/isocast-cli/src/mcp/compact.rs",
    "scripts/release-vst3-entitlements.plist",
    "scripts/release-payload.sh",
)
# Only trigger the Blood gate for these once scripts/release-payload.sh says blood.
BLOOD_DOC_INPUTS = (
    "docs/cli.md", "docs/setup-reference.md", "docs/mcp-tools.md",
    "scripts/reference-docs.py",
)
BLOOD_GATE = """set -euo pipefail
mkdir "$OUT/blood-src"
tar -cf - blood scripts/b scripts/blood-toolchain.sh """ + shlex.join(BLOOD_INPUTS + BLOOD_DOC_INPUTS) + """ | tar -xf - -C "$OUT/blood-src"
cd "$OUT/blood-src"
version=$(<blood/.blood-version)
toolchain="${ISOCAST_BLOOD_TOOLCHAIN_DIR:-$HOME/isocast-builds/.toolchain/blood-$version}"
BLOOD_BIN=$(scripts/blood-toolchain.sh --dir "$toolchain" --print-bin)
export BLOOD_BIN BLOOD="$PWD/scripts/b" PYTHON="$PY"
export BLOOD_STORE_ROOT="$HOME/isocast-builds/.blood-gate" BLOOD_LANE=gate
export BLOOD_CACHE_DIR="$BLOOD_STORE_ROOT/$BLOOD_LANE/cache"
export BLOOD_SRC="${ISOCAST_BLOOD_SRC:-${BLOOD_SRC:-}}"
blood/build-all.sh --check --test --with-verify --out "$OUT/blood-bin"
payload=$(sh scripts/release-payload.sh | sed -n 's/^ISOCAST_RELEASE_PAYLOAD=//p')
if [ "$payload" = blood ]; then
  "$PY" scripts/reference-docs.py --check "$OUT/blood-bin/isocast-ctl" --mcp "$OUT/blood-bin/isocast-mcp"
fi
"""


class Part:
    """NAME runs COMMANDS in order in CHAIN: the parts of a chain follow each
    other, the chains of a host run side by side."""

    def __init__(self, name, chain, *commands, retry=False, what=""):
        self.name, self.chain, self.commands, self.retry, self.what = name, chain, commands, retry, what


def parts():
    """{host role: [Part]}."""
    build = [
        Part("fmt", "scripts", "cargo fmt --all --check", what="formatting"),
        Part("scripts", "scripts", "$PY .github/scripts/pr_checks_test.py", "$PY scripts/tests/release_assets.py",
             "$PY -m unittest discover -s scripts -p test_platform_contracts.py", "$PY scripts/tests/train_sim.py",
             what="release assets, PR description, contract harness and merge train checks"),
        Part("notices", "scripts", "scripts/third-party-notices.sh --check", what="third-party notices"),
        Part("build", "release", "cargo build --locked --release -p isocast-daemon -p isocast-cli -p isocast-vst3 --bins --examples", what="the release engine, CLI and VST3 helper"),
        Part("references", "dev", "cargo build --locked -p isocast-cli -p isocast-platform-contracts",
             'if [ "$(sh scripts/release-payload.sh | sed -n \'s/^ISOCAST_RELEASE_PAYLOAD=//p\')" != blood ]; then '
             '$PY scripts/reference-docs.py $TARGET/debug/isocast --check; fi',
             what="CLI, setup and MCP references"),
        Part("clippy", "dev", "cargo clippy --locked --workspace --all-targets -- -D warnings",
             "cargo clippy --locked --all-targets -p isocast-platform-contracts -- -D warnings",
             what="lints, every crate"),
        Part("windows", "scripts", "scripts/windows/typecheck.sh", what="types and lints of the Windows code"),
        Part("linux", "scripts", "scripts/linux/typecheck.sh", what="types and lints of the Linux app"),
        Part("test", "dev", "cargo test --locked --workspace", retry=True, what="every crate's tests"),
        Part("blood", "blood", BLOOD_GATE, what="Blood companions, MCP index and formal models"),
    ]
    e2e = "$PY scripts/e2e.py --hosted --daemon $TARGET/release/isocastd --work $OUT/e2e"
    quiet = [
        Part("contracts", "quiet", "$PY scripts/platform-contracts.py --bin $TARGET/debug/isocast-platform-contracts "
             "--backend native --suite core --work $OUT/contracts", retry=True, what="platform clocks and pools"),
        Part("e2e", "quiet", "$PY scripts/e2e.py --selftest --work $OUT/selftest",
             e2e + " --capabilities --report $OUT/capabilities.json",
             e2e + " --capabilities-from $OUT/capabilities.json --report $OUT/e2e-report.json",
             "$PY scripts/gate.py --check-skips $OUT/e2e-report.json", retry=True, what="the engine end to end (scripts/e2e.py, the rules hosted runs use)"),
    ]
    return {"build": build, "quiet": quiet}


def names():
    return [p.name for role in parts().values() for p in role]


def required_names(root, base="main", *, tree="HEAD"):
    """Compare the actual candidate tree, including both sides of renames.
    Unknown bases and changes to the gate itself always need every part."""
    diff = ["git", "diff", "--no-renames"]
    if not base or subprocess.run([*diff, "--quiet", base, tree, "--", *DEFINITION],
                                  cwd=root, capture_output=True).returncode:
        return names()
    result = subprocess.run([*diff, "--name-only", "-z", base, tree, "--"], cwd=root, capture_output=True)
    if result.returncode:
        return names()
    paths = {os.fsdecode(p) for p in result.stdout.split(b"\0") if p}
    inputs = set(BLOOD_INPUTS)
    switch = subprocess.run(["git", "show", f"{tree}:scripts/release-payload.sh"],
                            cwd=root, capture_output=True, text=True)
    if switch.returncode == 0 and re.search(r"^payload=blood[ \t]*\r?$", switch.stdout, re.M):
        inputs.update(BLOOD_DOC_INPUTS)
    if paths.intersection(inputs) or any(p.startswith("crates/isocast-protocol/") for p in paths):
        return names()
    blood = {p for p in paths if p.startswith("blood/")}
    if not blood:
        return [name for name in names() if name != "blood"]
    # merge-pr.sh --notes adds STATE.md; it is export-ignored and no reference doc reads it.
    return ["scripts", "blood"] if paths - blood <= {"docs/STATE.md"} else names()


def required_roles(wanted):
    return {role for role, group in parts().items() if any(p.name in wanted for p in group)}


# ------------------------------------------------------------- evidence ----

def evidence_path(tree):
    return os.path.join(CI_DIR, "gate", f"{tree}.json")


def evidence_problem(evidence, tree, wanted):
    """Why EVIDENCE doesn't prove TREE passed every part in WANTED, or None."""
    if not isinstance(evidence, dict) or evidence.get("version") != 1:
        return "it isn't the gate's evidence"
    if evidence.get("tree") != tree:
        return f"it is for tree {str(evidence.get('tree'))[:12]}"
    hosts = evidence.get("hosts") or {}
    if not isinstance(hosts, dict) or set(hosts) != required_roles(wanted):
        return "it was run on the wrong host roles"
    if any(not isinstance(h, dict) or h.get("tree") != tree for h in hosts.values()):
        return "a host tested other files"
    required = evidence.get("required", wanted)  # older Rust evidence only recorded the parts run
    if not isinstance(required, list) or not all(isinstance(n, str) for n in required) or sorted(required) != sorted(wanted):
        return "it was for different required parts"
    done = evidence.get("parts") or []
    roles = {p.name: role for role, group in parts().items() for p in group}
    if not isinstance(done, list) or any(not isinstance(p, dict) or not isinstance(p.get("name"), str) for p in done):
        return "invalid gate parts"
    if any(p.get("role") != roles.get(p["name"]) for p in done):
        return "a part ran on the wrong host role"
    if evidence.get("partial") or sorted(p.get("name", "") for p in done) != sorted(wanted):
        missing = sorted(set(wanted) - {p.get("name") for p in done})
        return f"it is partial (missing: {', '.join(missing) or 'nothing, but it ran other parts'})"
    red = [p["name"] for p in done if p.get("ok") is not True]
    return f"{', '.join(red)} failed" if red else None


def read_evidence(tree):
    try:
        with open(evidence_path(tree)) as f:
            return json.load(f)
    except (OSError, ValueError):
        return None


def green_evidence(tree, wanted):
    """The evidence that TREE passed, or None."""
    evidence = read_evidence(tree)
    return evidence if evidence and evidence_problem(evidence, tree, wanted) is None else None


def describe(evidence):
    """Evidence as the lines of a merge message."""
    lines = [f"Gate green on tree {evidence['tree']}, {evidence['finished']}:"]
    for role, host in evidence["hosts"].items():
        ran = [f"{p['name']} {p['seconds']}s" for p in evidence["parts"] if p["role"] == role]
        lines.append(f"- {host['name']} ({host['rustc']}): {', '.join(ran)}")
    lines += [f"- {p['name']} skipped {', '.join(p['skipped'])}" for p in evidence["parts"] if p.get("skipped")]
    lines += [f"- {p['name']} failed first, passed when run again: {p['first_failure']}"
              for p in evidence["parts"] if p.get("first_failure")]
    return "\n".join(lines)


# ----------------------------------------------------- on the host itself ----

EMIT_LOCK = threading.Lock()


def emit(**event):
    # One locked write: print() splits text and newline and can interleave
    # across the host's concurrent chain threads.
    line = "GATE " + json.dumps(event) + "\n"
    with EMIT_LOCK:
        sys.stdout.write(line)
        sys.stdout.flush()


class Files:
    """The tested files as Git sees them, without needing a repository there."""

    def __init__(self, root, scratch):
        self.env = dict(os.environ, GIT_DIR=os.path.join(scratch, "tree.git"), GIT_WORK_TREE=root,
                        GIT_CONFIG_GLOBAL="/dev/null", GIT_CONFIG_NOSYSTEM="1")
        self.git("init", "-q")
        self.git("add", "-A", "--force", ".")
        self.tree = self.git("write-tree")

    def git(self, *args):
        return subprocess.run(["git", *args], cwd=self.env["GIT_WORK_TREE"], env=self.env, check=True,
                              capture_output=True, text=True).stdout.strip()

    def changed(self):
        """Tested files that no longer have the content that was hashed."""
        return self.git("diff", "--name-only").splitlines()


def newest_python():
    """tomllib needs 3.11, which macOS's own python3 isn't."""
    for path in ["/opt/homebrew/bin/python3"] + [f"/opt/homebrew/bin/python3.{n}" for n in range(19, 10, -1)]:
        if os.access(path, os.X_OK):
            return path
    return "python3"


def first_line_of_failure(text):
    for pattern in (r"^FAIL .*", r"^test .* \.\.\. FAILED$", r"^error(\[.*)?: .*", r"^.*(Error|panicked at).*"):
        found = re.findall(pattern, text, re.MULTILINE)
        if found:
            match = re.search(pattern, text, re.MULTILINE)
            return match.group(0).strip()[:200]
    return (text.strip().splitlines() or ["no output"])[-1][:200]


def idle():
    """How idle this Mac's CPUs are right now, in percent (2 s measured)."""
    text = subprocess.run(["top", "-l", "2", "-n", "0", "-s", "2"], capture_output=True, text=True).stdout
    return float(re.findall(r"([\d.]+)% idle", text)[-1])


def engines():
    """Engines at work here that aren't this run's: a soak, a recording, a
    measurement. A leftover that idles upsets nothing."""
    out = subprocess.run(["ps", "-axo", "pid=,pcpu=,comm="], capture_output=True, text=True).stdout
    rows = [line.split(None, 2) for line in out.splitlines()]
    return [f"pid {pid}, {cpu}% CPU" for pid, cpu, name in rows if name.endswith("/isocastd") and float(cpu) >= 3]


def busy_with():
    """What else uses this host, or None. Asked only between parts, when none of ours runs."""
    running = engines()
    if running:
        return f"another engine is at work: {running[0]}"
    now = idle()
    return None if now >= QUIET_IDLE else f"CPUs only {now:.0f}% idle"


def wait_for_quiet():
    """Wait until nothing else uses this host; False if it stays busy."""
    deadline, said = time.time() + QUIET_WAIT, None
    while True:
        why = busy_with()
        if not why:
            return True
        if time.time() > deadline:
            emit(note=f"still busy after {QUIET_WAIT // 60} min: {why}")
            return False
        if why.split(":")[0] != said:
            said = why.split(":")[0]
            emit(note=f"waiting for a quiet host: {why}")
        time.sleep(20)


def skipped(report):
    """{scenario: reason} of what an e2e report skipped, other platforms' aside."""
    with open(report) as f:
        rows = json.load(f)["scenarios"]
    return {s["name"]: s.get("reason", "") for s in rows
            if s["status"] == "SKIP" and not s["name"].startswith(("win_", "linux_"))}


def check_skips(report):
    """A skipped scenario would pass silently: fail on one that should have run."""
    wrong = {n: why for n, why in skipped(report).items() if not MAY_SKIP.fullmatch(n)}
    for name, why in wrong.items():
        print(f"FAIL {name}: skipped, but it must run here: {why}")
    return RED if wrong else GREEN


def own_home(folder):
    """A home with an unlocked keychain of its own, for the scenarios that store
    a credential: over SSH the user's is locked, and it isn't ours to use."""
    keychain = os.path.join(folder, "Library/Keychains/gate.keychain-db")
    os.makedirs(os.path.dirname(keychain))
    os.makedirs(os.path.join(folder, "Library/Preferences"))
    env = dict(os.environ, HOME=folder)
    for args in (["create-keychain", "-p", "gate"], ["unlock-keychain", "-p", "gate"], ["set-keychain-settings"],
                 ["list-keychains", "-d", "user", "-s"], ["default-keychain", "-d", "user", "-s"]):
        subprocess.run(["security", *args, keychain], env=env, check=True, capture_output=True)
    return folder


def on_host(role, only):
    root, target = os.getcwd(), os.environ["CARGO_TARGET_DIR"]
    for old in glob.glob("/tmp/isocast-gate-*"):  # a killed run's
        if time.time() - os.path.getmtime(old) > 86400:
            shutil.rmtree(old, ignore_errors=True)
    out = tempfile.mkdtemp(prefix="isocast-gate-", dir="/tmp")
    env = dict(os.environ, PY=newest_python(), TARGET=target, OUT=out, PYTHONDONTWRITEBYTECODE="1",
               CARGO_BUILD_JOBS=JOBS, RUST_TEST_THREADS=TEST_THREADS, ISOCAST_SIGN_IDENTITY="-", ISOCAST_CALIBRATION="off",
               ISOCAST_SCRATCH=os.path.expanduser("~/isocast-scratch"))
    env.pop("ISOCAST_DEV_APP", None)
    # A real interpreter as python3: macOS's own is a stub that can't start in
    # the plugins' sandbox, where e2e.py's plugin_files runs one.
    os.mkdir(os.path.join(out, "bin"))
    os.symlink(shutil.which(env["PY"]) if env["PY"] != "python3" else sys.executable, os.path.join(out, "bin/python3"))
    env["PATH"] = os.path.join(out, "bin") + os.pathsep + env["PATH"]
    try:
        if role == "quiet":
            env["HOME"] = own_home(os.path.join(out, "home"))
        files = Files(root, out)
        rustc = subprocess.run(["rustc", "--version"], capture_output=True, text=True).stdout.split()[1:2]
        emit(host=socket.gethostname().split(".")[0], tree=files.tree, rustc="rustc " + (rustc or ["?"])[0])
        todo = [p for p in parts()[role] if not only or p.name in only]
        failed, busy = threading.Event(), threading.Event()

        def run_part(part):
            if role == "quiet" and not wait_for_quiet():
                busy.set()
                return False, "the host stayed busy", 0
            log, started = os.path.join(out, part.name + ".log"), time.time()
            with open(log, "w") as f:
                for command in part.commands:
                    print("$ " + command, file=f, flush=True)
                    code = subprocess.run(["bash", "-c", command], cwd=root, env=env, stdin=subprocess.DEVNULL,
                                          stdout=f, stderr=subprocess.STDOUT).returncode
                    if code:
                        print(f"[exit {code}]", file=f, flush=True)
                        break
            if code and role == "quiet" and busy_with():
                busy.set()  # someone else's work can have caused it: no verdict
            return code == 0, open(log, errors="replace").read(), time.time() - started

        def run_chain(chain):
            for part in [p for p in todo if p.chain == chain]:
                first = None
                ok, text, seconds = run_part(part)
                if busy.is_set():
                    emit(note=f"{part.name}: the host is busy with something else; no verdict")
                    return
                if not ok and part.retry:
                    first = first_line_of_failure(text)
                    emit(note=f"{part.name} failed ({first}); running it once more", tail=text[-6000:])
                    ok, text, again = run_part(part)
                    seconds += again
                    if not ok and busy.is_set():
                        emit(note=f"{part.name}: the host is busy with something else; no verdict")
                        return
                event = dict(part=part.name, ok=ok, seconds=round(seconds), load=os.getloadavg()[0])
                if first:
                    event["first_failure"] = first
                if part.name == "e2e" and ok:
                    event["skipped"] = sorted(skipped(os.path.join(out, "e2e-report.json")))
                if not ok:
                    event.update(failure=first_line_of_failure(text), tail=text[-12000:])
                    failed.set()
                emit(**event)
                if not ok:
                    return  # what follows in this chain needs it

        chains = [threading.Thread(target=run_chain, args=(c,)) for c in dict.fromkeys(p.chain for p in todo)]
        for t in chains:
            t.start()
        for t in chains:
            t.join()
        if busy.is_set():
            return NO_VERDICT
        changed = files.changed()
        emit(done=True, changed=changed[:20])
        return RED if failed.is_set() or changed else GREEN
    finally:
        shutil.rmtree(out, ignore_errors=True)


# --------------------------------------------------------------- here ----

class NoVerdict(Exception):
    pass


class MergeConflict(Exception):
    pass


def log(message):
    print(f"gate: {message}", file=sys.stderr, flush=True)


def git(*args, cwd=REPO, check=True):
    p = subprocess.run(["git", *args], cwd=cwd, text=True, capture_output=True)
    if check and p.returncode:
        raise NoVerdict(f"git {' '.join(args[:2])}: {(p.stderr or p.stdout).strip()[-400:]}")
    return p.stdout.strip()


def hosts(role):
    override = os.environ.get("ISOCAST_GATE_" + role.upper())
    if override:
        return override.split()
    try:
        with open(os.path.join(SCRIPTS, "gate-hosts.json")) as f:
            return json.load(f)[role]
    except (OSError, KeyError, ValueError):
        raise NoVerdict(f"no {role} host: set ISOCAST_GATE_{role.upper()}") from None


RUNNING = []
RUNNING_LOCK = threading.Lock()
STOPPING = threading.Event()


def terminate_running(kill=False):
    for p in list(RUNNING):
        if p.poll() is None:
            try:
                p.kill() if kill else p.terminate()
            except OSError:
                pass


def stop(signum, _frame):
    """Told to stop: terminate host runs and unwind so temp worktrees are cleaned."""
    if STOPPING.is_set():
        terminate_running(kill=True)
        os._exit(128 + signum)
    STOPPING.set()
    terminate_running()
    raise SystemExit(128 + signum)


class Run:
    """One gate run of the checkout at ROOT: the required hosts and what they said."""

    def __init__(self, root, tree, wanted, base, partial):
        self.root, self.tree, self.wanted = root, tree, wanted
        self.base, self.partial = base, partial
        self.said, self.parts, self.trouble = {}, [], []
        self.logs = os.path.join(CI_DIR, "gate", tree)
        self.lock = threading.Lock()
        self.red = False
        self.built = threading.Event()
        self.over = threading.Event()  # the build host is done, or red
        self.recording = None  # the quiet host's send or run

    def remote(self, role, *args, **env):
        base = dict(os.environ, ISOCAST_LANE=LANE, ISOCAST_BUILD_HOSTS=self.host[role], ISOCAST_BUILD_HOST="auto")
        base.update(env)
        with RUNNING_LOCK:
            if STOPPING.is_set():
                return None
            p = subprocess.Popen([os.path.join(self.root, "scripts/remote-build.sh"), *args], cwd=self.root, env=base,
                                 stdin=subprocess.DEVNULL, stdout=subprocess.PIPE, stderr=subprocess.STDOUT, text=True,
                                 errors="replace")
            RUNNING.append(p)
        if STOPPING.is_set() and p.poll() is None:
            p.terminate()
        return p

    def on(self, role, **env):
        """Run ROLE's parts there, following what it says."""
        # remote-build.sh forwards only its own settings. These optional paths
        # name files on the build host, never on the coordinating machine.
        command = "$(ls /opt/homebrew/bin/python3 2>/dev/null || echo python3) -B scripts/gate.py"
        if role == "build" and "blood" in self.wanted:
            for key in ("ISOCAST_BLOOD_TOOLCHAIN_DIR", "ISOCAST_BLOOD_SRC", "BLOOD_BIN", "BLOOD_SRC"):
                if os.environ.get(key):
                    command = f"{key}={shlex.quote(os.environ[key])} " + command
        command += f" --on-host {role} --only {','.join(self.wanted)}"
        try:
            with self.lock:
                if STOPPING.is_set() or (role == "quiet" and self.red):
                    return
                p = self.remote(role, "run", command, **env)
                if p is None:
                    return
                if role == "quiet":
                    self.recording = p
            with open(os.path.join(self.logs, role + ".log"), "w") as full:
                for line in p.stdout:
                    full.write(line)
                    full.flush()
                    if not line.startswith("GATE "):
                        if line.startswith("remote-build:"):
                            log(line.strip())
                        continue
                    try:
                        event = json.loads(line[5:])
                    except json.JSONDecodeError as exc:
                        self.trouble.append(f"{self.host[role]} sent malformed GATE output ({exc}); see {self.logs}/{role}.log")
                        continue
                    if not isinstance(event, dict):
                        self.trouble.append(f"{self.host[role]} sent non-object GATE output; see {self.logs}/{role}.log")
                        continue
                    if "part" in event:
                        event["role"], event["name"] = role, event.pop("part")
                        tail = event.pop("tail", "")
                        with self.lock:
                            self.parts.append(event)
                            ready = {"build", "references"} <= {q["name"] for q in self.parts if q["ok"]}
                            to_stop = None
                            if not event["ok"] and role == "build":
                                self.red = True
                                self.over.set()
                                if self.recording and self.recording.poll() is None:
                                    to_stop = self.recording
                        log(f"{'ok ' if event['ok'] else 'RED'} {event['name']} ({event['seconds']} s, {self.host[role]})")
                        if not event["ok"]:
                            print(tail, file=sys.stderr)
                            if to_stop is not None:
                                log("red already: stopping the quiet host")
                                to_stop.terminate()
                        if ready:
                            self.built.set()
                    elif "note" in event:
                        log(event["note"])
                    else:
                        self.said.setdefault(role, {}).update(event)
            code = p.wait()
            said = self.said.get(role, {})
            if STOPPING.is_set() or (role == "quiet" and self.red):
                return  # stopped, or not worth hearing: the tree is red
            if code in HOST_TROUBLE or not said.get("done"):
                self.trouble.append(f"{self.host[role]} gave no verdict (exit {code}); see {self.logs}/{role}.log")
            elif said.get("tree") != self.tree:
                self.trouble.append(f"{self.host[role]} tested tree {str(said.get('tree'))[:12]}, not {self.tree[:12]}")
            elif said.get("changed"):
                self.trouble.append(f"files changed while {self.host[role]} tested them: {', '.join(said['changed'])}")
        except Exception as exc:
            self.trouble.append(f"{self.host[role]} failed in gate runner: {exc}")
        finally:
            if role == "quiet":
                with self.lock:
                    self.recording = None
            if role == "build":
                self.over.set()

    def quiet(self):
        while not self.built.wait(1):
            if STOPPING.is_set() or (self.over.is_set() and not self.built.is_set()):
                return  # nothing to test
        with self.lock:
            if STOPPING.is_set() or self.red:
                return
            # Pin the source host only on send (on() keeps auto so pick_host
            # still checks bench_lock and hw_busy).
            p = self.remote("build", "send", self.host["quiet"], "release/isocast", "release/isocastd",
                            "release/isocast-vst3",
                            "release/examples/webrtc-receive", "debug/isocast-platform-contracts",
                            ISOCAST_BUILD_HOST=self.host["build"])
            if p is None:
                return
            self.recording = p
        try:
            text = p.communicate()[0]
        finally:
            with self.lock:
                if self.recording is p:
                    self.recording = None
        if STOPPING.is_set() or self.red:
            return
        if p.returncode:
            self.trouble.append(f"couldn't copy the binaries to {self.host['quiet']}: {text.strip()[-300:]}")
            return
        # It compiles nothing: no build slot, and no room for a build needed.
        self.on("quiet", ISOCAST_BUILD_QUEUE="0", ISOCAST_BUILD_MIN_FREE_GB="8")

    def go(self):
        self.host = {role: hosts(role)[0] for role in required_roles(self.wanted)}
        os.makedirs(self.logs, exist_ok=True)
        started = time.time()
        threads = [threading.Thread(target=self.on, args=("build",))]
        if "quiet" in self.host:
            threads.append(threading.Thread(target=self.quiet))
        for t in threads:
            t.start()
        try:
            for t in threads:
                while t.is_alive():
                    t.join(0.5)
        finally:
            if STOPPING.is_set():
                self.over.set()
                terminate_running()
                for t in threads:
                    t.join(5)
                terminate_running(kill=True)
                for t in threads:
                    t.join(2)
        red = [p for p in self.parts if not p["ok"]]
        for p in red:
            log(f"RED {p['name']}: {p['failure']} (whole output: {self.logs}/{p['role']}.log)")
        evidence = dict(
            version=1, tree=self.tree, base=self.base, required=self.wanted, partial=self.partial,
            finished=time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime()), seconds=round(time.time() - started),
            hosts={role: dict(name=self.host[role], tree=s.get("tree"), rustc=s.get("rustc")) for role, s in self.said.items()},
            parts=self.parts)
        for t in self.trouble:
            log(t)
        if red and not any("tested tree" in t or "files changed" in t for t in self.trouble):
            return RED, evidence
        return (NO_VERDICT if self.trouble else GREEN), evidence


@contextlib.contextmanager
def one_at_a_time():
    """The gate's lane has one source folder per host: a second run waits,
    from any worktree and whatever its CI_DIR."""
    common = os.path.join(REPO, git("rev-parse", "--git-common-dir"))
    with open(os.path.join(common, "isocast-gate.lock"), "a") as f:
        try:
            fcntl.flock(f, fcntl.LOCK_EX | fcntl.LOCK_NB)
        except BlockingIOError:
            log("another gate run is going; waiting for it")
            fcntl.flock(f, fcntl.LOCK_EX)
        yield


@contextlib.contextmanager
def merged_with_main(ref):
    """A temporary worktree of main with REF merged, as merge-pr.sh would."""
    folder = os.path.join(tempfile.mkdtemp(prefix="isocast-gate-"), "wt")
    git("worktree", "add", "--quiet", "--detach", folder, "main")
    try:
        p = subprocess.run(["git", "merge", "--quiet", "--no-ff", "-m", f"gate: {ref}", ref],
                           cwd=folder, text=True, capture_output=True)
        if p.returncode:
            raise MergeConflict(f"{ref[:12]} conflicts with main: {(p.stderr or p.stdout).strip()[-400:]}")
        yield folder
    finally:
        git("worktree", "remove", "--force", folder, check=False)
        shutil.rmtree(os.path.dirname(folder), ignore_errors=True)


def scan(root):
    """What will be published holds no secret and obeys main's export-ignore."""
    with tempfile.TemporaryDirectory(prefix="isocast-gate-") as d:
        export = os.path.join(d, "tree")
        os.mkdir(export)
        # Not a pipe: tar can stop reading before git writes the last padding, which kills git (exit 141).
        subprocess.run(["git", "archive", "-o", export + ".tar", "HEAD"], cwd=root, check=True)
        subprocess.run(["tar", "-xf", export + ".tar", "-C", export], check=True)
        has_main = subprocess.run(["git", "rev-parse", "--verify", "--quiet", "main^{commit}"],
                                  cwd=root, capture_output=True).returncode == 0
        if has_main:
            # Enforce main's .gitattributes so a candidate cannot drop export-ignore.
            paths = subprocess.run(["git", "ls-tree", "-r", "-z", "--name-only", "HEAD"],
                                   cwd=root, check=True, capture_output=True).stdout
            attrs = subprocess.run(["git", "check-attr", "--source=main", "--stdin", "-z", "export-ignore"],
                                   cwd=root, input=paths, check=True, capture_output=True).stdout.split(b"\0")
            leaked = []
            for raw_path, _, value in zip(attrs[0::3], attrs[1::3], attrs[2::3]):
                if value == b"set":
                    rel = os.fsdecode(raw_path)
                    if os.path.lexists(os.path.join(export, rel)):
                        leaked.append(rel)
            if leaked:
                log(f"RED scan: export-ignored by main leaked into snapshot: {', '.join(leaked[:5])}")
                return False
        candidate_scanner = os.path.join(root, "scripts/publish-snapshot.sh")
        scanners = []
        if has_main:
            shown = subprocess.run(["git", "show", "main:scripts/publish-snapshot.sh"],
                                   cwd=root, capture_output=True)
            if shown.returncode == 0:
                main_scanner = os.path.join(d, "main-publish-snapshot.sh")
                with open(main_scanner, "wb") as f:
                    f.write(shown.stdout)
                scanners.append(["bash", main_scanner])
                with open(candidate_scanner, "rb") as f:
                    if f.read() != shown.stdout:
                        scanners.append([candidate_scanner])
        if not scanners:
            scanners.append([candidate_scanner])
        for cmd in scanners:
            p = subprocess.run([*cmd, "--scan-only", export], text=True, capture_output=True)
            if p.returncode:
                log("RED scan: " + p.stderr.strip())
                return False
        return True


def gate(root, only):
    if git("status", "--porcelain", cwd=root):
        raise NoVerdict(f"{root} has uncommitted changes; commit them")
    tree = git("rev-parse", "HEAD^{tree}", cwd=root)
    base = git("rev-parse", "--verify", "--quiet", "main^{commit}", cwd=root, check=False) or None
    if set(only) & {p.name for p in parts()["quiet"]}:
        only = sorted({*only, "build", "references"})  # the binaries they test
    wanted = only or required_names(root, base, tree=tree)
    if not only and green_evidence(tree, wanted):
        log(f"tree {tree[:12]} already passed ({evidence_path(tree)})")
        return GREEN
    if not scan(root):
        return RED
    with one_at_a_time():
        if not only and green_evidence(tree, wanted):  # the run we waited for
            log(f"tree {tree[:12]} already passed ({evidence_path(tree)})")
            return GREEN
        log(f"testing tree {tree[:12]}: {', '.join(wanted)}")
        verdict, evidence = Run(root, tree, wanted, base, partial=bool(only)).go()
        if verdict == GREEN and not only:
            problem = evidence_problem(evidence, tree, wanted)
            if problem:
                raise NoVerdict(f"the evidence is no proof: {problem}")
        if verdict != NO_VERDICT and not only:
            path = evidence_path(tree)
            parent = os.path.dirname(path)
            os.makedirs(parent, exist_ok=True)
            with tempfile.NamedTemporaryFile("w", dir=parent, prefix=os.path.basename(path) + ".",
                                             suffix=".new", delete=False) as f:
                tmp_path = f.name
                json.dump(evidence, f, indent=2)
            os.replace(tmp_path, path)
    log(f"{ {GREEN: 'GREEN', RED: 'RED', NO_VERDICT: 'no verdict; run it again'}[verdict]}: tree {tree[:12]}, "
        f"{evidence['seconds'] // 60} min {evidence['seconds'] % 60} s")
    return verdict


def main():
    p = argparse.ArgumentParser(prog="gate.sh", description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    p.add_argument("ref", nargs="?", default="HEAD")
    p.add_argument("--here", action="store_true", help="test this checkout as it is, not merged with main")
    p.add_argument("--only", type=lambda s: s.split(","), default=[], metavar="PART[,PART…]")
    p.add_argument("--list", action="store_true")
    p.add_argument("--check-skips", metavar="REPORT", help=argparse.SUPPRESS)
    p.add_argument("--on-host", choices=("build", "quiet"), help=argparse.SUPPRESS)
    a = p.parse_args()
    unknown = set(a.only) - set(names())
    if unknown:
        p.error(f"unknown part {', '.join(sorted(unknown))}; choose from {', '.join(names())}")
    if a.list:
        for role, ps in parts().items():
            for part in ps:
                print(f"{part.name:<12} {role:<6} {part.what}")
        return 0
    if a.check_skips:
        return check_skips(a.check_skips)
    if a.on_host:
        return on_host(a.on_host, a.only)
    for s in (signal.SIGTERM, signal.SIGINT, signal.SIGHUP):
        signal.signal(s, stop)
    try:
        if a.here:
            return gate(REPO, a.only)
        with merged_with_main(git("rev-parse", a.ref)) as root:
            return gate(root, a.only)
    except MergeConflict as e:
        log(f"RED: {e}")
        return RED
    except NoVerdict as e:
        log(str(e))
        return NO_VERDICT


if __name__ == "__main__":
    sys.exit(main())
