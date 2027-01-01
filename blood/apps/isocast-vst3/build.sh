#!/bin/sh
set -eu
do_check=0
do_test=0
while [ "$#" -gt 0 ]; do
    case "$1" in
        --check) do_check=1; shift ;;
        --test) do_test=1; shift ;;
        *) echo "usage: $0 [--check] [--test]" >&2; exit 2 ;;
    esac
done
out=${OUT_DIR:-"$(dirname "$0")/out"}
mkdir -p "$out"
bin="$(cd "$out" && pwd)/isocast-vst3"
cd "$(dirname "$0")"
: "${BLOOD:=blood}"
opt="${BLOOD_OPT:-z}"
lto="${BLOOD_LTO:-full}"
os=$(uname -s)
case "$os" in
    Darwin)
        export MACOSX_DEPLOYMENT_TARGET="${MACOSX_DEPLOYMENT_TARGET:-14.4}"
        entitlements="${ISOCAST_VST3_ENTITLEMENTS:-../../../scripts/release-vst3-entitlements.plist}"
        [ -f "$entitlements" ] || { echo "isocast-vst3: missing entitlements file: $entitlements" >&2; exit 1; }
        ;;
    Linux)
        if [ "$(uname -m)" = x86_64 ] && [ -z "${BLOOD_CPU+x}" ]; then export BLOOD_CPU=generic; fi
        ;;
    *) echo "isocast-vst3: unsupported platform: $os" >&2; exit 1 ;;
esac
"$BLOOD" --all-errors load .
if [ "$do_check" -eq 1 ]; then
    "$BLOOD" --all-errors check .
    "$BLOOD" lint --dead --entry isocast_vst3.main
fi
if [ "$do_test" -eq 1 ]; then
    BLOOD_RT_SCRUB=1 BLOOD_RT_NOCACHE=1 "$BLOOD" test --engine native .
fi
"$BLOOD" build --release --opt "$opt" --lto "$lto" isocast_vst3.main -o "$bin"
if [ "$os" = Darwin ]; then
    strip "$bin"
    # Only the isolated helper may load plugins signed by other vendors.
    codesign --force --sign - --options runtime \
        --entitlements "$entitlements" "$bin"
    codesign --verify --strict "$bin"
else
    strip --strip-unneeded "$bin" || strip "$bin"
fi
echo "isocast-vst3: $(wc -c < "$bin" | tr -d ' ') bytes"
