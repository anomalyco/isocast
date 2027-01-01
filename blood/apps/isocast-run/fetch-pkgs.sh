#!/usr/bin/env bash
# Stage pinned PsychoScript core (aebf7d674d4c1467d543d125d1b00e3827797ac8, MIT)
# and Blood v0.0.28 pkg/regex (c3b7430d145ebedb7248e0b92a86780d14c8c211, MIT)
# into ./pkg, verify every unmodified file against pkg.sha256, apply
# patches/psychoscript.patch with zero fuzz, and verify the post-patch
# manifest on every build.
#
# Usage:
#   ./fetch-pkgs.sh
#   ./fetch-pkgs.sh --from-blood DIR [--from-psychoscript DIR]
# Environment:
#   BLOOD_SRC         Local anomalyco/blood v0.0.28 checkout (optional)
#   PS_SRC            Local anomalyco/psychoscript checkout (optional)
set -euo pipefail

ROOT="$(cd "$(dirname "$0")" && pwd -P)"
BLOOD_REV="c3b7430d145ebedb7248e0b92a86780d14c8c211"
PS_REV="aebf7d674d4c1467d543d125d1b00e3827797ac8"
DEST="$ROOT/pkg"
SUMS="$ROOT/pkg.sha256"
PATCH="$ROOT/patches/psychoscript.patch"
FROM_BLOOD="${BLOOD_SRC:-}"
FROM_PS="${PS_SRC:-}"

while [ "$#" -gt 0 ]; do
  case "$1" in
    --from|--from-blood)
      [ "$#" -ge 2 ] || { echo "error: $1 requires a directory" >&2; exit 2; }
      FROM_BLOOD="$2"; shift 2 ;;
    --from-psychoscript)
      [ "$#" -ge 2 ] || { echo "error: $1 requires a directory" >&2; exit 2; }
      FROM_PS="$2"; shift 2 ;;
    -h|--help)
      echo "usage: $0 [--from-blood DIR] [--from-psychoscript DIR]" >&2
      exit 0 ;;
    *)
      echo "usage: $0 [--from-blood DIR] [--from-psychoscript DIR]" >&2
      exit 2 ;;
  esac
done

hash_file() {
  if command -v sha256sum >/dev/null 2>&1; then
    sha256sum "$1" | awk '{print $1}'
  else
    shasum -a 256 "$1" | awk '{print $1}'
  fi
}

check_sums() {
  local dir="$1" manifest="$2"
  if command -v sha256sum >/dev/null 2>&1; then
    (cd "$dir" && sha256sum -c "$manifest" >/dev/null)
  else
    (cd "$dir" && shasum -a 256 -c "$manifest" >/dev/null)
  fi
}

write_post_manifest() {
  local dir="$1" out="$2"
  if command -v sha256sum >/dev/null 2>&1; then
    (cd "$dir" && find psychoscript regex -type f | LC_ALL=C sort | while read -r f; do sha256sum "$f"; done) > "$out"
  else
    (cd "$dir" && find psychoscript regex -type f | LC_ALL=C sort | while read -r f; do shasum -a 256 "$f"; done) > "$out"
  fi
}

EXPECTED_COUNT="$(awk 'NF>=2{c++} END{print c+0}' "$SUMS")"
STAMP="$(hash_file "$SUMS"):$(hash_file "$PATCH")"

if [ -d "$DEST/psychoscript/src" ] && [ -d "$DEST/regex" ] && [ -f "$DEST/.stamp" ] && [ -f "$DEST/.post-patch.sha256" ]; then
  if [ "$(cat "$DEST/.stamp")" = "$STAMP" ]; then
    ACTUAL_COUNT="$(cd "$DEST" && find psychoscript regex -type f | wc -l | tr -d ' ')"
    MANIFEST_COUNT="$(awk 'NF>=2{c++} END{print c+0}' "$DEST/.post-patch.sha256")"
    if [ "$ACTUAL_COUNT" = "$EXPECTED_COUNT" ] && [ "$MANIFEST_COUNT" = "$EXPECTED_COUNT" ] && check_sums "$DEST" "$DEST/.post-patch.sha256" 2>/dev/null; then
      echo "pkg/ verified against post-patch manifest ($EXPECTED_COUNT files, ps=$PS_REV blood=$BLOOD_REV)"
      exit 0
    fi
  fi
fi

TMP="$(mktemp -d "$ROOT/.pkg-stage.XXXXXX")"
trap 'rm -rf "$TMP"' EXIT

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
NEED_CURL=0

while read -r _hash file; do
  [ -n "$file" ] || continue
  mkdir -p "$TMP/$(dirname "$file")"
  case "$file" in
    psychoscript/*)
      rel="${file#psychoscript/}"
      if [ -n "$FROM_PS" ]; then
        if [ "$rel" = "LICENSE" ]; then
          cp "$FROM_PS/LICENSE" "$TMP/$file"
        else
          cp "$FROM_PS/blood/psychoscript/$rel" "$TMP/$file"
        fi
      else
        if [ "$rel" = "LICENSE" ]; then
          url="https://raw.githubusercontent.com/anomalyco/psychoscript/$PS_REV/LICENSE"
        else
          url="https://raw.githubusercontent.com/anomalyco/psychoscript/$PS_REV/blood/psychoscript/$rel"
        fi
        printf 'url = "%s"\noutput = "%s"\n' "$url" "$CURL_TMP/$file" >> "$CFG"
        NEED_CURL=1
      fi
      ;;
    regex/*)
      rel="${file#regex/}"
      if [ -n "$FROM_BLOOD" ]; then
        if [ "$rel" = "LICENSE" ]; then
          cp "$FROM_BLOOD/LICENSE" "$TMP/$file"
        else
          cp "$FROM_BLOOD/pkg/regex/$rel" "$TMP/$file"
        fi
      else
        if [ "$rel" = "LICENSE" ]; then
          url="https://raw.githubusercontent.com/anomalyco/blood/$BLOOD_REV/LICENSE"
        else
          url="https://raw.githubusercontent.com/anomalyco/blood/$BLOOD_REV/pkg/regex/$rel"
        fi
        printf 'url = "%s"\noutput = "%s"\n' "$url" "$CURL_TMP/$file" >> "$CFG"
        NEED_CURL=1
      fi
      ;;
    *)
      echo "error: unexpected entry in pkg.sha256: $file" >&2
      exit 1
      ;;
  esac
done < "$SUMS"

if [ "$NEED_CURL" -eq 1 ]; then
  curl -fsSL --parallel --parallel-max 8 --retry 3 --retry-delay 1 -m 30 -K "$CFG"
fi
rm -f "$CFG"

check_sums "$TMP" "$SUMS"

if command -v git >/dev/null 2>&1; then
  (cd "$TMP" && GIT_CEILING_DIRECTORIES="$ROOT" git apply --whitespace=nowarn "$PATCH")
else
  (cd "$TMP" && patch -p1 --fuzz=0 -s < "$PATCH")
fi
grep -q "rt_set_disable_modules" "$TMP/psychoscript/src/runtime.blood"
grep -q "bi_core_charge_bulk" "$TMP/psychoscript/src/builtin/core.blood"

write_post_manifest "$TMP" "$TMP/.post-patch.sha256"
printf '%s\n' "$STAMP" > "$TMP/.stamp"
rm -rf "$DEST"
mv "$TMP" "$DEST"
echo "staged, verified, and patched pkg/{psychoscript,regex} ($EXPECTED_COUNT files, ps=$PS_REV blood=$BLOOD_REV)"