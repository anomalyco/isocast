#!/usr/bin/env bash
# Stage upstream Blood pkg/flac and the needed non-test pkg/audio files
# (v0.0.21, MIT) plus LICENSE into ./pkg and verify every file against
# pkg.sha256.
#
# Usage:
#   ./fetch-pkgs.sh                          # download from GitHub at pinned commit
#   ./fetch-pkgs.sh --from /path/to/blood    # copy from a local v0.0.21 checkout
set -euo pipefail

ROOT="$(cd "$(dirname "$0")" && pwd)"
REV="37743b769c9addf5c6ed0357caede6d6e8979992" # tag v0.0.21
DEST="$ROOT/pkg"
SUMS="$ROOT/pkg.sha256"
FROM=""

if [ "${1:-}" = "--from" ]; then
  FROM="${2:?--from requires a Blood checkout directory}"
  if [ "$#" -ne 2 ]; then
    echo "usage: $0 [--from BLOOD_REPO_DIR]" >&2
    exit 2
  fi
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
  echo "pkg/ already staged and verified (v0.0.21 $REV)"
  exit 0
fi

TMP="$(mktemp -d "$ROOT/.pkg-stage.XXXXXX")"
trap 'rm -rf "$TMP"' EXIT

if [ -n "$FROM" ]; then
  while read -r _hash file; do
    [ -n "$file" ] || continue
    mkdir -p "$TMP/$(dirname "$file")"
    if [ "$file" = "LICENSE" ]; then
      cp "$FROM/LICENSE" "$TMP/$file"
    else
      cp "$FROM/pkg/$file" "$TMP/$file"
    fi
  done < "$SUMS"
else
  # Build a single curl config so HTTP/2 reuses one TLS connection across files.
  # On Git Bash/MSYS2, native curl.exe does not translate POSIX paths inside -K.
  CURL_TMP="$TMP"
  case "$(uname -s)" in
    MINGW*|MSYS*|CYGWIN*)
      if command -v cygpath >/dev/null 2>&1; then
        CURL_TMP="$(cygpath -m "$TMP")"
      fi
      ;;
  esac
  CFG="$TMP/.curl.cfg"
  : > "$CFG"
  while read -r _hash file; do
    [ -n "$file" ] || continue
    mkdir -p "$TMP/$(dirname "$file")"
    if [ "$file" = "LICENSE" ]; then
      url="https://raw.githubusercontent.com/anomalyco/blood/$REV/LICENSE"
    else
      url="https://raw.githubusercontent.com/anomalyco/blood/$REV/pkg/$file"
    fi
    printf 'url = "%s"\noutput = "%s"\n' "$url" "$CURL_TMP/$file" >> "$CFG"
  done < "$SUMS"
  curl -fsSL --parallel --parallel-max 8 --retry 2 -m 30 -K "$CFG"
  rm -f "$CFG"
fi

check_sums "$TMP"
rm -rf "$DEST"
mv "$TMP" "$DEST"
echo "staged and verified pkg/{flac,audio} (v0.0.21 $REV)"
