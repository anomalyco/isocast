#!/bin/sh
set -eu
out=${OUT_DIR:-"$(dirname "$0")/out"}
mkdir -p "$out"
bin="$(cd "$out" && pwd)/isocast-vst3"
cd "$(dirname "$0")"
: "${BLOOD:=blood}"
os=$(uname -s)
case "$os" in
    Darwin) export MACOSX_DEPLOYMENT_TARGET="${MACOSX_DEPLOYMENT_TARGET:-14.4}" ;;
    Linux)
        if [ "$(uname -m)" = x86_64 ] && [ -z "${BLOOD_CPU+x}" ]; then export BLOOD_CPU=generic; fi
        ;;
    *) echo "isocast-vst3: unsupported platform: $os" >&2; exit 1 ;;
esac
"$BLOOD" load .
"$BLOOD" build --release --opt z --lto full isocast_vst3.main -o "$bin"
strip "$bin"
if [ "$os" = Darwin ]; then
    # Only the isolated helper may load plugins signed by other vendors.
    codesign --force --sign - --options runtime \
        --entitlements ../../../scripts/release-vst3-entitlements.plist "$bin"
    codesign --verify --strict "$bin"
fi
echo "isocast-vst3: $(wc -c < "$bin" | tr -d ' ') bytes"
