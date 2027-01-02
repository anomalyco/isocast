#!/bin/sh
# Build all stages before publishing any of them. Each rename stays on one filesystem.
set -eu
src=$(CDPATH= cd -P "$(dirname "$0")/shaders" && pwd)
out=${1:-"$src"}
mkdir -p "$out"
tmp=$(mktemp -d "$out/.spv.XXXXXXXX")
trap 'rm -rf "$tmp"' 0
trap 'trap - HUP INT TERM; rm -rf "$tmp"; kill -s TERM "$$"' HUP INT TERM
defs=
case "${ISOCAST_TARGET_ARCH:-$(uname -m)}" in
    aarch64|arm64) defs="-DISO_SOFT_HALF=1" ;;
esac
for stage in layer.vert layer.frag pack.comp; do
    # shellcheck disable=SC2086
    glslangValidator -V --target-env vulkan1.2 $defs -I"$src" -o "$tmp/$stage.spv" "$src/$stage"
done
for stage in layer.vert layer.frag pack.comp; do
    mv -f "$tmp/$stage.spv" "$out/$stage.spv"
done
