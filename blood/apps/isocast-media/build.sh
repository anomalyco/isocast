#!/bin/sh
set -eu
out=${OUT_DIR:-"$(dirname "$0")/out"}
mkdir -p "$out"
bin="$(cd "$out" && pwd)/isocast-media"
cd "$(dirname "$0")"
: "${BLOOD:=blood}"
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
"$BLOOD" load .
"$BLOOD" build --release --opt z --lto full isocast_media.main -o "$bin"
strip --strip-unneeded "$bin" || strip "$bin"
echo "isocast-media: $(wc -c < "$bin" | tr -d ' ') bytes"