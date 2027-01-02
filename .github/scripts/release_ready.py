#!/usr/bin/env python3
"""Whether main's checks are green on exactly what a release ships.

    release_ready.py COMMIT [--wait MINUTES]

Exit 0 only when CI, Engine E2E and Windows have each passed on COMMIT, or all
three on a commit with the identical tree. A Blood release also requires the
Blood workflow on COMMIT itself. A pull request's run never counts.
Anything else is a failure with the reason: a red run at once, one that is
missing or still running after MINUTES (default 0). An answer GitHub doesn't
give is no pass either.

Release uses it before it marks a draft ready, and Publish to Anomaly before
it moves the stable channel. Needs GITHUB_REPOSITORY and GH_TOKEN.
"""

import argparse
import base64
import functools
import os
import re
import sys
import time

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import ci_gate  # noqa: E402

# Runs of a commit that was pushed to this repository, or dispatched on it.
EVENTS = ("push", "workflow_dispatch")
PASS, WAIT, RED = "pass", "wait", "red"


@functools.lru_cache(maxsize=None)
def release_workflows(repo, commit):
    """Read the immutable release source, including in Publish's sparse checkout."""
    # Older Rust releases predate the selector. Distinguish that from a failed
    # lookup, and never execute a script from a tag in the publishing job.
    path = f"repos/{repo}/contents/scripts"
    entries = ci_gate.api(f"{path}?ref={commit}")
    if not isinstance(entries, list) or not entries or len(entries) >= 1000:
        raise ValueError("incomplete scripts directory listing")
    if not any(e["name"] == "release-payload.sh" for e in entries):
        return ci_gate.WORKFLOW_FILES
    selector = ci_gate.api(f"{path}/release-payload.sh?ref={commit}")
    data = base64.b64decode(selector["content"])
    values = re.findall(rb"^[ \t]*payload=([^\r\n]*)\r?$", data, re.MULTILINE)
    if values == [b"blood"]:
        return {**ci_gate.WORKFLOW_FILES, "Blood": "blood.yml"}
    if values == [b"rust"]:
        return ci_gate.WORKFLOW_FILES
    raise ValueError("invalid release-payload.sh selector")


def verdicts(repo, commit):
    """{workflow: (PASS | WAIT | RED, why)} on COMMIT itself."""
    runs = ci_gate.api(f"repos/{repo}/actions/runs?head_sha={commit}&per_page=100")["workflow_runs"]
    out = {}
    for name, file in release_workflows(repo, commit).items():
        mine = [r for r in runs if r["path"].split("@")[0] == f".github/workflows/{file}" and r["event"] in EVENTS
                and r["head_sha"] == commit]
        # A superseded or cancelled run says nothing; the newest other one decides.
        mine = [r for r in mine if r["conclusion"] not in ("cancelled", "skipped")]
        newest = max(mine, key=lambda r: (r["created_at"], r["id"]), default=None)
        if newest is None:
            out[name] = WAIT, "no run"
        elif newest["status"] != "completed":
            out[name] = WAIT, f"still running: {newest['html_url']}"
        elif newest["conclusion"] == "success":
            out[name] = PASS, newest["html_url"]
        else:
            out[name] = RED, f"{newest['conclusion']}: {newest['html_url']}"
    return out


def check(repo, commit):
    """(PASS | WAIT | RED, lines)."""
    found = verdicts(repo, commit)
    lines = [f"{name}: {why}" for name, (_, why) in found.items()]
    states = {state for state, _ in found.values()}
    if states == {PASS}:
        return PASS, lines
    if RED in states:
        return RED, lines
    # identical_green covers only the three general workflows. It must not
    # turn a missing or unfinished Blood run into a release approval.
    if "Blood" in found and found["Blood"][0] != PASS:
        return WAIT, lines
    tree = ci_gate.api(f"repos/{repo}/git/commits/{commit}")["tree"]["sha"]
    twin = ci_gate.identical_green(repo, commit, tree)
    if twin:
        evidence = [f"tree {tree[:12]} passed as {twin[0][:12]}"] + [f"{n}: {u}" for n, u in twin[1].items()]
        if "Blood" in found:
            evidence.append(f"Blood on {commit[:12]}: {found['Blood'][1]}")
        return PASS, evidence
    return WAIT, lines


def main():
    p = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    p.add_argument("commit")
    p.add_argument("--wait", type=float, default=0, metavar="MINUTES")
    a = p.parse_args()
    if not re.fullmatch("[0-9a-f]{40}", a.commit):
        sys.exit(f"release checks: not a commit id: {a.commit!r}")
    repo = os.environ["GITHUB_REPOSITORY"]
    deadline = time.time() + a.wait * 60
    said = None
    while True:
        ci_gate.api.cache_clear()
        try:
            state, lines = check(repo, a.commit)
        except Exception as e:  # GitHub didn't answer: that is never a pass
            state, lines = WAIT, [f"couldn't read the checks: {e}"]
        if lines != said:
            print(f"checks on {a.commit[:12]}:", *lines, sep="\n  ", flush=True)
            said = lines
        if state == PASS:
            return 0
        if state == RED or time.time() >= deadline:
            break
        time.sleep(60)
    missing = "" if state == RED else (
        " For a workflow with no run (a newer merge replaced it), run it on the tag: "
        "gh workflow run ci.yml --ref vX.Y.Z (also e2e.yml, windows.yml, blood.yml for Blood).")
    print(f"::error::Not ready to publish: release checks aren't all green for {a.commit[:12]}."
          f"{missing} Then re-run this job.", flush=True)
    return 1


if __name__ == "__main__":
    sys.exit(main())
