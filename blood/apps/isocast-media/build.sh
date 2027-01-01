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
bin="$(cd "$out" && pwd)/isocast-media"
cd "$(dirname "$0")"
: "${BLOOD:=blood}"
opt="${BLOOD_OPT:-z}"
lto="${BLOOD_LTO:-full}"
if [ "$(uname -m)" = x86_64 ] && [ -z "${BLOOD_CPU+x}" ]; then
    export BLOOD_CPU=generic
fi
gen="$PWD/native/glibconfig_pkg.h"
trap 'rm -f "$gen"' 0
if command -v pkg-config >/dev/null 2>&1; then
    pkg-config --exists gstreamer-1.0 gstreamer-app-1.0 gstreamer-video-1.0 gstreamer-pbutils-1.0
    for flag in $(pkg-config --cflags-only-I glib-2.0); do
        dir="${flag#-I}"
        if [ -f "$dir/glibconfig.h" ]; then
            printf '#include "%s/glibconfig.h"\n' "$dir" > "$gen"
            break
        fi
    done
fi
"$BLOOD" --all-errors load .
if [ "$do_check" -eq 1 ]; then
    "$BLOOD" --all-errors check .
    "$BLOOD" lint --dead --entry isocast_media.main
fi
if [ "$do_test" -eq 1 ]; then
    BLOOD_RT_SCRUB=1 BLOOD_RT_NOCACHE=1 "$BLOOD" test --engine native .
fi
"$BLOOD" build --release --opt "$opt" --lto "$lto" isocast_media.main -o "$bin"
strip --strip-unneeded "$bin" || strip "$bin"
echo "isocast-media: $(wc -c < "$bin" | tr -d ' ') bytes"
