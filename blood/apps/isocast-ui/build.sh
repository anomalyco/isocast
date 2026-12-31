#!/bin/sh
# Builds the release isocast-ui-blood: size-optimised, full LTO, stripped and
# ad-hoc signed on macOS. Set BLOOD to the toolchain and OUT_DIR to choose where it goes.
set -eu
here=$(cd "$(dirname "$0")" && pwd)
out=${OUT_DIR:-$here/out}
mkdir -p "$out"
out=$(cd "$out" && pwd)
: "${BLOOD:=blood}"
OS=$(uname -s)
if [ "$OS" = Darwin ]; then
    MACOSX_DEPLOYMENT_TARGET=${MACOSX_DEPLOYMENT_TARGET:-14.4}
    export MACOSX_DEPLOYMENT_TARGET
fi
bin="$out/isocast-ui-blood"
cd "$here/../.."
if [ ! -f package.lock ]; then "$BLOOD" pkg lock; fi
"$BLOOD" load .
"$BLOOD" build --release --opt z --lto full isocast_ui.main -o "$bin"
echo "unstripped bytes: $(wc -c < "$bin" | tr -d ' ')"
if [ "$OS" = Darwin ]; then
    strip "$bin"
    codesign --force --sign - --options runtime "$bin"
    codesign --verify --strict "$bin"
else
    strip --strip-unneeded "$bin" || true
fi
echo "stripped bytes: $(wc -c < "$bin" | tr -d ' ')"
