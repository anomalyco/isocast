#!/bin/bash
# Publishes main's tracked files to the public repo as one clean commit.
#
#   scripts/publish-snapshot.sh "message"           # commit locally, don't push
#   scripts/publish-snapshot.sh --push "message"    # commit and push
#   scripts/publish-snapshot.sh --create --push "message"  # first run: make the GitHub repo (private)
#   scripts/publish-snapshot.sh --scan-only DIR     # scan an exported tree, no commit or push
#
# The public repo has its own history: this checkout's history is never
# pushed. Each run copies `git archive <ref>` into the public checkout
# (default ~/dev/isocast-public), scans it for secrets and attribution,
# and refuses to commit if anything matches.
set -euo pipefail

here="$(cd "$(dirname "$0")/.." && pwd)"
public="${ISOCAST_PUBLIC_DIR:-$HOME/dev/isocast-public}"
repo="${ISOCAST_PUBLIC_REPO:-anomalyco/isocast}"
ref="${ISOCAST_PUBLIC_REF:-main}"
push=0
create=0
scan_only=
while [ $# -gt 0 ]; do
    case "$1" in
        --push) push=1; shift ;;
        --create) create=1; shift ;;
        --scan-only)
            [ $# -ge 2 ] || { echo "publish: --scan-only needs a directory" >&2; exit 2; }
            [ -n "$2" ] || { echo "publish: --scan-only needs a nonempty directory" >&2; exit 2; }
            scan_only="$2"; shift 2 ;;
        -h|--help) sed -n 2,12p "$0"; exit 0 ;;
        *) break ;;
    esac
done
# 1. A fresh copy of the tracked files at $ref.
work="$(mktemp -d "${TMPDIR:-/tmp}/isocast-publish.XXXXXX")"
trap 'rm -rf "${work:?}"' EXIT
if [ -n "$scan_only" ]; then
    [ "$push" = 0 ] && [ "$create" = 0 ] && [ $# = 0 ] || {
        echo "publish: --scan-only cannot be combined with publishing options" >&2; exit 2;
    }
    staging="$(cd "$scan_only" && pwd)"
else
    message="${1:-Update from $(git -C "$here" rev-parse --short "$ref") ($(date +%Y-%m-%d))}"
    staging="$work/tree"
    mkdir "$staging"
    # Not a pipe: tar can stop reading before git writes the last padding, which kills git (exit 141).
    git -C "$here" archive -o "$work/tree.tar" "$ref"
    tar -xf "$work/tree.tar" -C "$staging"
    rm "$work/tree.tar"
fi

# 2. Refuse secrets, secret-like filenames, unexpected binaries and AI attribution.
# Scans raw bytes (no grep -I NUL-byte skip) and excludes only the exact path
# scripts/publish-snapshot.sh. Reports filenames, never the matching secret.
scan_tree() {
    python3 -B - "$1" <<'PY'
import os, posixpath, re, stat, sys

root = os.path.abspath(sys.argv[1])
SECRET_EXTS = {
    ".p12", ".pfx", ".p8", ".pem", ".key", ".provisionprofile", ".mobileprovision",
    ".keychain", ".keychain-db", ".jks", ".keystore", ".kdbx",
}
SECRET_NAMES = {
    ".env", ".netrc", ".npmrc", ".pypirc", ".git-credentials",
    "id_rsa", "id_dsa", "id_ecdsa", "id_ed25519", "credentials.json",
}
# One public Rune crate has the shape of an Apple app-specific password.
RUNE_CRATE_ALLOW = {"Cargo.lock", "THIRD_PARTY_NOTICES", "scripts/third-party-notices.sh"}
APPLE_PW = "(^|[^a-z-])[a-z]{4}-[a-z]{4}-[a-z]{4}-[a-z]{4}([^a-z-]|$)"
PATTERNS = [
    (APPLE_PW, re.compile(rb"(?:^|[^a-z-])[a-z]{4}-[a-z]{4}-[a-z]{4}-[a-z]{4}(?:[^a-z-]|$)", re.M)),
    ("(AKIA|ASIA)[0-9A-Z]{16}", re.compile(rb"(?:AKIA|ASIA)[0-9A-Z]{16}")),
    ("gh[pousr]_[A-Za-z0-9]{30,}", re.compile(rb"gh[pousr]_[A-Za-z0-9]{30,}")),
    ("github_pat_[A-Za-z0-9_]{30,}", re.compile(rb"github_pat_[A-Za-z0-9_]{30,}")),
    ("sk-[A-Za-z0-9_-]{30,}", re.compile(rb"(?<![A-Za-z0-9])sk-[A-Za-z0-9_-]{30,}")),
    ("xox[baprs]-[A-Za-z0-9-]{10,}", re.compile(rb"xox[baprs]-[A-Za-z0-9-]{10,}")),
    ("AIza[0-9A-Za-z_-]{35}", re.compile(rb"AIza[0-9A-Za-z_-]{35}")),
    ("AGE-SECRET-KEY-1...", re.compile(rb"AGE-SECRET-KEY-1[QPZRY9X8GF2TVDW0S3JN54KHCE6MUA7L]{20,}")),
    ("BEGIN [A-Z0-9 ]*PRIVATE KEY", re.compile(rb"BEGIN [A-Z0-9 ]*PRIVATE KEY")),
    ("rtmps?://.../(live|x|app)/<key>", re.compile(rb'rtmps?://[^ "\r\n\x00]*/(?:live|x|app)/[A-Za-z0-9_-]{16,}')),
    ("co-authored-by:", re.compile(rb"co-authored-by:", re.I)),
    ("generated with [?claude", re.compile(rb"generated with \[?claude", re.I)),
    ("[0-9]{12}, profile `", re.compile(rb"[0-9]{12}, profile `")),
]


def allowed_binary(ext, data):
    if ext == ".png":
        return data.startswith(b"\x89PNG\r\n\x1a\n")
    if ext in (".jpg", ".jpeg"):
        return data.startswith(b"\xff\xd8\xff")
    if ext == ".gif":
        return data.startswith((b"GIF87a", b"GIF89a"))
    if ext == ".webp":
        return len(data) >= 12 and data[:4] == b"RIFF" and data[8:12] == b"WEBP"
    if ext == ".ico":
        return data.startswith(b"\x00\x00\x01\x00")
    if ext == ".icns":
        return data.startswith(b"icns")
    if ext == ".wasm":
        return data.startswith(b"\x00asm")
    if ext == ".woff":
        return data.startswith(b"wOFF")
    if ext == ".woff2":
        return data.startswith(b"wOF2")
    if ext in (".ttf", ".otf"):
        return data[:4] in (b"\x00\x01\x00\x00", b"OTTO", b"true", b"ttcf")
    if ext in (".mp4", ".m4a", ".mov"):
        return len(data) >= 12 and data[4:8] == b"ftyp"
    if ext == ".wav":
        return len(data) >= 12 and data[:4] == b"RIFF" and data[8:12] == b"WAVE"
    if ext == ".flac":
        return data.startswith(b"fLaC")
    if ext == ".ogg":
        return data.startswith(b"OggS")
    if ext in (".mkv", ".webm"):
        return data.startswith(b"\x1a\x45\xdf\xa3")
    return False


def is_secret_name(name):
    lower = name.lower()
    if lower in SECRET_NAMES:
        return True
    if lower.startswith(".env.") and lower not in (".env.example", ".env.sample"):
        return True
    _, ext = os.path.splitext(lower)
    return ext in SECRET_EXTS


errors = []
bad_names = []
bad_bins = []
bad_links = []
matches = {label: [] for label, _ in PATTERNS}


def on_error(exc):
    errors.append(str(exc))


for dirpath, dirnames, filenames in os.walk(root, followlinks=False, onerror=on_error):
    dirnames.sort()
    filenames.sort()
    # Check symlinked directories without traversing them.
    for dname in list(dirnames):
        full = os.path.join(dirpath, dname)
        if os.path.islink(full):
            filenames.append(dname)
            dirnames.remove(dname)
    for fname in filenames:
        full = os.path.join(dirpath, fname)
        rel = os.path.relpath(full, root).replace(os.sep, "/")
        if is_secret_name(fname):
            bad_names.append(full)
        try:
            st = os.lstat(full)
        except OSError as exc:
            errors.append(f"{full}: {exc}")
            continue
        if stat.S_ISLNK(st.st_mode):
            try:
                target = os.readlink(full)
            except OSError as exc:
                errors.append(f"{full}: {exc}")
                continue
            norm = posixpath.normpath(posixpath.join(posixpath.dirname(rel), target))
            if os.path.isabs(target) or norm == ".." or norm.startswith("../"):
                bad_links.append(full)
            data = os.fsencode(target)
        elif stat.S_ISREG(st.st_mode):
            if rel == "scripts/publish-snapshot.sh":
                continue
            try:
                with open(full, "rb") as fh:
                    data = fh.read()
            except OSError as exc:
                errors.append(f"{full}: {exc}")
                continue
            if b"\x00" in data:
                _, ext = os.path.splitext(fname.lower())
                if not allowed_binary(ext, data):
                    bad_bins.append(full)
        else:
            errors.append(f"{full}: unsupported non-regular file")
            continue
        for label, rx in PATTERNS:
            hay = data
            if label == APPLE_PW and rel in RUNE_CRATE_ALLOW:
                hay = data.replace(b"rune-tiny-skia-path", b"[crate]")
            if rx.search(hay):
                matches[label].append(full)

failed = False
for heading, items in (
    ("publish: refused, scan error:", errors),
    ("publish: refused, secret-like filename:", bad_names),
    ("publish: refused, escaping or absolute symlink:", bad_links),
    ("publish: refused, unexpected binary file (contains NUL byte):", bad_bins),
):
    if items:
        print(heading, file=sys.stderr)
        for item in items[:5]:
            print(item, file=sys.stderr)
        failed = True
for label, _ in PATTERNS:
    items = matches[label]
    if items:
        print(f"publish: refused, a file matches /{label}/:", file=sys.stderr)
        for item in items[:5]:
            print(item, file=sys.stderr)
        failed = True
sys.exit(1 if failed else 0)
PY
}
scan_tree "$staging"
if [ -n "$scan_only" ]; then
    echo "publish: snapshot scan passed"
    exit 0
fi

# 3. The public checkout.
if [ ! -d "$public/.git" ]; then
    mkdir -p "$public"
    git -C "$public" init -q -b main
    git -C "$public" remote add origin "https://github.com/$repo.git"
fi
# By content: an edit that keeps the size and falls in the same second as the
# last snapshot looks unchanged to rsync's quick check.
rsync -a --checksum --delete --exclude .git "$staging"/ "$public"/
git -C "$public" add -A --force
if git -C "$public" diff --cached --quiet; then
    echo "publish: nothing changed since the last snapshot"
else
    # Credit outside human contributors: their commits since the last recorded
    # snapshot become Co-authored-by trailers (no unbounded/arbitrary fallback
    # when no prior marker exists). Filter bots/AI agents and scan both the
    # commit message and raw author lines before adding the trailer prefix.
    me="$(git -C "$here" config user.email)"
    last="$(cat "$public/.git/isocast-published" 2>/dev/null || true)"
    mkdir -p "$work/msg"
    printf '%s\n' "$message" >"$work/msg/message.txt"
    trailers=
    if [ -n "$last" ] && git -C "$here" cat-file -e "$last^{commit}" 2>/dev/null; then
        git -C "$here" log --no-merges --format='%an <%ae>' "$last..$ref" >"$work/raw-authors.txt"
        python3 -B - "$me" "$work/raw-authors.txt" >"$work/msg/authors.txt" <<'PY'
import re, sys
me = sys.argv[1].strip().lower()
valid = re.compile(r"^([^<>\r\n\x00-\x1f]+) <([^<>\s@\r\n\x00-\x1f]+@[^<>\s@\r\n\x00-\x1f]+\.[^<>\s@\r\n\x00-\x1f]+)>$")
bot_email = re.compile(
    r"\[bot\]|@(?:anthropic|openai|cursor|deepseek)\.com$|^noreply@google\.com$|"
    r"^(?:copilot|codex|claude|opencode|gemini|deepseek)(?:[+.-]|@)",
    re.I,
)
bot_name = re.compile(r"\[bot\]|^(?:claude|copilot|codex|opencode|gemini|deepseek)$", re.I)
seen = set()
with open(sys.argv[2], encoding="utf-8", errors="replace") as fh:
    for raw in fh:
        line = raw.rstrip("\r\n").strip()
        m = valid.match(line)
        if not m:
            continue
        name, email = m.group(1).strip(), m.group(2).lower()
        if not name or email == me or bot_email.search(email) or bot_name.search(name):
            continue
        seen.add(f"{name} <{m.group(2)}>")
for line in sorted(seen):
    print(line)
PY
    fi
    scan_tree "$work/msg"
    if [ -s "$work/msg/authors.txt" ]; then
        trailers="$(sed 's/^/Co-authored-by: /' "$work/msg/authors.txt")"
        message="$(printf '%s\n\n%s' "$message" "$trailers")"
    fi
    git -C "$public" -c user.name="$(git -C "$here" config user.name)" \
        -c user.email="$me" commit -q -m "$message"
    echo "publish: committed $(git -C "$public" log --oneline -1)"
fi
git -C "$here" rev-parse "$ref" > "$public/.git/isocast-published"

# 4. GitHub.
if [ "$create" = 1 ] && ! gh repo view "$repo" >/dev/null 2>&1; then
    gh repo create "$repo" --private --description "OBS-style recorder for macOS: scenes, per-source ISO recording, streaming, and full control from a CLI and MCP." >/dev/null
    echo "publish: created $repo (private)"
fi
if [ "$push" = 1 ]; then
    git -C "$public" push -q -u origin main
    echo "publish: pushed to https://github.com/$repo"
fi
