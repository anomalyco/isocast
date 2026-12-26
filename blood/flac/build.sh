#!/usr/bin/env bash
# Build libisoflac.a (+ generated header check), isocast-flac, and
# isocast-audio-qa with Blood v0.0.21.
#
# Environment:
#   BLOOD                     Blood binary or wrapper (default: blood)
#   OUT_DIR                   Output directory (default: ./out)
#   MACOSX_DEPLOYMENT_TARGET  macOS minos (default: 14.0 on Darwin)
#   BLOOD_OPT                 --opt level (default: 3)
#   BLOOD_LTO                 --lto mode for executables (default: full)
#   BLOOD_LIB_LTO             --lto mode for staticlib (default: thin on Darwin,
#                             off elsewhere; full emits
#                             LLVM bitcode and drops --rt-prefix hook aliases)
set -euo pipefail

ROOT="$(cd "$(dirname "$0")" && pwd)"
BLOOD="${BLOOD:-blood}"
OUT_DIR="${OUT_DIR:-$ROOT/out}"
OPT="${BLOOD_OPT:-3}"
LTO="${BLOOD_LTO:-full}"
OS="$(uname -s)"
IS_WIN=0
EXE=""
case "$OS" in
  MINGW*|MSYS*|CYGWIN*) IS_WIN=1; EXE=".exe" ;;
esac
if [ "$OS" = "Darwin" ]; then
  LIB_LTO="${BLOOD_LIB_LTO:-thin}"
else
  LIB_LTO="${BLOOD_LIB_LTO:-off}"
fi

if [ "$OS" = "Darwin" ]; then
  export MACOSX_DEPLOYMENT_TARGET="${MACOSX_DEPLOYMENT_TARGET:-14.0}"
fi

if [ ! -d "$ROOT/pkg/flac" ] || [ ! -d "$ROOT/pkg/audio" ]; then
  echo "error: pkg/ not staged; run ./fetch-pkgs.sh first" >&2
  exit 1
fi

mkdir -p "$OUT_DIR"
cd "$ROOT"

if [ "$IS_WIN" -eq 1 ]; then
  # Blood v0.0.21 has no Windows staticlib writer; emit a C-ABI DLL (+ import .lib).
  LIB_NAME="isoflac.dll"
  LIB_EMIT="cdylib"
else
  LIB_NAME="libisoflac.a"
  LIB_EMIT="staticlib"
fi

echo "==> building $LIB_NAME (emit=$LIB_EMIT, opt=$OPT, lto=$LIB_LTO)"
"$BLOOD" build --release --opt "$OPT" --lto "$LIB_LTO" \
  --emit "$LIB_EMIT" --rt-prefix isoflac \
  --emit-header "$OUT_DIR/isoflac.generated.h" \
  isoflac -o "$OUT_DIR/$LIB_NAME"
cp "$ROOT/isoflac.h" "$OUT_DIR/isoflac.h"

echo "==> building isocast-flac$EXE (opt=$OPT, lto=$LTO)"
"$BLOOD" build --release --opt "$OPT" --lto "$LTO" \
  isocast_flac.main -o "$OUT_DIR/isocast-flac$EXE"

echo "==> building isocast-audio-qa$EXE (opt=$OPT, lto=$LTO)"
"$BLOOD" build --release --opt "$OPT" --lto "$LTO" \
  isocast_audio_qa.main -o "$OUT_DIR/isocast-audio-qa$EXE"

if [ "$OS" = "Darwin" ]; then
  strip -S -x "$OUT_DIR/libisoflac.a"
  ranlib "$OUT_DIR/libisoflac.a"
  strip "$OUT_DIR/isocast-flac" "$OUT_DIR/isocast-audio-qa" 2>/dev/null || strip "$OUT_DIR/isocast-flac" "$OUT_DIR/isocast-audio-qa"
  codesign --force --sign - "$OUT_DIR/isocast-flac" "$OUT_DIR/isocast-audio-qa"
  # Verify every .o member of libisoflac.a and both binaries carry the requested minos.
  echo "==> checking LC_BUILD_VERSION minos (want $MACOSX_DEPLOYMENT_TARGET)"
  for bin in "$OUT_DIR/isocast-flac" "$OUT_DIR/isocast-audio-qa"; do
    m="$(otool -l "$bin" | awk '/LC_BUILD_VERSION/{f=1} f&&/minos/{print $2; exit}')"
    echo "  $(basename "$bin"): minos=${m:-missing}"
    [ "$m" = "$MACOSX_DEPLOYMENT_TARGET" ] || { echo "error: $bin minos=$m != $MACOSX_DEPLOYMENT_TARGET" >&2; exit 1; }
  done
  otool -l "$OUT_DIR/libisoflac.a" | awk -v want="$MACOSX_DEPLOYMENT_TARGET" '
    /^Archive :/ { next }
    /\(.*\.o\):$/ { if (cur != "" && !seen) { print "  " cur " minos=MISSING"; bad=1 } cur=$0; f=0; seen=0; next }
    /LC_BUILD_VERSION/ { f=1; next }
    f && /minos/ { print "  " cur " minos=" $2; if ($2 != want) bad=1; f=0; seen=1 }
    END { if (cur != "" && !seen) { print "  " cur " minos=MISSING"; bad=1 } if (bad) exit 1 }
  '
elif [ "$IS_WIN" -eq 0 ]; then
  strip --strip-unneeded "$OUT_DIR/isocast-flac" "$OUT_DIR/isocast-audio-qa" || true
fi

HDR_CC="${CC:-${BLOOD_CC:-clang}}"
if command -v "$HDR_CC" >/dev/null 2>&1; then
  printf '#include "isoflac.generated.h"\n#include "isoflac.h"\n' \
    | "$HDR_CC" -x c -std=c11 -Wall -Wextra -Werror -Wpedantic -fsyntax-only -I"$OUT_DIR" -
  echo "==> header check: isoflac.h matches isoflac.generated.h (C11 -Werror)"
fi

ls -lh "$OUT_DIR/$LIB_NAME" "$OUT_DIR/isoflac.h" "$OUT_DIR/isocast-flac$EXE" "$OUT_DIR/isocast-audio-qa$EXE"
