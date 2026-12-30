#!/usr/bin/env python3
"""Run all isolated merge-train scenarios, or pass one scenario name."""

import atexit, json, os, re, shutil, signal, subprocess, sys, tempfile, time
from pathlib import Path

cases = ("resume", "single", "guards", "ff", "stale", "bisect", "two", "orphan")
cases += ("post-push", "later-publication", "closing", "verdicts")
cases += ("no-verdict", "evidence", "definition", "blood", "hosted", "main")
if not sys.argv[1:]:
    for case in cases:
        subprocess.run([sys.executable, __file__, case], check=True)
    sys.exit(0)
(mode,) = sys.argv[1:]
if mode not in cases:
    sys.exit(f"unknown scenario {mode!r}: choose one of {cases}")
src = Path(__file__).resolve().parents[2]
helper = Path(__file__).with_name("gh_sim.py")
sandbox = tempfile.TemporaryDirectory(prefix="merge-train-")
root = Path(sandbox.name).resolve()
groups = []


@atexit.register
def clean_up():
    for p in groups:
        try:
            os.killpg(p.pid, signal.SIGKILL)
        except ProcessLookupError:
            pass
        p.wait()
    sandbox.cleanup()


priv = root / "private"
pub = root / "public"
ci = root / "ci"
bin = root / "bin"
priv.mkdir()
bin.mkdir()
env = dict(
    HOME=str(root),
    LC_ALL="C",
    SIM=str(root),
    GIT_CONFIG_GLOBAL=str(root / "gitconfig"),
    GIT_CONFIG_NOSYSTEM="1",
    GIT_ALLOW_PROTOCOL="file",
    PYTHONDONTWRITEBYTECODE="1",
    GIT_COMMITTER_DATE="2025-01-01T00:00:00Z",
    PATH=str(bin) + ":" + os.environ["PATH"],
    ISOCAST_CI_DIR=str(ci),
    ISOCAST_MERGE_DIR=str(root / "merge"),
    ISOCAST_PUBLIC_DIR=str(pub),
    GIT_TERMINAL_PROMPT="0",
)


def cmd(*args, cwd=priv, inp=None):
    return subprocess.run(
        args, cwd=cwd, env=env, input=inp, text=True, check=True, stdout=subprocess.PIPE
    ).stdout.strip()


def git(*args, cwd=priv, inp=None):
    return cmd("git", *args, cwd=cwd, inp=inp)


def script(path, body):
    path.write_text(body)
    path.chmod(0o755)


def commit(msg):
    git("add", "-A")
    git("commit", "-qm", msg)
    return git("rev-parse", "HEAD")


def wait(pred, p, log):
    deadline = time.monotonic() + 100
    while time.monotonic() < deadline:
        if pred():
            return
        if p.poll() is not None:
            raise RuntimeError(log.read_text())
        time.sleep(0.15)
    raise RuntimeError("timeout " + log.read_text())


def go(args, label, expected=None):
    path = root / (label + ".log")
    print(label, " ".join(args), flush=True)
    with path.open("w") as f:
        p = subprocess.Popen(
            ["scripts/merge-pr.sh", *args],
            cwd=priv,
            env=env,
            stdout=f,
            stderr=subprocess.STDOUT,
            start_new_session=True,
        )
    groups.append(p)
    if expected is None:
        return p, path
    return finish(p, path, expected)


def finish(p, path, expected):
    rc = p.wait(240)
    text = path.read_text()
    assert rc == expected, (rc, expected, text)
    groups.remove(p)
    return text


def write(name, data):
    (priv / name).write_text(data + "\n")


def journal():
    return json.loads(next(ci.glob("merge-*.json")).read_text())


git("config", "--global", "user.name", "Fixture")
git("config", "--global", "user.email", "fixture@example.test")
git(
    "config",
    "--global",
    "url." + str(root / "origin") + ".insteadOf",
    "https://github.com/anomalyco/isocast.git",
)
git("init", "--bare", "-q", "-b", "main", str(root / "origin"))
git("init", "-q", "-b", "main")
scripts = priv / "scripts"
scripts.mkdir()
shutil.copy(helper, bin / "gh")
(bin / "gh").chmod(0o755)
script(bin / "sleep", "#!/bin/sh\nexec /bin/sleep 0.25\n")
for file in ("ci.sh", "gate.py", "gate.sh", "pr_flow.py", "merge-pr.sh", "publish-snapshot.sh", "prs.sh"):
    shutil.copy2(src / "scripts" / file, scripts / file)
(scripts / "gate-hosts.json").write_text('{"build": ["builder"], "quiet": ["quiet"]}')
# The build hosts: says what gate.py --on-host would, about this checkout.
script(
    scripts / "remote-build.sh",
    """#!/usr/bin/env python3
import json, os, re, subprocess, sys, time
sys.dont_write_bytecode = True
from pathlib import Path
sys.path.insert(0, str(Path(__file__).parent))
import gate
sim, top = Path(os.environ["SIM"]), Path(__file__).parents[1]
flag = lambda name: (sim / name).exists()
if sys.argv[1] == "send":
    if flag("build-only"):
        sys.exit("unexpected binary transfer")
    sys.exit(0)
role = re.search(r"--on-host (\\w+)", sys.argv[2])[1]
only = re.search(r"--only (\\S+)", sys.argv[2])
tree = subprocess.check_output(["git", "rev-parse", "HEAD^{tree}"], cwd=top, text=True).strip()
if role == "build":
    with (sim / "events").open("a") as f:
        print("gate", tree, file=f)
while flag("hold"):
    time.sleep(0.1)
if flag("unreachable"):
    sys.exit("ssh: connect to host builder port 22: Operation timed out" if role == "build" else 255)
gate.emit(host=role, tree="0" * 40 if flag("other-tree") and role == "quiet" else tree, rustc="rustc 1")
bad = flag("red") or (flag("bad-combination") and (top / "file2").exists() and "change 1" in (top / "shared").read_text())
ok = True
for part in gate.parts()[role]:
    if (flag("partial") and part.name == "e2e") or (only and part.name not in only[1].split(",")):
        continue
    good = not (bad and part.name == "test")
    extra = {} if good else dict(failure="test fixture ... FAILED", tail="output")
    if flag("flaky") and part.name == "e2e":
        extra = dict(first_failure="FAIL capacity: fixture")
    gate.emit(part=part.name, ok=good, seconds=1, load=1, **extra)
    ok = ok and good
gate.emit(done=True, changed=["crates/x.rs"] if flag("changed") else [])
sys.exit(0 if ok else 1)
""",
)
wf = priv / ".github/workflows"
wf.mkdir(parents=True)
for i, w in enumerate(("CI", "Engine E2E", "Windows")):
    (wf / f"{i}.yml").write_text(f"name: {w}\n")
write("old", "base")
write("shared", "base")
(priv / "docs").mkdir()
write("docs/keep", "base")
base = commit("base")
git("clone", "-q", str(priv), str(pub))
git("remote", "set-url", "origin", str(root / "origin"), cwd=pub)
# "old" keeps its size when it changes: with equal times too, only its content tells.
os.utime(pub / "old", (1735689600, 1735689600))
git("push", "-q", "origin", "main", cwd=pub)
(pub / ".git/isocast-published").write_text(
    base + "\n"
)  # publisher knows the private revision of its seeded snapshot
write("old", "main")
main = commit("main changed old")
git("switch", "-qc", "state-notes")
write("docs/STATE.md" if mode == "blood" else "docs/notes", "notes")
notes = commit("notes")
prs = {}
for i in range(1, 11):
    n = str(i)
    git("switch", "-qc", "agent/p" + n, base if n == "4" else main)
    path = "shared" if n in ("1", "5") else ("old" if n == "4" else ("docs/file" if n in ("9", "10") else "file") + n)
    if mode == "blood":
        path = {"1": "blood/.blood-version", "2": "blood/toolchain.sha256", "3": "scripts/b",
                "4": "scripts/blood-toolchain.sh", "5": "crates/isocast-protocol/src/lib.rs",
                "6": "docs/scene-design.md", "7": "docs/openrpc.json", "8": "Cargo.toml",
                "9": "crates/isocast-engine/src/time.rs", "10": "blood/sdk/main.blood"}[n]
        (priv / path).parent.mkdir(parents=True, exist_ok=True)
    write(path, "change " + n)
    tip = commit("change " + n)
    tree = git("rev-parse", "HEAD^{tree}")
    sha = git(
        "commit-tree",
        tree,
        "-p",
        base,
        "-m",
        f"Isocast-Source: {tip}\nIsocast-Main: {base if n == '4' else main}\nIsocast-Tree: {tree}",
    )
    git("push", "-q", str(root / "origin"), f"{sha}:refs/heads/ci/p{n}")
    prs[n] = dict(tip=tip, sha=sha)
git("switch", "-q", "main")
(root / "prs.json").write_text(json.dumps(prs))
(root / "events").touch()
(root / "need-hw").touch()


def gates():
    return len([x for x in (root / "events").read_text().splitlines() if x.startswith("gate ")])


def closed(*numbers):
    return all((root / f"closed-{n}").exists() for n in numbers)


if mode == "resume":
    args = ["1", "2", "4", "5", "6", "7", "8", "9", "--notes", notes, "--hw", "2=fixture qualified"]
    dry = go(["--dry-run", *args], "admission", 1)
    for line in (
        "skipped: #4 conflicts with main",
        "skipped: #5 conflicts with #1",
        "skipped: #6 no QA:",
        "would test [1, 2, 7, 8, 9] as one candidate",
    ):
        assert line in dry, line
    assert not ci.exists() and gates() == 0
    (root / "hold").touch()
    p, log = go(args, "first")
    wait(lambda: gates() == 1, p, log)
    saved = journal()
    assert saved["phase"] == "testing" and saved["queue"] == [[1, 2, 7, 8, 9]]
    os.killpg(p.pid, signal.SIGKILL)
    p.wait()
    groups.remove(p)
    assert git("rev-parse", "main") == main
    (root / "hold").unlink()
    result = go(args, "resumed", 1)
    assert "bisecting" not in result and journal()["tree"] == saved["tree"] and gates() == 2, result
    assert git("rev-list", "--count", "--first-parent", main + "..main") == "6"  # five PR merges + notes
    assert git("rev-parse", "main^{tree}") == saved["tree"]
    message = git("log", "-1", "--format=%B", "main^")  # the last PR's merge, under the notes'
    assert f"Gate green on tree {saved['tree']}" in message and "- quiet (rustc 1): contracts 1s, e2e 1s" in message
    assert git("rev-list", "--count", "main", cwd=pub) == "2" and closed(1, 2, 7, 8, 9)
    assert "quiet" not in git("log", "-1", "--format=%B", cwd=pub)  # no machine names in public
    assert journal()["phase"] == "done" and (priv / "docs/notes").is_file()
    print("PASS: killed mid-gate and resumed: 5 landed with the notes in 1 publish, 3 skipped, evidence in the messages")
elif mode == "single":
    # A lane's own run of the gate, on its branch merged with main, is the proof the merge needs.
    cmd("scripts/gate.sh", "agent/p10")
    assert gates() == 1
    row = next(r for r in json.loads(cmd("scripts/prs.sh", "--json")) if r["number"] == 10)
    assert row["gate"] == "green", row
    (root / "unreachable").touch()  # the merge must not need a host again
    go(["10"], "reused", 0)
    go(["10"], "again", 0)
    assert gates() == 1 and (root / "events").read_text().count("close 10") == 1
    assert git("rev-list", "--count", "main", cwd=pub) == "2"
    assert not git("branch", "-r", cwd=pub).count("batch")
    print("PASS: the same tree isn't tested twice; repeat no-op")
elif mode == "no-verdict":
    (root / "unreachable").touch()
    out = go(["10"], "unreachable", 1)
    assert "gave no verdict" in out and "Repeat this command" in out and "red when merged" not in out, out
    assert git("rev-parse", "main") == main and journal()["queue"] == [[10]] and not closed(10)
    (root / "unreachable").unlink()
    (root / "flaky").touch()
    go(["10"], "repeat", 0)
    assert "e2e failed first, passed when run again: FAIL capacity: fixture" in git("log", "-1", "--format=%B")
    print("PASS: a host that can't answer is no verdict, and the repeat lands; a retried part is on record")
elif mode == "evidence":
    for flag, why in (("other-tree", "tested tree 000000000000"), ("changed", "files changed while"), ("partial", "is partial (missing: e2e)")):
        (root / flag).touch()
        out = go(["10"], flag, 1)
        assert why in out and "nothing landed" in out, out
        assert git("rev-parse", "main") == main and not closed(10)
        (root / flag).unlink()
    # Another tree's green evidence under this tree's name proves nothing: it is tested.
    cmd("scripts/gate.sh", "agent/p8")
    cmd("scripts/gate.sh", "--only", "fmt", "agent/p10")  # some parts leave no evidence
    before, (other,) = gates(), (ci / "gate").glob("*.json")
    (root / "red").touch()
    out = go(["10"], "red", 1)
    tree = journal()["tree"]
    assert "#10: red when merged with current main: test: test fixture ... FAILED" in out, out
    shutil.copy(other, ci / f"gate/{tree}.json")
    out = go(["10"], "forged", 1)
    assert gates() == before + 2 and git("rev-parse", "main") == main and not closed(10), out
    print("PASS: wrong tree, changed files, partial runs, red parts and another tree's evidence all land nothing")
elif mode == "definition":
    first = git("rev-parse", "agent/p10")
    own_list = re.sub(r"(?s)\nDEFINITION = \(.*?\)\n", '\nDEFINITION = ("nothing",)\n', (scripts / "gate.py").read_text())
    assert own_list != (scripts / "gate.py").read_text()
    changes = {file: (scripts / file).read_text() + "# changed\n" for file in ("publish-snapshot.sh", "pr_flow.py", "merge-pr.sh")}
    # One that leaves itself out of the list, and last one that lands once allowed.
    changes |= {"gate.py": own_list, "gate-hosts.json": '{"build": ["mine"], "quiet": ["mine"]}'}
    for file, text in changes.items():
        git("switch", "-q", "agent/p10")
        git("reset", "-q", "--hard", first)
        (scripts / file).write_text(text)
        tip = commit("change " + file)
        tree = git("rev-parse", "HEAD^{tree}")
        sha = git("commit-tree", tree, "-p", base, "-m", f"Isocast-Source: {tip}\nIsocast-Main: {main}\nIsocast-Tree: {tree}")
        git("push", "-qf", str(root / "origin"), f"{sha}:refs/heads/ci/p10")
        prs["10"] = dict(tip=tip, sha=sha)
        (root / "prs.json").write_text(json.dumps(prs))
        git("switch", "-q", "main")
        out = go(["10"], "refused-" + file, 1)
        assert f"changes what tests or lands it (scripts/{file})" in out and gates() == 0, out
    go(["10", "--allow-workflow-changes"], "allowed", 0)
    assert closed(10) and gates() == 1
    print("PASS: a PR that changes what tests, merges or publishes it needs --allow-workflow-changes")
elif mode == "blood":
    sys.dont_write_bytecode = True
    sys.path.insert(0, str(scripts))
    import gate

    full = gate.names()
    rust = [part for part in full if part != "blood"]
    small = ["scripts", "blood"]
    assert len(rust) == 11 and len(full) == 12
    assert gate.required_names(priv, "missing-base", tree="agent/p10") == full
    for n in range(1, 9):
        assert gate.required_names(priv, tree=f"agent/p{n}") == full, n
    assert gate.required_names(priv, tree="agent/p9") == rust
    assert gate.required_names(priv, tree="agent/p10") == small
    mixed = git("merge-tree", "--write-tree", "agent/p9", "agent/p10")
    assert gate.required_names(priv, tree=mixed) == full

    def proof(ref):
        tree = git("rev-parse", ref + "^{tree}")
        return json.loads((ci / "gate" / f"{tree}.json").read_text())

    cmd("scripts/gate.sh", "agent/p9")
    assert proof("agent/p9")["required"] == rust
    cmd("scripts/gate.sh", "agent/p7")
    assert proof("agent/p7")["required"] == full
    (root / "build-only").touch()
    env["ISOCAST_GATE_QUIET"] = " "  # no quiet host even available to resolve
    cmd("scripts/gate.sh", "agent/p10")
    ev = proof("agent/p10")
    assert ev["base"] == main and ev["required"] == small and set(ev["hosts"]) == {"build"}
    assert gate.evidence_problem(ev, ev["tree"], small) is None
    assert gate.evidence_problem(ev, ev["tree"], rust)
    assert gate.evidence_problem(ev, ev["tree"], full)
    assert gate.evidence_problem(dict(ev, parts=ev["parts"][:1]), ev["tree"], small)
    assert gate.evidence_problem(dict(ev, required=rust), ev["tree"], small)
    assert gate.evidence_problem(dict(ev, hosts=dict(ev["hosts"], quiet={"tree": ev["tree"]})), ev["tree"], small)
    wrong = [dict(p, role="quiet") for p in ev["parts"]]
    assert gate.evidence_problem(dict(ev, parts=wrong), ev["tree"], small)
    row = next(r for r in json.loads(cmd("scripts/prs.sh", "--json")) if r["number"] == 10)
    assert row["gate"] == "green", row
    go(["10", "--notes", notes], "blood-and-state", 0)
    assert proof("main")["required"] == small and closed(10)
    print("PASS: Blood + STATE uses only the build host; Rust needs 11 parts, shared inputs and gate changes all 12")
elif mode == "hosted":
    before = git("show-ref", cwd=root / "origin")
    for args, why in ((["--lane", "full"], "is reserved"), (["--lane", "windows"], "is reserved"),
                      (["--full", "--windows"], "choose --windows or --full"), (["--workflow", "CI"], "runs no checks"),
                      (["--wait", "0" * 40], "runs no checks")):
        p = subprocess.run(["scripts/ci.sh", *args], cwd=priv, env=env, capture_output=True, text=True)
        assert p.returncode == 2 and why in p.stderr, (args, p.stderr)
    assert not ci.exists() and git("show-ref", cwd=root / "origin") == before
    lane = ["scripts/ci.sh", "--source", "agent/p10", "--lane", "p10"]
    assert "it starts no checks" in cmd(*lane)
    own = git("rev-parse", "refs/heads/ci/p10", cwd=root / "origin")
    cmd(*lane, "--full")
    full = git("rev-parse", "refs/heads/ci/full/p10", cwd=root / "origin")
    assert len((ci / "full/p10/runs" / full / "run-ids.txt").read_text().split()) == 3
    (root / "hosted-red").touch()
    p = subprocess.run([*lane, "--windows"], cwd=priv, env=env, capture_output=True, text=True)
    assert p.returncode == 1 and p.stderr.count("ci: failed job: Windows / Windows job: https://") == 1, p.stderr
    windows = git("rev-parse", "refs/heads/ci/windows/p10", cwd=root / "origin")
    assert len((ci / "windows/p10/runs" / windows / "run-ids.txt").read_text().split()) == 1
    assert git("rev-parse", "refs/heads/ci/p10", cwd=root / "origin") == own
    print("PASS: a lane push starts nothing; --windows waits for 1 workflow, --full for 3, and neither moves the PR")
elif mode == "main":
    def status(line, code):
        (root / "main-checks").write_text(line)
        p = subprocess.run(["scripts/prs.sh", "--main"], cwd=priv, env=env, capture_output=True, text=True)
        assert p.returncode == code, (line, p.returncode, p.stdout, p.stderr)
        return p.stdout
    assert "main: GREEN since 111111111111" in status("ggrg", 0)
    out = status("rsrg", 1)  # red for two commits, one of them never checked
    assert "main: RED since 222222222222" in out and "CI: tests: https://example.test/job" in out, out
    assert "last green: 333333333333" in out
    out = status(".sg", 0)
    assert "GREEN since 222222222222" in out and "the newest, 000000000000 (commit 0," in out and "is running" in out, out
    assert "RED since 111111111111" in status(".rg", 1)
    assert "no verdict yet" in status("..", 2)
    assert "unknown" in status("down", 2)
    (root / "main-checks").write_text("rg")
    out = go(["10"], "onto-red", 0)
    assert "main is red: land its fix first" in out, out
    print("PASS: main's state, since which commit and which jobs; a merge says so when main is red")
elif mode == "guards":
    assert "needs mac hardware" in go(["--dry-run", "1", "2"], "nohardware", 1)
    assert "must change docs/ only" in go(["--dry-run", "1", "2", "--notes", "agent/p1"], "badnotes", 1)
    out = go(["6"], "unapproved", 1)  # alone, as in a batch
    assert "skipped: #6 no QA: approved verdict" in out and gates() == 0 and not closed(6), out
    (root / "fork").touch()
    out = go(["10"], "fork", 1)
    assert "#10 comes from a fork" in out and gates() == 0 and not closed(10), out
    (root / "fork").unlink()
    write("secret", "AKIA" + "ABCDEFGHIJKLMNOP")
    commit("a secret on main")
    out = go(["10"], "secret", 1)
    assert "refused, a file matches" in out and gates() == 0 and not closed(10), out
    print("PASS: missing hardware, non-docs notes, no approval, a fork and a secret all leave main unchanged, before any host is used")
elif mode == "ff":
    hook = priv / ".git/hooks/post-merge"
    script(
        hook, '#!/bin/sh\nif [ "$PWD" = "$SIM/private" ]; then touch "$SIM/moved"; exec /bin/sleep 90; fi\n'
    )
    p, log = go(["1", "8"], "before-publish")
    wait(lambda: (root / "moved").exists(), p, log)
    os.killpg(p.pid, signal.SIGKILL)
    p.wait()
    groups.remove(p)
    saved_main = git("rev-parse", "main")
    assert journal()["phase"] == "landing"
    assert git("rev-list", "--count", "main", cwd=pub) == "1"
    hook.unlink()
    go(["1", "8"], "recover-publish", 0)
    go(["1", "8"], "repeat", 0)
    assert git("rev-parse", "main") == saved_main and git("rev-list", "--count", "main", cwd=pub) == "2"
    assert gates() == 1 and (root / "events").read_text().count("close ") == 2
    print("PASS: SIGKILL after private ff, then 1 public snapshot and 2 closures; repeat no-op")
elif mode in ("post-push", "later-publication", "closing"):
    # Stop at three distinct durable boundaries, without patching the merger.
    if mode == "later-publication":
        hook = priv / ".git/hooks/post-merge"
        condition = '[ "$PWD" = "$SIM/private" ]'
    elif mode == "post-push":
        hook = root / "origin/hooks/post-receive"
        condition = 'grep -q " refs/heads/main$"'
    else:
        hook = None
        (root / "pause-close").touch()
    if hook:
        script(hook, f'#!/bin/sh\nif {condition}; then touch "$SIM/boundary"; exec /bin/sleep 90; fi\n')
    p, log = go(["1", "8"], "interrupted")
    wait(lambda: (root / "boundary").exists(), p, log)
    os.killpg(p.pid, signal.SIGKILL)
    p.wait()
    groups.remove(p)
    if hook:
        hook.unlink()
    assert journal()["phase"] == ("closing" if mode == "closing" else "landing")
    write("intervening", "advanced private main")
    current = commit("main advanced during landing")
    if mode == "later-publication":
        assert "cannot prove" in go(["10"], "unpublished", 1)
        assert not (root / "closed-1").exists() and git("rev-parse", "main") == current
        cmd("scripts/publish-snapshot.sh", "--push", "A later snapshot includes the private merge")
    # A foreign command may close a superseded PR, never delete its new head.
    prs["8"]["sha"] = prs["10"]["sha"]
    (root / "prs.json").write_text(json.dumps(prs))
    git("update-ref", "refs/heads/ci/p8", prs["8"]["sha"], cwd=root / "origin")
    # No pushes at all on recovery, even if an idempotent git push would succeed.
    script(pub / ".git/hooks/pre-push", '#!/bin/sh\ntouch "$SIM/unexpected-push"; exit 1\n')
    (root / "pause-close").unlink(missing_ok=True)
    assert "unfinished" in go(["--dry-run", "3"], "read-only", 1) and not (root / "closed-8").exists()
    (root / "red").touch()
    out = go(["3"], "other-command", 1)  # first finish the old journal, then find #3 red
    assert "finishing" in out and (root / "closed-1").exists() and (root / "closed-8").exists(), out
    assert git("rev-parse", "refs/heads/ci/p8", cwd=root / "origin") == prs["8"]["sha"]
    assert git("rev-parse", "main") == current and not (root / "unexpected-push").exists()
    assert gates() == 2
    print(
        f"PASS: {mode}: foreign train recovered publication without merging, pushing or deleting a moved head"
    )
elif mode == "stale":
    # Main moves while the gate runs: the old result is for another tree.
    (root / "hold").touch()
    p, log = go(["1", "8"], "during-gate")
    wait(lambda: gates() == 1, p, log)
    first = journal()["tree"]
    write("intervening", "main advanced")
    advanced = commit("intervening main")
    (root / "hold").unlink()
    out = finish(p, log, 0)
    assert "main moved from" in out and gates() == 2 and journal()["tree"] != first, out
    git("merge-base", "--is-ancestor", advanced, "main")
    assert git("rev-list", "--count", "main", cwd=pub) == "2" and (priv / "intervening").exists()
    print("PASS: main moved during the gate; only the tree tested again landed")
elif mode == "bisect":
    (root / "bad-combination").touch()
    (root / "need-hw").unlink()
    out = go(["1", "2"], "bisect", 1)
    assert "bisecting [[1], [2]]" in out and gates() == 3 and closed(1) and not closed(2), out
    assert "#2: red when merged with current main: test:" in out, out
    print("PASS: a red combination is bisected: the first half lands, the one that breaks it doesn't")
elif mode == "verdicts":
    (root / "verdicts").touch()
    reviews = {row["number"]: row["review"] for row in json.loads(cmd("scripts/prs.sh", "--json"))}
    expected = {1: "-", 2: "changes", 4: "-", 6: "-", 7: "-", 8: "approved", 10: "approved"}
    assert {n: reviews[n] for n in expected} == expected, reviews
    out = go(["--dry-run", *map(str, expected)], "freshness", 1)
    assert "would test [8, 10] as one candidate" in out, out
    assert all(f"skipped: #{n} no QA" in out for n in (1, 2, 4, 6, 7)), out
    print(
        "PASS: list and merge agreed on stale, equal, later changes, untrusted, minimized, dismissed and fresh verdicts"
    )
elif mode in ("two", "orphan"):
    (root / "hold").touch()
    p, log = go(["1", "8"], "first")
    wait(lambda: gates() == 1, p, log)
    if mode == "orphan":
        p.kill()
        p.wait()  # Leave the real gate child holding the lock.
    q, second = go(["1", "8"], "second")
    wait(lambda: "waiting for another merge-pr" in second.read_text(), q, second)
    assert git("rev-parse", "main") == main
    (root / "hold").unlink()
    if mode == "two":
        finish(p, log, 0)
    finish(q, second, 0)
    if mode == "orphan":
        groups.remove(p)
    assert journal()["phase"] == "done" and git("rev-list", "--count", "main", cwd=pub) == "2" and gates() == 1
    print(f"PASS: {mode}: concurrent invocations tested one candidate once and published once")
