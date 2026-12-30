#!/bin/sh
# Builds the release isocast-ui-blood: size-optimised, full LTO, stripped and
# ad-hoc signed. Set BLOOD to the toolchain and OUT_DIR to choose where it goes.
set -eu
here=$(cd "$(dirname "$0")" && pwd)
out=${OUT_DIR:-$here/out}
mkdir -p "$out"
out=$(cd "$out" && pwd)
: "${BLOOD:=blood}"
MACOSX_DEPLOYMENT_TARGET=${MACOSX_DEPLOYMENT_TARGET:-14.4}
export MACOSX_DEPLOYMENT_TARGET
bin="$out/isocast-ui-blood"
cd "$here/../.."
if [ ! -f package.lock ]; then "$BLOOD" pkg lock; fi
"$BLOOD" load .
"$BLOOD" build --release --opt z --lto full isocast_ui.main -o "$bin"
echo "unstripped bytes: $(wc -c < "$bin" | tr -d ' ')"
strip "$bin"
codesign --force --sign - "$bin"
codesign --verify --strict "$bin"
echo "stripped bytes: $(wc -c < "$bin" | tr -d ' ')"
