#!/usr/bin/env bash
# Build isocast-take-qa with Blood v0.0.21 (std-only, zero FFI, libSystem-only).
#
# Environment:
#   BLOOD                     Blood binary or wrapper (default: blood)
#   OUT_DIR                   Output directory (default: ./out)
#   MACOSX_DEPLOYMENT_TARGET  macOS minos (default: 14.0 on Darwin)
#   BLOOD_OPT                 --opt level (default: z)
#   BLOOD_LTO                 --lto mode (default: full)
#   BLOOD_SKIP_LOAD           Set to 1 to skip `blood load .` before build
set -euo pipefail

ROOT="$(cd "$(dirname "$0")" && pwd)"
BLOOD="${BLOOD:-blood}"
OUT_DIR="${OUT_DIR:-$ROOT/out}"
OPT="${BLOOD_OPT:-z}"
LTO="${BLOOD_LTO:-full}"
OS="$(uname -s)"
IS_WIN=0
EXE=""
case "$OS" in
  MINGW*|MSYS*|CYGWIN*) IS_WIN=1; EXE=".exe" ;;
esac
BIN="$OUT_DIR/isocast-take-qa$EXE"

if [ "$OS" = "Darwin" ]; then
  export MACOSX_DEPLOYMENT_TARGET="${MACOSX_DEPLOYMENT_TARGET:-14.0}"
fi

mkdir -p "$OUT_DIR"
cd "$ROOT"

if [ "${BLOOD_SKIP_LOAD:-0}" != "1" ]; then
  echo "==> loading $ROOT"
  "$BLOOD" load .
fi

echo "==> building isocast-take-qa$EXE (opt=$OPT, lto=$LTO)"
"$BLOOD" build --release --opt "$OPT" --lto "$LTO" \
  isocast_take_qa.main -o "$BIN"

if [ "$OS" = "Darwin" ]; then
  strip "$BIN"
  codesign --force --sign - "$BIN"
  codesign --verify --strict "$BIN"
  minos="$(otool -l "$BIN" | awk '/LC_BUILD_VERSION/{f=1} f&&/minos/{print $2; exit}')"
  echo "==> minos=${minos:-missing} (want $MACOSX_DEPLOYMENT_TARGET)"
  [ "$minos" = "$MACOSX_DEPLOYMENT_TARGET" ] || {
    echo "error: minos=$minos != $MACOSX_DEPLOYMENT_TARGET" >&2
    exit 1
  }
  dylibs="$(otool -L "$BIN" | tail -n +2 | awk '{print $1}')"
  echo "==> dylibs: $dylibs"
  [ "$dylibs" = "/usr/lib/libSystem.B.dylib" ] || {
    echo "error: expected only /usr/lib/libSystem.B.dylib, got: $dylibs" >&2
    exit 1
  }
elif [ "$IS_WIN" -eq 0 ]; then
  strip --strip-unneeded "$BIN" || true
fi

ls -lh "$BIN"
