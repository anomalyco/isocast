#!/bin/sh
# Builds the release isocast-ui-blood: size-optimised, full LTO, stripped and
# ad-hoc signed on macOS. Set BLOOD to the toolchain and OUT_DIR to choose where it goes.
set -eu
here=$(cd "$(dirname "$0")" && pwd)
out=${OUT_DIR:-$here/out}
mkdir -p "$out"
out=$(cd "$out" && pwd)
: "${BLOOD:=blood}"
OS=$(uname -s)
if [ "$OS" = Darwin ]; then
    MACOSX_DEPLOYMENT_TARGET=${MACOSX_DEPLOYMENT_TARGET:-14.4}
    export MACOSX_DEPLOYMENT_TARGET
fi
bin="$out/isocast-ui-blood"
created_stamp=0
if [ ! -f "$here/build.blood" ]; then
    commit=${ISOCAST_BUILD_COMMIT:-unknown}
    case "$commit" in *[!A-Za-z0-9._+-]*) echo 'invalid ISOCAST_BUILD_COMMIT' >&2; exit 1 ;; esac
    [ "${#commit}" -le 64 ] || { echo 'build commit too long for Hello' >&2; exit 1; }
    if [ "$commit" = unknown ] && [ -n "${ISOCAST_RELEASE_BUILD:-}${ISOCAST_BUILD_VERSION:-}" ]; then
        echo 'release requires ISOCAST_BUILD_COMMIT' >&2; exit 1
    fi
    # Standalone workspace, without the repository driver's version stamp.
    version=$(sed -n 's/^ *version: "\([0-9]*\.[0-9]*\.[0-9]*\)"$/\1/p' "$here/package.blood")
    [ -n "$version" ] || { echo 'missing app package version' >&2; exit 1; }
    printf 'namespace isocast_ui\npub const VERSION: str = "%s"\npub const BUILD_COMMIT: str = "%s"\n' \
        "$version" "$commit" > "$here/build.blood"
    created_stamp=1
    trap 'if [ "$created_stamp" -eq 1 ]; then rm -f "$here/build.blood"; fi' EXIT
fi
cd "$here/../.."
if [ ! -f package.lock ]; then "$BLOOD" pkg lock; fi
"$BLOOD" load .
"$BLOOD" build --release --opt z --lto "${BLOOD_LTO:-full}" isocast_ui.main -o "$bin"
echo "unstripped bytes: $(wc -c < "$bin" | tr -d ' ')"
if [ "$OS" = Darwin ]; then
    strip "$bin"
    codesign --force --sign - --options runtime "$bin"
    codesign --verify --strict "$bin"
else
    strip --strip-unneeded "$bin" || true
fi
echo "stripped bytes: $(wc -c < "$bin" | tr -d ' ')"
