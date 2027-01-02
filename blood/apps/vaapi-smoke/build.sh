#!/bin/sh
# Builds the release vaapi-smoke CLI: size-optimised and stripped. Full LTO by default.
# Set BLOOD to the toolchain (or scripts/b) and OUT_DIR for the output folder.
set -eu
here=$(cd "$(dirname "$0")" && pwd)
out=${OUT_DIR:-$here/out}
mkdir -p "$out"
out=$(cd "$out" && pwd)
: "${BLOOD:=${BLOOD_BIN:-blood}}"
: "${BLOOD_TOOLCHAIN:=local}"
export BLOOD_TOOLCHAIN
if [ "$(uname -m)" = "x86_64" ] && [ -z "${BLOOD_CPU:-}" ]; then
  BLOOD_CPU=generic
  export BLOOD_CPU
fi
bin="$out/vaapi-smoke"
cd "$here/../.."
"$BLOOD" load .
"$BLOOD" build --release --opt z --lto "${BLOOD_LTO:-full}" vaapi_smoke.main -o "$bin"
strip "$bin"
echo "stripped bytes: $(wc -c < "$bin" | tr -d ' ')"
