#!/usr/bin/env bash
# Build (and optionally test/lint) isocast-chat-hud with Blood v0.0.21 (macOS).
# Stages a temporary workspace containing ../sdk when no blood/workspace.blood exists.
set -euo pipefail

ROOT="$(cd "$(dirname "$0")" && pwd)"
BLOOD_DIR="$(cd "$ROOT/.." && pwd)"
BLOOD="${BLOOD:-blood}"
OUT_DIR="${OUT_DIR:-$ROOT/out}"
OPT="${BLOOD_OPT:-z}"
LTO="${BLOOD_LTO:-full}"
MODE="${1:-build}"

case "$MODE" in
  build|test|lint|all) ;;
  *) echo "usage: $0 [build|test|lint|all]" >&2; exit 2 ;;
esac

export MACOSX_DEPLOYMENT_TARGET="${MACOSX_DEPLOYMENT_TARGET:-14.0}"

STAGE=""
cleanup() { [ -n "$STAGE" ] && rm -rf "$STAGE" || true; }
trap cleanup EXIT

if [ -f "$BLOOD_DIR/workspace.blood" ]; then
  WS="$BLOOD_DIR"
else
  STAGE="$(mktemp -d "${TMPDIR:-/tmp}/iso-hud-ws.XXXXXX")"
  mkdir -p "$STAGE/sdk" "$STAGE/chat-hud/native"
  cp "$BLOOD_DIR/sdk/"*.blood "$STAGE/sdk/"
  cp "$ROOT/"*.blood "$STAGE/chat-hud/"
  cp "$ROOT/native/"*.h "$ROOT/native/"*.m "$STAGE/chat-hud/native/"
  printf 'Workspace { members: ["sdk", "chat-hud"] }\n' > "$STAGE/workspace.blood"
  WS="$STAGE"
fi

mkdir -p "$OUT_DIR"
cd "$WS"
"$BLOOD" --all-errors load .

if [ "$MODE" = "lint" ] || [ "$MODE" = "all" ]; then
  "$BLOOD" lint .
  "$BLOOD" lint --dead --entry chat_hud.main chat-hud
fi
if [ "$MODE" = "test" ] || [ "$MODE" = "all" ]; then
  BLOOD_RT_SCRUB=1 BLOOD_RT_NOCACHE=1 "$BLOOD" test --engine native .
fi
if [ "$MODE" = "build" ] || [ "$MODE" = "all" ]; then
  "$BLOOD" build --release --opt "$OPT" --lto "$LTO" chat_hud.main -o "$OUT_DIR/isocast-chat-hud"
  strip "$OUT_DIR/isocast-chat-hud"
  codesign --force --sign - "$OUT_DIR/isocast-chat-hud"
  echo "built $OUT_DIR/isocast-chat-hud ($(wc -c < "$OUT_DIR/isocast-chat-hud" | tr -d ' ') bytes)"
fi
