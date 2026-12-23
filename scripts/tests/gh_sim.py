#!/usr/bin/env python3
"""Fake gh for train_sim.py: the origin is a local bare Git repository."""

import json, os, re, subprocess, sys
from pathlib import Path

root = Path(os.environ["SIM"])
db = json.loads((root / "prs.json").read_text())
args = sys.argv[1:]
ws = ["CI", "Engine E2E", "Windows"]


def val(k):
    return args[args.index(k) + 1]


def say(v):
    print(json.dumps(v))


def event(s):
    with (root / "events").open("a") as f:
        print(s, file=f)


def bare(*cmd):
    return subprocess.check_output(["git", "--git-dir", str(root / "origin"), *cmd], text=True).strip()


def is_open(n):
    return not (root / f"closed-{n}").exists()


def runs(sha, branch):
    """Hosted runs exist only where a workflow's push filter starts them."""
    kind = branch.split("/")[1]
    result = []
    for i, w in enumerate({"full": ws, "windows": ["Windows"]}.get(kind, [])):
        conclusion = "failure" if (root / "hosted-red").exists() and w == "Windows" else "success"
        id = str(int(sha[:10], 16) * 4 + i)
        (root / f"run-{id}").write_text(f"{sha} {branch} {w}")
        result.append(
            dict(
                databaseId=int(id),
                workflowName=w,
                headBranch=branch,
                headSha=sha,
                status="completed",
                conclusion=conclusion,
                createdAt="2026-01-01T00:00:00Z",
                url="https://example.test/" + id,
                jobs=[dict(name=w + " job", status="completed", conclusion=conclusion, startedAt="",
                           url=f"https://example.test/{id}/job/1")],
            )
        )
    return result


def pr_data(n):
    pr = db[n]
    sha = pr["sha"]
    c = dict(
        createdAt="2025-01-01T00:00:01Z", body="QA: approved", authorAssociation="OWNER", isMinimized=False
    )
    data = dict(
        number=int(n),
        createdAt="2025-01-01T00:00:00Z",
        title="Fixture " + n,
        body="## What and why\nProtect the train.\n## How it was verified\nExercised the gate.\n"
        + "<!-- isocast-pr "
        + json.dumps(dict(branch="agent/p" + n, lane="p" + n))
        + " -->",
        url="https://example.test/pr/" + n,
        state="OPEN" if is_open(n) else "CLOSED",
        isDraft=False,
        baseRefName="main",
        headRefName="ci/p" + n,
        headRefOid=sha,
        isCrossRepository=(root / "fork").exists(),
        labels=[{"name": "needs:" + ("mac" if n in ("2", "5") and (root / "need-hw").exists() else "none")}],
        comments=[c],
        reviews=[],
    )
    if n == "6":
        data["comments"] = [dict(c, authorAssociation="NONE")]
    if (root / "verdicts").exists():
        if n == "1":
            data["comments"] = [dict(c, createdAt="2024-12-31T23:59:59Z")]
        if n == "2":
            data["reviews"] = [
                dict(c, submittedAt="2025-01-01T00:00:02Z", body="QA: changes requested", state="COMMENTED")
            ]
        if n == "4":
            data["comments"] = [dict(c, createdAt="2025-01-01T00:00:00Z")]
        if n == "7":
            data["comments"] = [dict(c, isMinimized=True)]
        if n == "8":
            data["reviews"] = [
                dict(c, submittedAt=c["createdAt"], body="QA: changes requested", state="DISMISSED")
            ]
    return data


def graphql_pr(n):
    pr = pr_data(n)
    sha = pr["headRefOid"]
    if not any("isCrossRepository" in s for s in args):
        del pr["isCrossRepository"]  # GitHub answers only what is asked
    pr["labels"] = {"nodes": pr["labels"]}
    pr["commits"] = {
        "nodes": [
            {
                "commit": {
                    "oid": sha,
                    "message": bare("log", "-1", "--format=%B", sha),
                    "committedDate": bare("log", "-1", "--format=%cI", sha),
                }
            }
        ]
    }
    for name in ("comments", "reviews"):
        pr[name] = {"nodes": pr[name], "pageInfo": {"hasPreviousPage": False, "startCursor": None}}
    return pr


if args[:2] == ["api", "graphql"] and any('expression: "main"' in s for s in args):
    # One letter per commit, newest first: g(reen) r(ed) .(running) s(uperseded).
    line = (root / "main-checks").read_text() if (root / "main-checks").exists() else "g"
    if line == "down":
        sys.exit("HTTP 502")

    def suite(w, state):
        status, conclusion = {"g": ("COMPLETED", "SUCCESS"), "r": ("COMPLETED", "FAILURE"),
                              ".": ("IN_PROGRESS", None), "s": ("COMPLETED", "CANCELLED")}[state]
        return dict(id="suite", status=status, conclusion=conclusion, createdAt="2026-01-01T00:00:00Z",
                    workflowRun=dict(event="push", url="https://example.test/run", workflow=dict(name=w)))

    commits = [
        dict(oid=str(k) * 40, messageHeadline=f"commit {k}", committedDate="2026-01-01T00:00:00Z",
             checkSuites=dict(nodes=[suite("CI", state), suite("Engine E2E", "s" if state == "s" else "g"),
                                     suite("Windows", "s" if state == "s" else "g")]))
        for k, state in enumerate(line)
    ]
    say({"data": {"repository": {"object": {"history": {"nodes": commits}}}}})
elif args[:2] == ["api", "graphql"] and "id=suite" in args:
    say({"data": {"node": {"checkRuns": {"nodes": [dict(name="tests", detailsUrl="https://example.test/job")]}}}})
elif args[:2] == ["api", "graphql"]:
    n = next((s[2:] for s in args if s.startswith("n=")), None)
    result = (
        {"pullRequest": graphql_pr(n)}
        if n
        else {"pullRequests": {"nodes": [graphql_pr(n) for n in db if is_open(n)]}}
    )
    say({"data": {"repository": result}})
elif args[:2] == ["pr", "view"]:
    fields = val("--json").split(",")
    data = pr_data(args[2])
    say({k: data[k] for k in fields})
elif args[0] == "api" and "DELETE" in args:
    bare("update-ref", "-d", args[-1].split("/git/")[1])
    event("delete " + args[-1])
elif args[0] == "api" and "/commits/" in args[1]:
    sha = args[1].rsplit("/", 1)[1]
    msg = bare("log", "-1", "--format=%B", sha)
    if (root / "wrong-tree").exists():
        msg = re.sub(r"Isocast-Tree: .*", "Isocast-Tree: " + "0" * 40, msg)
    say({"m": msg})
elif args[:2] == ["run", "list"]:
    name = re.search(r'workflowName == "(.*?)"', val("--jq"))[1]
    for r in runs(val("--commit"), val("--branch")):
        if r["workflowName"] == name:
            print(r["databaseId"])
elif args[:2] == ["run", "view"]:
    sha, branch, w = (root / ("run-" + args[2])).read_text().split(" ", 2)
    if "--json" in args:
        say(next(r for r in runs(sha, branch) if r["workflowName"] == w))
    else:
        print("fixture log")
elif args[:2] == ["pr", "close"]:
    n = args[2]
    assert is_open(n)
    event("close " + n)
    (root / ("closed-" + n)).touch()
    if "--delete-branch" in args:
        bare("update-ref", "-d", "refs/heads/ci/p" + n)
    if n == "1" and (root / "pause-close").exists():
        import time

        (root / "boundary").touch()
        time.sleep(90)
else:
    sys.exit("unknown fake gh command " + str(args))
