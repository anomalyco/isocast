#!/usr/bin/env bash
set -euo pipefail
ROOT="$(cd "$(dirname "$0")" && pwd)"
OUT="${1:-$ROOT/compositor.metallib}"
mkdir -p "$(dirname "$OUT")"
# Concurrent native tests can all miss the same library on a cold run.
# Publish only complete files. Metal may keep a mapping after open.
work="$(mktemp -d "$(dirname "$OUT")/.metal.XXXXXX")"
trap 'rm -f "$work/compositor.air" "$work/compositor.metallib"; rmdir "$work"' EXIT
xcrun -sdk macosx metal "-mmacosx-version-min=${MACOSX_DEPLOYMENT_TARGET:-14.4}" -O2 -Wall -Werror \
    -c "$ROOT/shaders/compositor.metal" -o "$work/compositor.air"
xcrun -sdk macosx metallib "$work/compositor.air" -o "$work/compositor.metallib"
mv -f "$work/compositor.metallib" "$OUT"
