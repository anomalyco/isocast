#!/bin/sh
set -eu
out="${OUT_DIR:-$(dirname "$0")/out}"
mkdir -p "$out"
out=$(cd "$out" && pwd)
cd "$(dirname "$0")"
: "${BLOOD:=blood}"
if [ "$(uname -m)" = x86_64 ] && [ -z "${BLOOD_CPU+x}" ]; then export BLOOD_CPU=generic; fi
tmp=$(mktemp -d "$out/.shaders.XXXXXXXX")
trap 'rm -rf "$tmp"' 0
../../pkg/compositor/vulkan/build-shaders.sh "$tmp"
# Keep the last complete header for subsequent native tests. No xxd dependency.
for stage in layer.vert layer.frag pack.comp; do
    name=$(echo "$stage" | tr . _)
    echo "static const unsigned char $name[] = {"
    od -An -v -t u1 "$tmp/$stage.spv" | awk '{$1=$1; gsub(/ /,","); print $0 ","}'
    echo '};'
done > "$tmp/shaders.inc"
mv -f "$tmp/shaders.inc" native/shaders.inc
bin="$out/isocastd-blood"
cd ../..
if [ ! -f package.lock ]; then cp apps/isocastd-linux/package.lock package.lock; fi
"$BLOOD" pkg fetch
"$BLOOD" load .
"$BLOOD" build --release --opt z --lto full isocastd_linux.main -o "$bin"
strip "$bin"
echo "stripped bytes: $(wc -c < "$bin")"
