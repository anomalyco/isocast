#!/usr/bin/env bash
# Build (and optionally test/lint) deck-blood with Blood v0.0.21.
# Stages a temporary workspace containing ../../sdk when no blood/workspace.blood exists.
set -euo pipefail

ROOT="$(cd "$(dirname "$0")" && pwd)"
BLOOD_DIR="$(cd "$ROOT/../.." && pwd)"
BLOOD="${BLOOD:-blood}"
OUT_DIR="${OUT_DIR:-$ROOT/out}"
OPT="${BLOOD_OPT:-z}"
LTO="${BLOOD_LTO:-full}"
IN_PLACE=0
MODE="build"

for arg in "$@"; do
  case "$arg" in
    --in-place) IN_PLACE=1 ;;
    build|test|lint|all) MODE="$arg" ;;
    *) echo "usage: $0 [build|test|lint|all] [--in-place]" >&2; exit 2 ;;
  esac
done

if [ "$(uname -s)" = "Darwin" ]; then
  export MACOSX_DEPLOYMENT_TARGET="${MACOSX_DEPLOYMENT_TARGET:-14.0}"
fi

STAGE=""
cleanup() { [ -n "$STAGE" ] && rm -rf "$STAGE" || true; }
trap cleanup EXIT

if [ -f "$BLOOD_DIR/workspace.blood" ]; then
  WS="$BLOOD_DIR"
  PKG_REL="plugins/deck"
else
  PKG_REL="deck"
  STAGE="$(mktemp -d "${TMPDIR:-/tmp}/iso-deck-ws.XXXXXX")"
  mkdir -p "$STAGE/sdk" "$STAGE/deck"
  cp "$BLOOD_DIR/sdk/"*.blood "$STAGE/sdk/"
  cp "$ROOT/"*.blood "$STAGE/deck/"
  printf 'Workspace { members: ["sdk", "deck"] }\n' > "$STAGE/workspace.blood"
  WS="$STAGE"
fi

mkdir -p "$OUT_DIR"
cd "$WS"
"$BLOOD" --all-errors load .

if [ "$MODE" = "lint" ] || [ "$MODE" = "all" ]; then
  "$BLOOD" lint .
  "$BLOOD" lint --dead --entry deck_blood.main "$PKG_REL"
fi
if [ "$MODE" = "test" ] || [ "$MODE" = "all" ]; then
  BLOOD_RT_SCRUB=1 BLOOD_RT_NOCACHE=1 "$BLOOD" test --engine native .
fi
if [ "$MODE" = "build" ] || [ "$MODE" = "all" ]; then
  "$BLOOD" build --release --opt "$OPT" --lto "$LTO" deck_blood.main -o "$OUT_DIR/deck-blood"
  if [ "$(uname -s)" = "Darwin" ]; then
    strip "$OUT_DIR/deck-blood"
    codesign --force --sign - "$OUT_DIR/deck-blood"
  else
    strip --strip-unneeded "$OUT_DIR/deck-blood" || true
  fi
  mkdir -p "$OUT_DIR/plugin"
  cp "$ROOT/isocast-plugin.toml" "$OUT_DIR/plugin/isocast-plugin.toml"
  cp "$OUT_DIR/deck-blood" "$OUT_DIR/plugin/deck-blood"
  if [ "$IN_PLACE" -eq 1 ]; then
    cp "$OUT_DIR/deck-blood" "$ROOT/deck-blood"
  fi
  echo "built $OUT_DIR/deck-blood ($(wc -c < "$OUT_DIR/deck-blood" | tr -d ' ') bytes)"
fi
