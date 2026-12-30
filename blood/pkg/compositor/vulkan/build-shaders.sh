#!/bin/sh
# Build all stages before publishing any of them. Each rename stays on one filesystem.
set -eu
src=$(CDPATH= cd -P "$(dirname "$0")/shaders" && pwd)
out=${1:-"$src"}
mkdir -p "$out"
tmp=$(mktemp -d "$out/.spv.XXXXXXXX")
trap 'rm -rf "$tmp"' 0
trap 'trap - HUP INT TERM; rm -rf "$tmp"; kill -s TERM "$$"' HUP INT TERM
for stage in layer.vert layer.frag pack.comp; do
    glslangValidator -V --target-env vulkan1.2 -I"$src" -o "$tmp/$stage.spv" "$src/$stage"
done
for stage in layer.vert layer.frag pack.comp; do
    mv -f "$tmp/$stage.spv" "$out/$stage.spv"
done
