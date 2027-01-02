#!/bin/sh
set -eu
out=${OUT_DIR:-"$(dirname "$0")/out"}
mkdir -p "$out"
bin="$(cd "$out" && pwd)/isocast-browser"
cd "$(dirname "$0")"
: "${BLOOD:=blood}"
export MACOSX_DEPLOYMENT_TARGET="${MACOSX_DEPLOYMENT_TARGET:-14.4}"
"$BLOOD" load .
"$BLOOD" build --release --opt z --lto "${BLOOD_LTO:-full}" isocast_browser.main -o "$bin"
strip "$bin"
codesign --force --sign - --options runtime "$bin"
codesign --verify --strict "$bin"
echo "isocast-browser: $(wc -c < "$bin" | tr -d ' ') bytes"
