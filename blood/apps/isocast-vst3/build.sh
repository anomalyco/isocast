#!/bin/sh
set -eu
out=${OUT_DIR:-"$(dirname "$0")/out"}
mkdir -p "$out"
bin="$(cd "$out" && pwd)/isocast-vst3"
cd "$(dirname "$0")"
: "${BLOOD:=blood}"
export MACOSX_DEPLOYMENT_TARGET="${MACOSX_DEPLOYMENT_TARGET:-14.4}"
"$BLOOD" load .
"$BLOOD" build --release --opt z --lto full isocast_vst3.main -o "$bin"
strip "$bin"
# Only the isolated helper may load plugins signed by other vendors.
codesign --force --sign - --options runtime \
    --entitlements ../../../scripts/release-vst3-entitlements.plist "$bin"
codesign --verify --strict "$bin"
echo "isocast-vst3: $(wc -c < "$bin" | tr -d ' ') bytes"
