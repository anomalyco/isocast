#!/bin/sh
set -eu
out="${OUT_DIR:-$(dirname "$0")/out}"
mkdir -p "$out"
out="$(cd "$out" && pwd)"
cd "$(dirname "$0")"
: "${BLOOD:=blood}"
export MACOSX_DEPLOYMENT_TARGET="${MACOSX_DEPLOYMENT_TARGET:-14.4}"
./build-codecs.sh
../../pkg/compositor/metal/build-shaders.sh "$out/compositor.metallib"
# Blood's linker allowlist excludes -sectcreate. Embed the same bytes as
# read-only C data; no shader compiler or resources directory at runtime.
xxd -i < "$out/compositor.metallib" > native/library.inc
inc="$PWD/native/library.inc"
stamp="$PWD/native/build.inc"
standalone=
oauth_file=""
oauth_bak=""
trap 'rm -f "$inc" "$stamp"; if [ -n "$standalone" ]; then rm -f "$standalone"; fi; if [ -n "$oauth_bak" ] && [ -f "$oauth_bak" ]; then mv -f "$oauth_bak" "$oauth_file"; fi' EXIT
# Keep packaging metadata in the executable, independent of the caller's env.
commit=${ISOCAST_BUILD_COMMIT:-unknown}
number=${ISOCAST_BUILD_VERSION:-}
case "$commit" in *[!A-Za-z0-9._+-]*) echo 'invalid ISOCAST_BUILD_COMMIT' >&2; exit 1 ;; esac
case "$number" in *[!0-9]*) echo 'invalid ISOCAST_BUILD_VERSION' >&2; exit 1 ;; esac
[ "${#commit}" -le 128 ] && [ "${#number}" -le 32 ] || { echo 'build identity too long' >&2; exit 1; }
origin=dev
if [ -n "${ISOCAST_RELEASE_BUILD:-}$number" ]; then origin=release; fi
printf '"%s:%s:%s"\n' "$commit" "$number" "$origin" > native/build.inc
oauth_file="$PWD/../isocastd-core/account_build.blood"
oauth_bak=""
if [ -n "${ISOCAST_BUILD_TWITCH_CLIENT_ID:-}${ISOCAST_BUILD_YOUTUBE_CLIENT_ID:-}${ISOCAST_BUILD_KICK_CLIENT_ID:-}${ISOCAST_BUILD_YOUTUBE_TOKEN_URL:-}${ISOCAST_BUILD_KICK_TOKEN_URL:-}" ]; then
  for cid in "${ISOCAST_BUILD_TWITCH_CLIENT_ID:-}" "${ISOCAST_BUILD_YOUTUBE_CLIENT_ID:-}" "${ISOCAST_BUILD_KICK_CLIENT_ID:-}"; do
    case "$cid" in *[!A-Za-z0-9._:-]*) echo 'invalid ISOCAST_BUILD_*_CLIENT_ID' >&2; exit 1 ;; esac
    [ "${#cid}" -le 256 ] || { echo 'ISOCAST_BUILD_*_CLIENT_ID too long' >&2; exit 1; }
  done
  for turl in "${ISOCAST_BUILD_YOUTUBE_TOKEN_URL:-}" "${ISOCAST_BUILD_KICK_TOKEN_URL:-}"; do
    if [ -n "$turl" ]; then
      case "$turl" in https://*) ;; *) echo 'ISOCAST_BUILD_*_TOKEN_URL must be https://' >&2; exit 1 ;; esac
      case "$turl" in *[!A-Za-z0-9._:/-]*) echo 'invalid ISOCAST_BUILD_*_TOKEN_URL' >&2; exit 1 ;; esac
      [ "${#turl}" -le 512 ] || { echo 'ISOCAST_BUILD_*_TOKEN_URL too long' >&2; exit 1; }
    fi
  done
  oauth_bak="$out/.account_build.bak.$$"
  cp "$oauth_file" "$oauth_bak"
  printf 'namespace isocastd_core\npriv const BUILD_TWITCH_CLIENT_ID: str = "%s"\npriv const BUILD_YOUTUBE_CLIENT_ID: str = "%s"\npriv const BUILD_KICK_CLIENT_ID: str = "%s"\npriv const BUILD_YOUTUBE_TOKEN_URL: str = "%s"\npriv const BUILD_KICK_TOKEN_URL: str = "%s"\n' \
    "${ISOCAST_BUILD_TWITCH_CLIENT_ID:-}" "${ISOCAST_BUILD_YOUTUBE_CLIENT_ID:-}" "${ISOCAST_BUILD_KICK_CLIENT_ID:-}" \
    "${ISOCAST_BUILD_YOUTUBE_TOKEN_URL:-}" "${ISOCAST_BUILD_KICK_TOKEN_URL:-}" > "$oauth_file"
fi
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
"$BLOOD" build --release --opt "${BLOOD_OPT:-2}" --lto "${BLOOD_LTO:-full}" isocastd.main -o "$bin"
echo "unstripped bytes: $(wc -c < "$bin" | tr -d ' ')"
strip "$bin"
codesign --force --sign - "$bin"
codesign --verify --strict "$bin"
