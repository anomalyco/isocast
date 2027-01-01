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
case "$(uname -sm)" in
    "Linux x86_64") export BLOOD_CPU="${BLOOD_CPU:-generic}" ;;
    "Linux aarch64") ;;
    *) echo "isocast-vst2 requires Linux x86-64 or arm64" >&2; exit 1 ;;
esac
out=${OUT_DIR:-"$(dirname "$0")/out"}
mkdir -p "$out"
bin="$(cd "$out" && pwd)/isocast-vst2"
cd "$(dirname "$0")"
: "${BLOOD:=blood}"
opt="${BLOOD_OPT:-z}"
lto="${BLOOD_LTO:-full}"
"$BLOOD" --all-errors load .
if [ "$do_check" -eq 1 ]; then
    "$BLOOD" --all-errors check .
    "$BLOOD" lint --dead .
fi
if [ "$do_test" -eq 1 ]; then
    BLOOD_RT_SCRUB=1 BLOOD_RT_NOCACHE=1 "$BLOOD" test --engine native .
fi
"$BLOOD" build --release --opt "$opt" --lto "$lto" isocast_vst2.main -o "$bin"
strip --strip-unneeded "$bin" || strip "$bin"
# The daemon refuses group/world-writable or suid/sgid helpers ((mode & 06022) != 0).
chmod 0755 "$bin"
echo "isocast-vst2: $(wc -c < "$bin" | tr -d ' ') bytes"
