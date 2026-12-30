#!/usr/bin/env bash
# Stage upstream Blood pkg/verify (v0.0.28, MIT, non-test files only)
# into ./pkg/verify and verify every file against pkg-verify.sha256.
#
# Usage:
#   ./fetch-verify.sh                  # download from GitHub at pinned commit
#   ./fetch-verify.sh --from /path/to/blood   # copy from a local v0.0.28 checkout
set -euo pipefail

ROOT="$(cd "$(dirname "$0")" && pwd)"
REV="c3b7430d145ebedb7248e0b92a86780d14c8c211" # tag v0.0.28
DEST="$ROOT/pkg/verify"
SUMS="$ROOT/pkg-verify.sha256"
FROM=""

if [ "${1:-}" = "--from" ]; then
  FROM="${2:?--from requires a Blood checkout directory}"
elif [ "$#" -ne 0 ]; then
  echo "usage: $0 [--from BLOOD_REPO_DIR]" >&2
  exit 2
fi

check_sums() {
  local dir="$1"
  if command -v sha256sum >/dev/null 2>&1; then
    (cd "$dir" && sha256sum -c "$SUMS" >/dev/null)
  else
    (cd "$dir" && shasum -a 256 -c "$SUMS" >/dev/null)
  fi
}

if [ -d "$DEST" ] && check_sums "$DEST" 2>/dev/null; then
  echo "pkg/verify already staged and verified (v0.0.28 $REV)"
  exit 0
fi

TMP="$(mktemp -d "$ROOT/.pkg-verify.XXXXXX")"
trap 'rm -rf "$TMP"' EXIT

while read -r _hash file; do
  [ -n "$file" ] || continue
  mkdir -p "$TMP/$(dirname "$file")"
  if [ -n "$FROM" ]; then
    if [ "$file" = "LICENSE" ]; then
      cp "$FROM/LICENSE" "$TMP/$file"
    else
      cp "$FROM/pkg/verify/$file" "$TMP/$file"
    fi
  else
    if [ "$file" = "LICENSE" ]; then
      url="https://raw.githubusercontent.com/anomalyco/blood/$REV/LICENSE"
    else
      url="https://raw.githubusercontent.com/anomalyco/blood/$REV/pkg/verify/$file"
    fi
    curl -fsSL -m 30 "$url" -o "$TMP/$file"
  fi
done < "$SUMS"

check_sums "$TMP"
mkdir -p "$ROOT/pkg"
rm -rf "$DEST"
mv "$TMP" "$DEST"
echo "staged and verified pkg/verify (v0.0.28 $REV)"
