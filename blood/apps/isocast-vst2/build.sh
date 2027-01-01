#!/bin/sh
set -eu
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
"$BLOOD" load .
"$BLOOD" build --release --opt z --lto full isocast_vst2.main -o "$bin"
strip "$bin"
echo "isocast-vst2: $(wc -c < "$bin" | tr -d ' ') bytes"
