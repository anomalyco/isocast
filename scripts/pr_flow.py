#!/usr/bin/env python3
"""Pull requests for lanes: open them, list them, land them.

    scripts/pr.sh [--draft | --ready] [--report FILE] [--title T] [--hw H]
                  [--area A]… [--session ID] [--allow-workflow-changes]
    scripts/prs.sh [--json | --main]
    scripts/merge-pr.sh [--dry-run] [--hw N=EVIDENCE]… [--notes REF] N [N…]

Implementers commit on their agent/<lane> branch and run pr.sh: it publishes
the branch merged with main as one scanned snapshot on ci/<lane> (ci.sh
--merge-main --no-wait; the public repo never sees private history) and
opens or updates the pull request ci/<lane> -> main, its description built
from the lane's REPORT.md. That push starts no hosted checks: scripts/gate.sh
tests the branch merged with main on our own machines, and CI, Engine E2E and
Windows run on main afterwards. For a risky Windows or Linux change, run the
hosted checks first with scripts/windows-ci.sh or ci.sh --full. The description
carries a hidden marker with the lane's session id and branch, which prs.sh
shows so a coordinator can route review comments back to the implementer.

merge-pr.sh lands QA-approved pull requests into the local main (main stays
local-first), alone or as a batch; a conflict skips only that PR. It
merges them onto main in a scratch worktree (--no-ff, messages built from the
PRs) and runs the gate on exactly that tree, or reuses the evidence if the
same tree already passed. A red batch is split in halves and each half is
landed the same way. Green, it checks that the evidence is for this tree and
covers every required part, writes it into the merge messages, fast-forwards main,
publishes it (publish-snapshot.sh --push), comments with the published commit,
closes the PRs and deletes their ci/ branches. A gate that couldn't run is no
verdict: nothing lands, nothing is refused, and the same command goes on.
The merger writes the PRs' STATE notes as one docs-only commit and passes it
as --notes: it is tested and lands with them, so main moves once per batch.

After interruption, repeat the same merge-pr.sh command. Under $ISOCAST_CI_DIR
(default /Volumes/IsocastBuild/ci), merge-<command hash>.json checkpoints the
remaining groups and the landing receipt, and gate/<tree>.json the evidence.
After main advances a repeat retries only publication/PR closure, not the
merge. Every command first finishes (or refuses) interrupted landings, even
from other commands. A dry run reports such a journal without changing it.
Pass skipped PRs again once fixed.

prs.sh also says whether main itself is green (prs.sh --main: only that).

REPORT.md (default /Volumes/IsocastBuild/<lane>/scratch/REPORT.md):

    # Title of the pull request
    ## What and why
    ## How it was verified
    ## Hardware needed        none | windows-gpu | mac | linux-gpu, then detail
    ## STATE notes            optional: lines for docs/STATE.md (the merger applies them)
    ## Area                   optional: engine, ui, plugins, streaming, ci, release
    ## Linked issue           optional
    ## Screenshots            optional (required for UI changes by PR checks)
"""

import argparse
import contextlib
import datetime
import fcntl
import glob
import hashlib
import json
import os
import re
import subprocess
import sys
import tempfile

REPO = "anomalyco/isocast"
REMOTE = f"https://github.com/{REPO}.git"
WORKFLOWS = ("CI", "Engine E2E", "Windows")
HARDWARE = ("none", "windows-gpu", "mac", "linux-gpu")
AREAS = ("engine", "ui", "plugins", "streaming", "ci", "release")
MARKER = re.compile(r"<!--\s*isocast-pr\s+(\{.*?\})\s*-->", re.DOTALL)
QA_VERDICT = re.compile(r"^\s*\**QA:\s*(approved|changes requested)\b", re.IGNORECASE)
LANE_RE = re.compile(r"^(?![.-])[A-Za-z0-9._-]+(?<![.-])$")
SCRIPTS = os.path.dirname(os.path.abspath(__file__))
CI_DIR = os.environ.get("ISOCAST_CI_DIR", "/Volumes/IsocastBuild/ci")
MERGE_DIR = os.environ.get("ISOCAST_MERGE_DIR", "/Volumes/IsocastBuild/merge")
PUBLIC_DIR = os.environ.get("ISOCAST_PUBLIC_DIR", os.path.expanduser("~/dev/isocast-public"))
# A neutral directory for gh, so it never reads a local checkout's remotes.
GH_CWD = tempfile.gettempdir()


class Refused(Exception):
    pass


def log(msg):
    print(msg, file=sys.stderr, flush=True)


def run(cmd, cwd=None, check=True, env=None):
    p = subprocess.run(cmd, cwd=cwd, env=env, text=True, capture_output=True)
    if check and p.returncode != 0:
        raise Refused(f"{' '.join(cmd[:4])}… failed ({p.returncode}): {(p.stderr or p.stdout).strip()[-800:]}")
    return p.stdout.strip()


def git(*args, cwd=None, check=True):
    return run(["git", *args], cwd=cwd or SCRIPTS, check=check)


def rev(ref, cwd=None):
    return git("rev-parse", "--verify", "--quiet", f"{ref}^{{commit}}", cwd=cwd, check=False) or None


def gh(*args, check=True):
    return run(["gh", *args], cwd=GH_CWD, check=check)


def gh_json(*args):
    out = gh(*args)
    return json.loads(out) if out else None


# ---------------------------------------------------------------- text ----

def strip_comments(text):
    return re.sub(r"<!--.*?-->", "", text or "", flags=re.DOTALL).strip()


def sections(text):
    """`## heading` -> body, lower-cased headings, plus the `# title`."""
    out, title, current = {}, None, None
    for line in text.splitlines():
        m = re.match(r"^\s{0,3}(#{1,6})\s+(.*?)\s*#*\s*$", line)
        if m and len(m.group(1)) == 1 and title is None and current is None:
            title = m.group(2).strip()
            continue
        if m and len(m.group(1)) == 2:
            current = m.group(2).strip().lower()
            out[current] = []
            continue
        if current is not None:
            out[current].append(line)
    return title, {k: "\n".join(v).strip() for k, v in out.items()}


def section(secs, name):
    for key, body in secs.items():
        if key.startswith(name):
            return body
    return None


# Template leftovers: a line that is only TODO/TBD/…, "<what changed>"-style
# multi-word brackets (single words like ci/<lane> are notation), {{…}}.
PLACEHOLDER = re.compile(r"^\s*[-*]?\s*(TODO|TBD|FIXME|XXX|\.\.\.|…)\s*$|<[a-z]+ [a-z ,.'/-]+>|\{\{.*?\}\}",
                         re.MULTILINE | re.IGNORECASE)


def real_text(text, what):
    """Text that is there and isn't a placeholder, or Refused."""
    text = strip_comments(text)
    if not text:
        raise Refused(f"{what} is empty")
    m = PLACEHOLDER.search(text)
    if m:
        raise Refused(f"{what} has a placeholder ({m.group(0)!r}); write the real text")
    return text


def scan_text(text, what):
    """publish-snapshot.sh's secret and attribution scan, on text bound for GitHub."""
    with tempfile.TemporaryDirectory() as d:
        with open(os.path.join(d, "text.md"), "w") as f:
            f.write(text)
        p = subprocess.run([os.path.join(SCRIPTS, "publish-snapshot.sh"), "--scan-only", d],
                           text=True, capture_output=True)
        if p.returncode != 0:
            raise Refused(f"{what} fails the secret/attribution scan: {p.stderr.strip()}")


def marker_of(body):
    m = MARKER.search(body or "")
    if not m:
        return None
    try:
        return json.loads(m.group(1))
    except json.JSONDecodeError:
        return None


def trailers_of(message):
    out = {"include": []}
    for line in (message or "").splitlines():
        m = re.match(r"^Isocast-(Source|Include|Main|Tree|Dirty):\s*(\S+)\s*$", line)
        if m:
            key = m.group(1).lower()
            if key == "include":
                out["include"].append(m.group(2))
            else:
                out[key] = m.group(2)
    return out


def age(stamp):
    t = datetime.datetime.fromisoformat(stamp.replace("Z", "+00:00"))
    s = (datetime.datetime.now(datetime.timezone.utc) - t).total_seconds()
    return f"{int(s // 60)}m" if s < 3600 else f"{s / 3600:.1f}h" if s < 172800 else f"{int(s // 86400)}d"


# --------------------------------------------------------- main's checks ----

# Two small queries: GitHub refuses one that asks for every commit's jobs.
MAIN_QUERY = """
query($owner: String!, $name: String!) {
  repository(owner: $owner, name: $name) { object(expression: "main") { ... on Commit {
    history(first: 20) { nodes { oid messageHeadline committedDate
      checkSuites(last: 50) { nodes { id status conclusion createdAt workflowRun { event url workflow { name } } } }
    } } } } }
}"""
FAILED_JOBS_QUERY = """
query($id: ID!) { node(id: $id) { ... on CheckSuite {
  checkRuns(first: 20, filterBy: {conclusions: [FAILURE, TIMED_OUT, STARTUP_FAILURE]}) { nodes { name detailsUrl } } } }
}"""
RUNNING, SUPERSEDED = "running", "superseded"


def commit_checks(commit, workflows=WORKFLOWS, events=("PUSH", "WORKFLOW_DISPATCH")):
    """(green | red | running | superseded, [(workflow, red check suite)]) of a public main commit."""
    newest = {}
    for s in sorted(commit["checkSuites"]["nodes"], key=lambda s: s["createdAt"]):
        run = s["workflowRun"]
        if run and run["event"].upper() in events and s["conclusion"] not in ("CANCELLED", "SKIPPED"):
            newest[run["workflow"]["name"]] = s
    states, red = [], []
    for w in workflows:
        s = newest.get(w)
        if s is None:
            states.append(SUPERSEDED)
        elif s["status"] != "COMPLETED":
            states.append(RUNNING)
        elif s["conclusion"] == "SUCCESS":
            states.append("green")
        else:
            states.append("red")
            red.append((w, s))
    return next((s for s in ("red", RUNNING, SUPERSEDED) if s in states), "green"), red


def failed_jobs(red):
    out = []
    for workflow, suite in red:
        data = gh_json("api", "graphql", "-F", f"id={suite['id']}", "-f", "query=" + FAILED_JOBS_QUERY)
        jobs = data["data"]["node"]["checkRuns"]["nodes"] or [
            {"name": suite["conclusion"].lower(), "detailsUrl": suite["workflowRun"]["url"]}]
        out += [{"workflow": workflow, "job": j["name"], "url": j["detailsUrl"]} for j in jobs]
    return out


def main_status():
    """Whether public main is green: the newest commit with a verdict decides.
    Read through GraphQL, which has its own rate limit."""
    owner, name = REPO.split("/")
    data = gh_json("api", "graphql", "-F", f"owner={owner}", "-F", f"name={name}", "-f", "query=" + MAIN_QUERY)
    commits = data["data"]["repository"]["object"]["history"]["nodes"]
    seen = [(c, *commit_checks(c)) for c in commits]

    def brief(c):
        return {"commit": c["oid"], "title": c["messageHeadline"], "at": c["committedDate"]}

    out = {"newest": brief(commits[0]), "newest_state": seen[0][1], "state": "unknown", "failed": []}
    verdicts = [x for x in seen if x[1] in ("green", "red")]
    if verdicts:
        decided, out["state"], red = verdicts[0]
        out["failed"] = failed_jobs(red)
        out["decided_by"] = brief(decided)
        since = decided
        for c, state, _ in verdicts:
            if state != out["state"]:
                break
            since = c
        out["since"] = brief(since)
        out["last_green"] = next((brief(c) for c, state, _ in verdicts if state == "green"), None)
    nightly = [(c, *commit_checks(c, ("Packages",), ("SCHEDULE", "WORKFLOW_DISPATCH"))) for c in commits]
    out["packages"] = next(({"state": state, "failed": failed_jobs(red), **brief(c)} for c, state, red in nightly
                            if state in ("green", "red")), None)
    return out


def main_lines(m):
    def at(c):
        return f"{c['commit'][:12]} ({c['title'][:60]}, {age(c['at'])} ago)"
    if m["state"] == "unknown":
        lines = [f"main: no verdict yet; the newest is {at(m['newest'])}, {m['newest_state']}"]
    else:
        lines = [f"main: {m['state'].upper()} since {at(m['since'])}"]
        lines += [f"  {f['workflow']}: {f['job']}: {f['url']}" for f in m["failed"]]
        if m["state"] == "red":
            lines.append(f"  last green: {at(m['last_green']) if m['last_green'] else 'none in the last 20 commits'}")
        if m["newest"]["commit"] != m["decided_by"]["commit"]:
            lines.append(f"  the newest, {at(m['newest'])}, is {m['newest_state']}")
    if m["packages"]:
        lines.append(f"nightly packages: {m['packages']['state'].upper()} on {at(m['packages'])}")
        lines += [f"  {f['job']}: {f['url']}" for f in m["packages"]["failed"]]
    return lines


def say_main(out=log):
    """Main's state, before other output. GitHub not answering is said, not fatal."""
    try:
        m = main_status()
    except (Refused, KeyError, TypeError, IndexError) as e:
        out(f"main: unknown (GitHub didn't answer: {str(e)[-200:]})")
        return None
    for line in main_lines(m):
        out(line)
    return m


# ------------------------------------------------------------------ pr ----

def area_from_paths(paths):
    found = set()
    for p in paths:
        if p.startswith(("crates/isocast-rune/", "assets/fonts/", "assets/Isocast.icon/")):
            found.add("ui")
        elif p.startswith(("crates/isocast-plugin", "examples/plugins")):
            found.add("plugins")
        elif p.startswith(("scripts/release", "scripts/sparkle", "scripts/dmg", "scripts/package-")):
            found.add("release")
        elif p.startswith((".github/", "scripts/")):
            found.add("ci")
        elif p.startswith("crates/") or p.startswith("Cargo."):
            found.add("engine")
    return sorted(found) or (["documentation"] if all(p.endswith(".md") for p in paths) else ["engine"])


def ensure_labels(names):
    have = {l["name"] for l in gh_json("label", "list", "--repo", REPO, "--limit", "200", "--json", "name")}
    for name in names:
        if name not in have:
            color = "ededed" if name == "needs:none" else "c5def5"
            desc = "No hardware qualification needed" if name == "needs:none" else \
                f"QA qualifies it on {name[6:]} hardware (hw-batch) before merge"
            gh("label", "create", name, "--repo", REPO, "--color", color, "--description", desc)


def cmd_pr(a):
    top = git("rev-parse", "--show-toplevel", cwd=os.getcwd())
    branch = git("branch", "--show-current", cwd=top)
    if not branch or branch == "main":
        raise Refused(f"pr: run from a lane's branch, not {branch or 'a detached HEAD'}")
    lane = branch.rsplit("/", 1)[-1]
    if not LANE_RE.match(lane) or lane.endswith(".lock") or lane in ("full", "windows"):
        raise Refused(f"pr: branch {branch} doesn't make a valid ci/<lane> name")
    if git("status", "--porcelain", cwd=top):
        raise Refused("pr: the worktree has uncommitted changes; commit them (pr.sh publishes commits only)")
    source = rev("HEAD", cwd=top)
    commits = git("log", "--no-merges", "--format=- %h %s", f"main..{source}", cwd=top)
    if not commits:
        raise Refused(f"pr: {branch} has no commits that main doesn't have")
    report = a.report or f"/Volumes/IsocastBuild/{lane}/scratch/REPORT.md"
    if not os.path.isfile(report):
        raise Refused(f"pr: no REPORT at {report} (pass --report FILE); its format is in scripts/pr_flow.py")
    title, secs = sections(open(report).read())
    title = a.title or title
    if not title:
        raise Refused(f"pr: {report} needs a '# Title' line (or pass --title)")
    real_text(title, "the title")
    what = real_text(section(secs, "what and why") or "", f"{report} '## What and why'")
    verified = real_text(section(secs, "how it was verified") or "", f"{report} '## How it was verified'")
    hw_text = a.hw or strip_comments(section(secs, "hardware needed") or "")
    hw = hw_text.split()[0].strip("`*").lower() if hw_text else ""
    if hw not in HARDWARE:
        raise Refused(f"pr: '## Hardware needed' (or --hw) must start with one of {', '.join(HARDWARE)}; got {hw!r}")
    hw_detail = hw_text.split(None, 1)[1].strip(" -—:") if len(hw_text.split(None, 1)) > 1 else ""
    state = strip_comments(section(secs, "state notes") or "")
    if state:
        real_text(state, f"{report} '## STATE notes'")
    areas = a.area or [x.strip().lower().removeprefix("area:") for x in
                       re.split(r"[,\s]+", strip_comments(section(secs, "area") or "")) if x.strip()]
    if not areas:
        paths = git("diff", "--name-only", f"main...{source}", cwd=top).splitlines()
        areas = area_from_paths(paths)
    for x in areas:
        if x not in AREAS and x != "documentation":
            raise Refused(f"pr: unknown area {x!r}; valid: {', '.join(AREAS)}")
    session = a.session or os.environ.get("OPENCODE_SESSION_ID") or os.environ.get("CLAUDE_SESSION_ID")
    if not session:
        raise Refused("pr: no session id (OPENCODE_SESSION_ID isn't set); pass --session ID")
    labels = [x if x == "documentation" else f"area:{x}" for x in areas] + [f"needs:{hw}"]

    def body(snapshot, trail):
        parts = []
        if strip_comments(section(secs, "linked issue") or ""):
            parts += ["## Linked issue", "", strip_comments(section(secs, "linked issue")), ""]
        parts += ["## What and why", "", what, "", "## How it was verified", "", verified, ""]
        if strip_comments(section(secs, "screenshots") or ""):
            parts += ["## Screenshots", "", strip_comments(section(secs, "screenshots")), ""]
        parts += ["## Hardware needed", "", f"`{hw}`" + (f": {hw_detail}" if hw_detail else ""), "",
                  "## STATE notes", "", state or "None.", "",
                  "## Commits", "", commits, "",
                  "## Snapshot", "",
                  f"`{snapshot[:12]}` on `ci/{lane}`: `{branch}` at `{source[:12]}`, containing main "
                  f"`{(trail.get('main') or '')[:12]}`. scripts/gate.sh tests it merged with main before it lands.", "",
                  "<!-- isocast-pr " + json.dumps({"session": session, "branch": branch, "lane": lane}) + " -->"]
        return "\n".join(parts) + "\n"

    scan_text(title + "\n" + body("0" * 40, {}), "the pull request")
    if a.dry_run:
        print(body("0" * 40, {}))
        print(f"pr: dry run: title {title!r}, labels {labels}; nothing published")
        return 0

    cmd = [os.path.join(SCRIPTS, "ci.sh"), "--source", source, "--merge-main", "--no-wait", "--lane", lane]
    if a.allow_workflow_changes:
        cmd.append("--allow-workflow-changes")
    p = subprocess.run(cmd, cwd=top)
    if p.returncode != 0:
        raise Refused(f"pr: ci.sh couldn't publish the candidate (exit {p.returncode})")
    snapshot = open(os.path.join(CI_DIR, lane, "pushed")).read().strip()
    msg = gh_json("api", f"repos/{REPO}/commits/{snapshot}", "--jq", "{m: .commit.message}")["m"]
    text = body(snapshot, trailers_of(msg))
    scan_text(text, "the pull request")
    ensure_labels(labels)
    with tempfile.NamedTemporaryFile("w", suffix=".md", delete=False) as f:
        f.write(text)
    try:
        open_prs = gh_json("pr", "list", "--repo", REPO, "--head", f"ci/{lane}", "--state", "open",
                           "--json", "number,url,isDraft,labels")
        if open_prs:
            pr = open_prs[0]
            stale = [l["name"] for l in pr["labels"]
                     if l["name"].startswith(("needs:", "area:")) and l["name"] not in labels]
            args = ["pr", "edit", str(pr["number"]), "--repo", REPO, "--title", title, "--body-file", f.name]
            for l in labels:
                args += ["--add-label", l]
            for l in stale:
                args += ["--remove-label", l]
            gh(*args)
            if a.ready and pr["isDraft"]:
                gh("pr", "ready", str(pr["number"]), "--repo", REPO)
            elif a.draft and not pr["isDraft"]:
                gh("pr", "ready", str(pr["number"]), "--repo", REPO, "--undo")
            url = pr["url"]
            log(f"pr: updated #{pr['number']} with snapshot {snapshot[:12]}")
        else:
            args = ["pr", "create", "--repo", REPO, "--base", "main", "--head", f"ci/{lane}",
                    "--title", title, "--body-file", f.name]
            for l in labels:
                args += ["--label", l]
            if not a.ready:
                args.append("--draft")
            url = gh(*args).splitlines()[-1]
            log(f"pr: opened {'' if a.ready else 'draft '}pull request with snapshot {snapshot[:12]}")
    finally:
        os.unlink(f.name)
    print(url)
    return 0


# ----------------------------------------------------------------- prs ----

QA_FIELDS = {
    'comments': 'body createdAt authorAssociation isMinimized',
    'reviews': 'body submittedAt authorAssociation isMinimized state',
}
PR_FIELDS = """
    number title url isDraft body state createdAt baseRefName headRefName headRefOid isCrossRepository
    labels(first: 20) { nodes { name } }
    commits(last: 1) { nodes { commit { oid message committedDate } } }
""" + '\n'.join(name + '(last: 100) { pageInfo { hasPreviousPage startCursor } nodes { ' + fields + ' } }'
                 for name, fields in QA_FIELDS.items())

PRS_QUERY = """
query($owner: String!, $name: String!) {
  repository(owner: $owner, name: $name) {
    pullRequests(states: OPEN, baseRefName: "main", first: 100, orderBy: {field: CREATED_AT, direction: ASC}) {
      nodes { """ + PR_FIELDS + """ }
    }
  }
}"""


def query_pr(number, fields, before=None):
    owner, name = REPO.split('/')
    args = ['-F', f'owner={owner}', '-F', f'name={name}', '-F', f'n={number}']
    cursor = ''
    if before is not None:
        cursor = ', $before: String!'
        args += ['-f', f'before={before}']
    query = ('query($owner: String!, $name: String!, $n: Int!' + cursor + ') { repository(owner:$owner, name:$name) '
             '{ pullRequest(number:$n) { ' + fields + ' } } }')
    return gh_json('api', 'graphql', *args, '-f', 'query=' + query)['data']['repository']['pullRequest']


def head_commit(pr):
    last = (pr['commits']['nodes'] or [{}])[-1].get('commit') or {}
    return last if last.get('oid') == pr['headRefOid'] else {}


def qa_verdict(pr):
    """Same head, cutoff, trusted authors and latest-verdict rule for listing and landing."""
    committed = head_commit(pr).get('committedDate')
    if not committed:
        return None
    cutoff = datetime.datetime.fromisoformat(committed.replace('Z', '+00:00'))
    verdicts = []
    for name, fields in QA_FIELDS.items():
        page = pr[name]
        while True:
            for c in page['nodes']:
                m = QA_VERDICT.match(c.get('body') or '')
                stamp = c.get('submittedAt') if name == 'reviews' else c.get('createdAt')
                if (not m or not stamp or c['authorAssociation'] not in ('OWNER', 'MEMBER', 'COLLABORATOR') or
                        c['isMinimized'] or c.get('state') in ('DISMISSED', 'PENDING')):
                    continue
                when = datetime.datetime.fromisoformat(stamp.replace('Z', '+00:00'))
                if when > cutoff:
                    # On a same-second tie, changes requested wins, not approval.
                    verdicts.append((when, 'approved' if m[1].lower() == 'approved' else 'changes'))
            if not page['pageInfo']['hasPreviousPage']:
                break
            more = query_pr(pr['number'], 'headRefOid ' + name + '(last:100, before:$before) '
                            '{ pageInfo { hasPreviousPage startCursor } nodes { ' + fields + ' } }',
                            page['pageInfo']['startCursor'])
            if more['headRefOid'] != pr['headRefOid']:
                return None
            page = more[name]
    return max(verdicts)[1] if verdicts else None


def gate_state(main, tip):
    """What the gate said about TIP merged with MAIN: green, red or -."""
    tree = merge_tree(main, tip) if main and tip else None
    gate = gate_module()
    evidence = tree and gate.read_evidence(tree)
    if not evidence or evidence.get("partial"):
        return "-"
    if any(p.get("ok") is not True for p in evidence.get("parts") or []):
        return "red"
    wanted = gate.required_names(gate.REPO, main, tree=tree) if hasattr(gate, "required_names") else gate.names()
    return "green" if gate.evidence_problem(evidence, tree, wanted) is None else "-"


def cmd_prs(a):
    if a.main:
        m = say_main(print)
        return {"green": 0, "red": 1}.get(m and m["state"], 2)
    owner, name = REPO.split("/")
    data = gh_json("api", "graphql", "-F", f"owner={owner}", "-F", f"name={name}", "-f", "query=" + PRS_QUERY)
    prs = data["data"]["repository"]["pullRequests"]["nodes"]
    main = rev("main")
    rows = []
    for pr in prs:
        pr["labels"] = pr["labels"]["nodes"]
        mk = marker_of(pr["body"]) or {}
        trail = trailers_of(head_commit(pr).get('message', '')) if head_commit(pr) else {}
        review = qa_verdict(pr)
        hw = ",".join(l["name"][6:] for l in pr["labels"] if l["name"].startswith("needs:")) or "?"
        branch_tip = rev(mk["branch"]) if mk.get("branch") else None
        tested = gate_state(main, branch_tip)
        fresh = "-" if not trail else (
            "stale" if trail.get("main") != main else
            "moved" if branch_tip and trail.get("source") != branch_tip else "ok")
        rows.append({"number": pr["number"], "title": pr["title"], "draft": pr["isDraft"], "gate": tested,
                     "main": fresh, "review": review or "-", "hardware": hw,
                     "age": age(pr["createdAt"]), "session": mk.get("session"), "branch": mk.get("branch"),
                     "url": pr["url"]})
    if a.json:
        print(json.dumps(rows, indent=2))
        return 0
    say_main(print)
    if not rows:
        print("no open pull requests")
        return 0
    print(f"{'#':>4}  {'gate':5}  {'main':5}  {'review':8}  {'hw':11}  {'age':5}  "
          f"{'session':30}  {'branch':24}  title")
    for r in rows:
        print(f"{r['number']:>4}  {r['gate']:5}  {r['main']:5}  {r['review']:8}  "
              f"{r['hardware']:11}  {r['age']:5}  {(r['session'] or '-'):30}  {(r['branch'] or '-'):24}  "
              f"{'[draft] ' if r['draft'] else ''}{r['title']}")
    print("gate: scripts/gate.sh on the branch merged with current main (- not run). main: ok, stale (older main), "
          "moved (branch has commits since its snapshot).")
    return 0


# --------------------------------------------------------------- merge ----

def load(number):
    pr = query_pr(number, PR_FIELDS)
    if not pr:
        raise Refused(f'no such PR: #{number}')
    pr['labels'] = pr['labels']['nodes']
    pr['approved'] = qa_verdict(pr) == 'approved'
    n = f"#{number}"
    if pr["isCrossRepository"]:
        raise Refused(f"{n} comes from a fork; only this repository's ci/ branches, opened by pr.sh, land here")
    if pr["state"] != "OPEN":
        raise Refused(f"{n} is {pr['state'].lower()}")
    if pr["isDraft"]:
        raise Refused(f"{n} is a draft; the implementer marks it ready (pr.sh --ready)")
    if pr["baseRefName"] != "main" or not pr["headRefName"].startswith("ci/"):
        raise Refused(f"{n} must be ci/<lane> -> main (it is {pr['headRefName']} -> {pr['baseRefName']})")
    mk = marker_of(pr["body"])
    if not mk or not mk.get("branch"):
        raise Refused(f"{n} has no isocast-pr marker; it wasn't opened by pr.sh")
    pr["marker"] = mk
    pr["lane"] = pr["headRefName"][3:]
    _, secs = sections(pr["body"])
    pr["what"] = real_text(section(secs, "what and why") or "", f"{n}'s 'What and why'")
    pr["verified"] = real_text(section(secs, "how it was verified") or "", f"{n}'s 'How it was verified'")
    real_text(pr["title"], f"{n}'s title")
    state = strip_comments(section(secs, "state notes") or "")
    pr["state_notes"] = "" if state.rstrip(".").lower() == "none" else state
    pr["hw"] = [l["name"][6:] for l in pr["labels"] if l["name"].startswith("needs:")]
    if len(pr["hw"]) != 1 or pr["hw"][0] not in HARDWARE:
        raise Refused(f"{n} needs exactly one needs:<{'|'.join(HARDWARE)}> label (has {pr['hw']})")
    pr["hw"] = pr["hw"][0]
    pr["tip"] = rev(mk["branch"])
    if not pr["tip"]:
        raise Refused(f"{n}'s branch {mk['branch']} isn't in this repo")
    refresh(pr, pr['headRefOid'])
    if pr["trail"].get("source") != pr["tip"]:
        raise Refused(f"{n}: {mk['branch']} ({pr['tip'][:12]}) has moved since its snapshot "
                      f"(built from {(pr['trail'].get('source') or 'unknown')[:12]}); the implementer runs pr.sh")
    return pr


def refresh(pr, snapshot=None):
    """Read the PR's latest snapshot (or SNAPSHOT) and its provenance trailers."""
    snapshot = snapshot or gh_json("pr", "view", str(pr["number"]), "--repo", REPO,
                                   "--json", "headRefOid")["headRefOid"]
    msg = gh_json("api", f"repos/{REPO}/commits/{snapshot}", "--jq", "{m: .commit.message}")["m"]
    pr["snapshot"], pr["trail"] = snapshot, trailers_of(msg)
    if pr["trail"].get("dirty"):
        raise Refused(f"#{pr['number']}'s snapshot has uncommitted edits (Isocast-Dirty); run pr.sh")
    if not pr["trail"].get("tree") or not pr["trail"].get("source"):
        raise Refused(f"#{pr['number']}'s snapshot {snapshot[:12]} has no provenance trailers; run pr.sh again")


def gate_module(root=None):
    """scripts/gate.py of the checkout at ROOT (default: this one)."""
    import importlib.util
    path = os.path.join(root or os.path.dirname(SCRIPTS), "scripts", "gate.py")
    spec = importlib.util.spec_from_file_location("gate", path)
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


class Train(dict):
    """Atomic, command-scoped journal. The merger lock serializes all writers."""
    def __init__(self, path, lock, numbers=()):
        self.path = path
        self.lock = (lock.f.fileno(),) if lock else ()
        super().__init__(phase="new", numbers=list(dict.fromkeys(numbers)), refused=[])
        if os.path.isfile(path):
            try:
                with open(path) as f:
                    data = json.load(f)
                if 'phase' not in data:
                    raise ValueError('missing phase')
                self.update(data)
            except (OSError, ValueError, TypeError) as e:
                raise Refused(f"merge: cannot inspect journal {path}: {e}") from e

    def save(self, **changes):
        self.update(changes)
        if self.lock:
            os.makedirs(CI_DIR, exist_ok=True)
            with tempfile.NamedTemporaryFile('w', dir=CI_DIR, delete=False) as f:
                json.dump(self, f)
            os.replace(f.name, self.path)


def remote_head(branch):
    out = run(["git", "ls-remote", REMOTE, f"refs/heads/{branch}"])
    return out.split()[0] if out else None


def merge_all(wt, base, merges):
    """Merge each (commit, message) onto BASE in WT with --no-ff; the merged commit."""
    git('reset', '--quiet', '--hard', base, cwd=wt)
    for commit, message in merges:
        p = subprocess.run(['git', 'merge', '--quiet', '--no-ff', '-m', message, commit], cwd=wt,
                           text=True, capture_output=True)
        if p.returncode:
            raise Refused(f"merge: {message.splitlines()[0]}: {commit[:12]} doesn't merge with main {base[:12]}: "
                          f"{(p.stdout or p.stderr).strip()[-300:]}")
    return rev('HEAD', cwd=wt)


def run_gate(train, wt, tree, allow_changes):
    """The gate on the tree checked out in WT: its evidence, or None if it is red.
    No verdict, or evidence that doesn't prove this tree, is Refused."""
    # From this checkout: the candidate's own list could leave out what it changes.
    changed = git('diff', '--no-renames', '--name-only', 'main', 'HEAD', '--', *gate_module().DEFINITION, cwd=wt).splitlines()
    if changed and not allow_changes:
        raise Refused(f"merge: the candidate changes what tests or lands it ({', '.join(changed[:5])}); review that, "
                      "then pass --allow-workflow-changes")
    gate = gate_module(wt)
    train.save(phase='testing', tree=tree)
    log(f"merge: the gate on tree {tree[:12]}")
    code = subprocess.run([os.path.join(wt, 'scripts/gate.sh'), '--here'], cwd=wt, pass_fds=train.lock).returncode
    if code == gate.RED:
        return None
    if code != gate.GREEN:
        raise Refused(f"merge: the gate gave no verdict on tree {tree[:12]}; nothing landed. Repeat this command")
    evidence = gate.read_evidence(tree)
    wanted = gate.required_names(wt, tree=tree) if hasattr(gate, "required_names") else gate.names()
    problem = gate.evidence_problem(evidence, tree, wanted)
    if problem:
        raise Refused(f"merge: the evidence for tree {tree[:12]} proves nothing: {problem}")
    return evidence


def why_red(tree):
    evidence = gate_module().read_evidence(tree) or {}
    red = [f"{p['name']}: {p.get('failure', 'failed')}" for p in evidence.get('parts', []) if not p['ok']]
    return '; '.join(red) or "the secret scan failed (above)"


def main_worktree():
    out = git("worktree", "list", "--porcelain")
    path = None
    for line in out.splitlines():
        if line.startswith("worktree "):
            path = line[9:]
        elif line == "branch refs/heads/main":
            return path
    return None


def merge_message(pr, proof, hw_evidence):
    # Check human-authored fields, not `proof`: a retried test's first_failure
    # line can legitimately contain Rust types like <dyn Error> or {{...}}.
    authored = [f"Merge {pr['marker']['branch']}: {pr['title']} (#{pr['number']})", "",
                "What and why:", pr["what"], "", "Verified:", pr["verified"]]
    hw_lines = [f"Hardware ({pr['hw']}): {hw_evidence[pr['number']]}"] if pr["hw"] != "none" else []
    real_text("\n".join(authored + hw_lines), f"the merge message for #{pr['number']}")
    lines = [*authored, "", proof, *hw_lines, "", f"PR: {pr['url']}"]
    return "\n".join(lines) + "\n"


class MergeLock:
    def __enter__(self):
        path = os.path.join(git("rev-parse", "--git-common-dir", cwd=SCRIPTS), "isocast-merge.lock")
        if not os.path.isabs(path):
            path = os.path.join(SCRIPTS, path)
        self.f = open(path, "a")
        try:
            fcntl.flock(self.f, fcntl.LOCK_EX | fcntl.LOCK_NB)
        except BlockingIOError:
            log(f"merge: waiting for another merge-pr.sh ({path})")
            fcntl.flock(self.f, fcntl.LOCK_EX)
        return self

    def __exit__(self, *exc):
        self.f.close()


@contextlib.contextmanager
def staging_tree(base):
    wt = os.path.join(MERGE_DIR, 'wt')
    os.makedirs(MERGE_DIR, exist_ok=True)
    if os.path.exists(wt):
        git('worktree', 'remove', '--force', wt)
    git('worktree', 'add', '--detach', wt, base)
    try:
        yield wt
    finally:
        git('worktree', 'remove', '--force', wt, check=False)


def ancestor(old, new, cwd=None):
    code = subprocess.run(['git', 'merge-base', '--is-ancestor', old, new], cwd=cwd or SCRIPTS).returncode
    if code not in (0, 1):
        raise Refused(f'merge: could not check ancestry of {old} and {new}')
    return code == 0


def published_landing(train, main):
    """Recovery proof across two unrelated histories; never push to obtain it."""
    merged = train['receipt']['merged']
    if not ancestor(merged, main):
        raise Refused(f'merge: {merged} is not on main; inspect {train.path}')
    if train['phase'] == 'closing':
        # This receipt was written only after verifying the push.
        published = train['published']
    else:
        # publish-snapshot records the private ref BEFORE pushing. Neither that
        # marker nor local public HEAD alone proves anything reached GitHub.
        try:
            with open(os.path.join(PUBLIC_DIR, '.git', 'isocast-published')) as f:
                private = f.read().strip()
        except FileNotFoundError:
            log('merge: no private-to-public publication marker')
            return None
        if not re.fullmatch('[0-9a-f]{40}', private) or not rev(private) or not ancestor(merged, private):
            log(f'merge: last publication marker does not include {merged[:12]}')
            return None
        published = rev('HEAD', cwd=PUBLIC_DIR)
        if not published:
            return None
        # Bind the marker to an actual public tree, including export-ignore;
        # this also works when a later publication included the private merge.
        with tempfile.TemporaryDirectory(dir=CI_DIR) as d:
            top = git('rev-parse', '--show-toplevel')  # git archive from scripts/ would export only that subtree
            # Not a pipe: tar can stop reading before git writes the last padding, which kills git.
            with tempfile.NamedTemporaryFile(dir=CI_DIR, suffix='.tar') as tar:
                if (subprocess.run(['git', 'archive', '-o', tar.name, private], cwd=top).returncode
                        or subprocess.run(['tar', '-xf', tar.name], cwd=d).returncode):
                    raise Refused(f'merge: could not verify public export of {private}')
            git('init', '-q', cwd=d)
            git('add', '--force', '-A', cwd=d)
            expected = git('write-tree', cwd=d)
            actual = git('rev-parse', f'{published}^{{tree}}', cwd=PUBLIC_DIR)
            if expected != actual:
                log(f'merge: marker exports tree {expected[:12]}, public checkout has {actual[:12]}')
                return None
    remote = remote_head('main')
    if not remote:
        return None
    if not rev(remote, cwd=PUBLIC_DIR):
        git('fetch', '--quiet', '--no-tags', REMOTE, remote, cwd=PUBLIC_DIR)
    if not ancestor(published, remote, PUBLIC_DIR):
        log(f'merge: {published[:12]} is not on public main {remote[:12]}')
        return None
    return published


def finish_landing(train, wt=None):
    """After the checked ff, publishing the same tree is idempotent. Never merge here."""
    receipt = train['receipt']
    merged = receipt['merged']
    if wt is None:
        main = rev('main')
        published = published_landing(train, main)
        if published:
            train.save(phase='closing', published=published)
        elif train['phase'] == 'closing' or main != merged:
            raise Refused(f'merge: cannot prove {merged} was published; inspect {train.path} before another train')
    if train['phase'] == 'landing':
        if rev('main') != merged:
            raise Refused(f"merge: cannot recover publication of {merged}: main moved; inspect {train.path}")
        with (contextlib.nullcontext(wt) if wt else staging_tree(merged)) as wt:
            cmd = [os.path.join(wt, 'scripts', 'publish-snapshot.sh'), '--push', receipt['message']]
            if subprocess.run(cmd, env=dict(os.environ, ISOCAST_PUBLIC_REF=merged), pass_fds=train.lock).returncode:
                raise Refused(f"merge: publication incomplete; main is {merged}; repeat this command")
        published = git('rev-parse', 'HEAD', cwd=PUBLIC_DIR)
        if remote_head('main') != published:
            raise Refused(f"merge: public main is not the published {published}")
        train.save(phase='closing', published=published)
    url = f"https://github.com/{REPO}/commit/{train['published']}"
    for pr in receipt['prs']:
        n = str(pr['number'])
        actual = gh_json('pr', 'view', n, '--repo', REPO, '--json', 'state,headRefOid')
        if actual['state'] == 'OPEN':
            others = ', '.join(f"#{p['number']}" for p in receipt['prs'] if p != pr)
            comment = (f"Merged into main as `{merged[:12]}`" + (f" with {others}" if others else '') +
                       f" and published as {url}.\n\n{receipt['proof']}")
            # Close for the proven, published merge but preserve a newer branch.
            delete = ['--delete-branch'] if actual['headRefOid'] == pr['snapshot'] else []
            gh('pr', 'close', n, '--repo', REPO, '--comment', comment, *delete)
            log(f"merge: closed #{n}")
        if pr['state_notes'] and not receipt['notes']:
            print(f"STATE notes from #{n} (apply to docs/STATE.md with the next batch's --notes):\n{pr['state_notes']}\n")
    print(f"merged {', '.join('#' + str(p['number']) for p in receipt['prs'])} -> {url}")
    train.save(phase='ready', queue=train['queue'][1:], notes=None, receipt=None,
               landed=train.get('landed', []) + [p['number'] for p in receipt['prs']])


def land_tested(train, group, wt, base, evidence, hw_evidence):
    """Merge GROUP, whose merge onto BASE is the tree EVIDENCE proves, into main and publish.
    The pending STATE-notes commit is merged last, in the same publish.
    Returns False when main moved meanwhile (the caller starts over)."""
    notes_ref, tree = train['notes'], evidence['tree']
    proof = gate_module(wt).describe(evidence)
    numbers = ', '.join(f"#{pr['number']}" for pr in group)
    merges = [(pr['tip'], merge_message(pr, proof, hw_evidence)) for pr in group]
    if notes_ref:
        merges.append((notes_ref, f"STATE notes for {numbers}\n\nApplied by the merger in the same publish "
                                  f"(tested in tree {tree[:12]}).\n"))
    merged = merge_all(wt, base, merges)
    if merged == base:
        raise Refused(f'merge: {numbers} already in main at {base[:12]}; refusing to land again')
    if git('rev-parse', f'{merged}^{{tree}}') != tree:
        raise Refused(f"the merge's tree isn't the tree the gate tested ({tree[:12]})")
    for pr in group:
        latest = load(pr['number'])
        if any(pr[k] != latest[k] for k in ('tip', 'snapshot', 'hw')) or not latest['approved']:
            raise Refused(f"merge: #{pr['number']} changed while being tested; repeat this command")
    if len(group) == 1:
        message = f"{group[0]['title']} (#{group[0]['number']})\n\n{group[0]['what']}\n"
    else:
        message = f"Merge {numbers}\n\n" + ''.join(f"- {p['title']} (#{p['number']})\n" for p in group)
    if notes_ref:
        message += '\nWith their STATE notes.\n'
    scan_text(message, 'the public commit message')
    mwt = main_worktree()
    if mwt:
        if git('status', '--porcelain', '--untracked-files=no', cwd=mwt):
            raise Refused(f"the main checkout {mwt} has uncommitted changes; main is left at {base[:12]}")
        untracked = set(git('ls-files', '--others', '--exclude-standard', cwd=mwt).splitlines())
        incoming = set(git('diff', '--name-only', '--diff-filter=A', base, merged).splitlines())
        clashes = sorted(untracked & incoming)
        if clashes:
            raise Refused(f"the main checkout {mwt} has untracked files the merge would overwrite "
                          f"({', '.join(clashes[:5])}); main is left at {base[:12]}")
    if rev('main') != base:
        return False
    # The public half of the proof: no machine names.
    public_proof = (f"Tested before merging, as the exact merged tree {tree[:12]}: "
                    f"{', '.join(p['name'] for p in evidence['parts'])}. CI, Engine E2E and Windows run on main.")
    # Write the WAL record before moving main so a SIGKILL after ff recovers;
    # roll it back only when the ff itself failed without advancing main.
    train.save(phase='landing', receipt=dict(base=base, merged=merged, notes=notes_ref, message=message.strip(),
               prs=[{k: p[k] for k in ('number', 'snapshot', 'state_notes')} for p in group], proof=public_proof))
    try:
        if mwt:
            git('merge', '--ff-only', merged, cwd=mwt)
        else:
            git('update-ref', 'refs/heads/main', merged, base)
    except Refused:
        if not ancestor(merged, rev('main')):
            train.save(phase='ready', receipt=None)
        raise
    log(f"merge: main is now {merged[:12]}")
    finish_landing(train, wt)
    return True


def merge_tree(left, right):
    p = subprocess.run(['git', 'merge-tree', '--write-tree', left, right], cwd=SCRIPTS, capture_output=True, text=True)
    if p.returncode == 1:
        return None  # a content conflict, not a broken preflight
    if p.returncode:
        raise Refused(f'merge-tree failed: {p.stderr.strip()}')
    return p.stdout.splitlines()[0]


def admit(train, hw_evidence):
    batch = len(train['numbers']) > 1
    group, prefixes = [], [('main', rev('main'))]
    for n in train['queue'][0]:
        pr = load(n)
        if not pr['approved']:
            skip(train, n, 'no QA: approved verdict')
            continue
        if batch:
            tip = pr['tip']
            base, head = prefixes[0][1], prefixes[-1][1]
            tree = merge_tree(base, tip)
            if not tree:
                skip(train, n, 'conflicts with main')
                continue
            if head != base:
                tree = merge_tree(head, tip)
                if not tree:
                    other = next(label for label, commit in prefixes[1:] if not merge_tree(commit, tip))
                    skip(train, n, f'conflicts with {other}')
                    continue
            prefixes.append((f'#{n}', git('commit-tree', tree, '-p', head, '-p', tip, '-m', 'train preflight')))
        if pr['hw'] != 'none' and n not in hw_evidence:
            raise Refused(f"#{n} needs {pr['hw']} hardware: qualify it with hw-batch, then pass --hw {n}=EVIDENCE")
        group.append(pr)
    return group


def skip(train, number, reason):
    message = f'skipped: #{number} {reason}'
    log(f'merge: {message}')
    if message not in train['refused']:
        train['refused'].append(message)


def land(train, group, hw_evidence, dry_run, allow_changes):
    """Process one queue entry. Splits and completions checkpoint the rest atomically."""
    numbers = [p['number'] for p in group]
    rest, base = train['queue'][1:], rev('main')
    if dry_run:
        log(f"merge: dry run: would test {numbers} as one candidate" +
            (f" with STATE notes {train['notes'][:12]}" if train['notes'] else ''))
        return True
    with staging_tree(base) as wt:
        merges = [(pr['tip'], f"#{pr['number']}") for pr in group] + ([(train['notes'], 'STATE notes')] if train['notes'] else [])
        tree = git('rev-parse', merge_all(wt, base, merges) + '^{tree}')
        evidence = run_gate(train, wt, tree, allow_changes)
        if evidence:
            if rev('main') != base:
                log(f"merge: main moved from {base[:12]} during the gate; testing on the new main")
                return False
            return land_tested(train, group, wt, base, evidence, hw_evidence)
    if len(numbers) == 1:
        train['refused'].append(f'#{numbers[0]}: red when merged with current main: {why_red(tree)}')
        todo = []
    else:
        half = len(numbers) // 2
        todo = [numbers[:half], numbers[half:]]
        log(f'merge: the batch is red ({why_red(tree)}); bisecting {todo}')
    train.save(phase='ready', queue=todo + rest)
    return True


def state_notes_ref(ref):
    """The merger's STATE-notes commit: docs only, merging cleanly with main."""
    sha = rev(ref)
    if not sha:
        raise Refused(f"merge: --notes {ref} is not a commit here")
    base = git("merge-base", "main", sha)
    if base == sha:
        raise Refused(f"merge: --notes {ref} is already in main")
    paths = git("diff", "--name-only", base, sha).splitlines()
    if not paths or any(not p.startswith("docs/") for p in paths):
        raise Refused(f"merge: --notes {ref} must change docs/ only (it changes {', '.join(paths) or 'nothing'})")
    if subprocess.run(["git", "merge-tree", "--write-tree", "main", sha], cwd=SCRIPTS,
                      capture_output=True).returncode != 0:
        raise Refused(f"merge: --notes {ref} conflicts with main; rebase it onto main")
    return sha


def cmd_merge(a):
    hw_evidence = {}
    for item in a.hw:
        n, _, text = item.partition("=")
        if not n.isdigit() or not text.strip():
            raise Refused(f"merge: --hw takes N=EVIDENCE (what hw-batch ran and found), not {item!r}")
        hw_evidence[int(n)] = real_text(text.strip(), f"--hw {n}")
    with (contextlib.nullcontext() if a.dry_run else MergeLock()) as lock:
        key_args = {k: v for k, v in vars(a).items() if k != "dry_run"}
        key = hashlib.sha256(json.dumps(key_args, sort_keys=True).encode()).hexdigest()[:24]
        path = os.path.join(CI_DIR, f'merge-{key}.json')
        for other in sorted(glob.glob(os.path.join(CI_DIR, 'merge-*.json'))):
            prior = Train(other, lock)
            if prior['phase'] not in ('landing', 'closing'):
                continue
            if a.dry_run:
                raise Refused(f'merge: dry run: unfinished {prior["phase"]} in {other}; recovery required')
            if prior['phase'] == 'landing' and rev('main') == prior['receipt']['base']:
                if other != path:
                    orig = f" ({' '.join(prior['argv'])})" if prior.get('argv') else ''
                    raise Refused(f'merge: unfinished pre-fast-forward journal {other}; repeat its original command{orig}')
                # Before the ff: this command merges and checks again.
                prior.save(phase='ready', receipt=None)
            else:
                log(f'merge: finishing {other} ({prior["phase"]})')
                finish_landing(prior)
        m = say_main()
        if m and m['state'] == 'red':
            log("merge: main is red: land its fix first, and nothing else on top of it")
        train = Train(path, lock, a.numbers)
        if train['phase'] == 'new':
            train.save(phase='ready', queue=[train['numbers']], notes=state_notes_ref(a.notes) if a.notes else None,
                       argv=sys.argv[1:])
        elif train['phase'] == 'done' and train['refused']:
            # Retry the outstanding subset after fixes, never PRs already landed.
            pending = [n for n in train['numbers'] if n not in train.get('landed', [])]
            train.save(phase='ready', queue=[pending] if pending else [], refused=[])
        if train['notes'] and state_notes_ref(a.notes) != train['notes']:
            raise Refused('merge: --notes moved since this train started; pass its intended SHA')
        while train['queue']:
            for _attempt in range(3):
                group = admit(train, hw_evidence)
                if not group:
                    train.save(phase='ready', queue=train['queue'][1:])
                    break
                train.save(queue=[[p['number'] for p in group]] + train['queue'][1:])
                if land(train, group, hw_evidence, a.dry_run, a.allow_workflow_changes):
                    if a.dry_run:
                        train.save(queue=train['queue'][1:])
                    break
            else:
                raise Refused('merge: main kept moving; try again')
        if train['notes'] and not a.dry_run:
            log(f"merge: the STATE notes {train['notes'][:12]} didn't land; pass them again")
        for r in train['refused']:
            log(f'merge: {r}')
        train.save(phase='done')
        return 1 if train['refused'] else 0


def main():
    p = argparse.ArgumentParser(prog="pr_flow.py", description=__doc__,
                                formatter_class=argparse.RawDescriptionHelpFormatter)
    sub = p.add_subparsers(dest="cmd", required=True)
    pr = sub.add_parser("pr", help="open or update this lane's pull request")
    g = pr.add_mutually_exclusive_group()
    g.add_argument("--draft", action="store_true", help="open as, or turn it back into, a draft")
    g.add_argument("--ready", action="store_true", help="open it, or mark it, ready for review")
    pr.add_argument("--report", help="the lane's REPORT.md (default /Volumes/IsocastBuild/<lane>/scratch/REPORT.md)")
    pr.add_argument("--title")
    pr.add_argument("--hw", help=f"hardware needed: {', '.join(HARDWARE)} (overrides the REPORT)")
    pr.add_argument("--area", action="append", choices=AREAS + ("documentation",))
    pr.add_argument("--session", help="the lane's session id (default $OPENCODE_SESSION_ID)")
    pr.add_argument("--allow-workflow-changes", action="store_true")
    pr.add_argument("--dry-run", action="store_true", help="print the description; publish nothing")
    ls = sub.add_parser("prs", help="list open pull requests")
    ls.add_argument("--json", action="store_true")
    ls.add_argument("--main", action="store_true",
                    help="only whether main is green, since when, and what failed (exit 0 green, 1 red, 2 no verdict)")
    m = sub.add_parser("merge", help="land pull requests into main and publish")
    m.add_argument("numbers", nargs="+", type=int)
    m.add_argument("--hw", action="append", default=[], metavar="N=EVIDENCE",
                   help="hardware qualification evidence for a needs:<hw> PR")
    m.add_argument("--notes", metavar="REF",
                   help="a docs-only commit (the merger's STATE notes for these PRs), tested in the same candidate "
                        "and merged in the same publish, so main moves once per batch")
    m.add_argument("--allow-workflow-changes", action="store_true",
                   help="the PRs change what tests, merges or publishes them (.github/, the gate, the merge "
                        "scripts) and QA reviewed it")
    m.add_argument("--dry-run", action="store_true", help="check and say what would happen; change nothing")
    a = p.parse_args()
    try:
        return {"pr": cmd_pr, "prs": cmd_prs, "merge": cmd_merge}[a.cmd](a)
    except Refused as e:
        log(str(e))
        return 1


if __name__ == "__main__":
    sys.exit(main())
