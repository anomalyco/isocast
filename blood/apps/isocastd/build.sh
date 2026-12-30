#!/usr/bin/env bash
set -euo pipefail
out="${OUT_DIR:-$(dirname "$0")/out}"
mkdir -p "$out"
out="$(cd "$out" && pwd)"
cd "$(dirname "$0")"
: "${BLOOD:=blood}"
export MACOSX_DEPLOYMENT_TARGET="${MACOSX_DEPLOYMENT_TARGET:-14.4}"
../../pkg/compositor/metal/build-shaders.sh "$out/compositor.metallib"
# Blood's linker allowlist excludes -sectcreate. Embed the same bytes as
# read-only C data; no shader compiler or resources directory at runtime.
xxd -i < "$out/compositor.metallib" > native/library.inc
inc="$PWD/native/library.inc"
trap 'rm -f "$inc"' EXIT
bin="$out/isocastd-blood"
cd ../..
if [ ! -f package.lock ]; then "$BLOOD" pkg lock; fi
"$BLOOD" load .
"$BLOOD" build --release --opt z --lto full isocastd.main -o "$bin"
echo "unstripped bytes: $(wc -c < "$bin" | tr -d ' ')"
strip "$bin"
codesign --force --sign - "$bin"
codesign --verify --strict "$bin"
