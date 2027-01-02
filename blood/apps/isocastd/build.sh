#!/bin/sh
set -eu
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
stamp="$PWD/native/build.inc"
standalone=
trap 'rm -f "$inc" "$stamp"; if [ -n "$standalone" ]; then rm -f "$standalone"; fi' EXIT
# Keep packaging metadata in the executable, independent of the caller's env.
commit=${ISOCAST_BUILD_COMMIT:-unknown}
number=${ISOCAST_BUILD_VERSION:-}
case "$commit" in *[!A-Za-z0-9._+-]*) echo 'invalid ISOCAST_BUILD_COMMIT' >&2; exit 1 ;; esac
case "$number" in *[!0-9]*) echo 'invalid ISOCAST_BUILD_VERSION' >&2; exit 1 ;; esac
[ "${#commit}" -le 128 ] && [ "${#number}" -le 32 ] || { echo 'build identity too long' >&2; exit 1; }
origin=dev
if [ -n "${ISOCAST_RELEASE_BUILD:-}$number" ]; then origin=release; fi
printf '"%s:%s:%s"\n' "$commit" "$number" "$origin" > native/build.inc
bin="$out/isocastd-blood"
cd ../..
if [ ! -f apps/isocastd-core/build.blood ]; then
    # Standalone workspace, without the repository driver's version stamp.
    version=$(sed -n 's/^ *version: "\([0-9]*\.[0-9]*\.[0-9]*\)"$/\1/p' apps/isocastd-core/package.blood)
    [ -n "$version" ] || { echo 'missing engine package version' >&2; exit 1; }
    standalone="$PWD/apps/isocastd-core/build.blood"
    printf 'namespace isocastd_core\npriv const PRODUCT: str = "%s"\n' "$version" > "$standalone"
fi
if [ ! -f package.lock ]; then "$BLOOD" pkg lock; fi
"$BLOOD" load .
"$BLOOD" build --release --opt z --lto full isocastd.main -o "$bin"
echo "unstripped bytes: $(wc -c < "$bin" | tr -d ' ')"
strip "$bin"
codesign --force --sign - "$bin"
codesign --verify --strict "$bin"
