#!/bin/sh
set -eu
out=${OUT_DIR:-"$(dirname "$0")/out"}
mkdir -p "$out"
bin="$(cd "$out" && pwd)/isocast-browser"
cd "$(dirname "$0")"
: "${BLOOD:=blood}"
if [ "$(uname -m)" = x86_64 ] && [ -z "${BLOOD_CPU+x}" ]; then export BLOOD_CPU=generic; fi

# Blood builds C with a clean environment. Stage pkg-config's multiarch
# header flags in a private copy of the manifest, leaving sources untouched.
tmp=$(mktemp -d "${TMPDIR:-/tmp}/isocast-webkit.XXXXXXXX")
trap 'rm -rf "$tmp"' EXIT
mkdir "$tmp/native"
cp ./*.blood "$tmp/"
cp native/*.c "$tmp/native/"
flags=$(pkg-config --cflags-only-I webkitgtk-6.0 gio-unix-2.0)
awk -v flags="$flags" '
    /c_flags: \[/ {
        n = split(flags, words, " ")
        for (i = 1; i <= n; ++i) {
            if (words[i] !~ /^-I[-_+.a-zA-Z0-9/]+$/) exit 1
            sub(/\]$/, ", \"" words[i] "\"]")
        }
    }
    { print }
' package.blood > "$tmp/package.blood"
test -s native/audio.js
od -An -v -t u1 native/audio.js | awk '{$1=$1; gsub(/ /,","); print $0 ","}' > "$tmp/native/audio.inc"
cd "$tmp"
"$BLOOD" load .
if [ "${1:-}" = --check ]; then
    "$BLOOD" check isocast-browser-linux
    "$BLOOD" lint isocast-browser-linux
    "$BLOOD" test --engine native isocast-browser-linux
fi
"$BLOOD" build --release --opt z --lto off isocast_browser_linux.main -o "$bin"
strip "$bin"
echo "isocast-browser: $(wc -c < "$bin" | tr -d ' ') bytes"
