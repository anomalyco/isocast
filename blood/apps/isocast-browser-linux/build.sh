#!/bin/sh
set -eu
do_check=0
do_test=0
while [ "$#" -gt 0 ]; do
    case "$1" in
        --check) do_check=1; shift ;;
        --test) do_test=1; shift ;;
        *) echo "usage: $0 [--check] [--test]" >&2; exit 2 ;;
    esac
done
out=${OUT_DIR:-"$(dirname "$0")/out"}
mkdir -p "$out"
bin="$(cd "$out" && pwd)/isocast-browser"
cd "$(dirname "$0")"
: "${BLOOD:=blood}"
opt="${BLOOD_OPT:-z}"
lto="${BLOOD_LTO:-off}"
if [ "$(uname -m)" = x86_64 ] && [ -z "${BLOOD_CPU+x}" ]; then export BLOOD_CPU=generic; fi

# Blood builds C with a clean environment. Stage pkg-config's multiarch
# header flags in a private copy of the manifest, leaving sources untouched.
# Arch-specific include dirs outside /usr/include (such as Fedora's
# /usr/lib64/*/include) are copied into the temporary package because Blood's
# c_flags allowlist rejects -I/usr/lib64/....
tmp=$(mktemp -d "${TMPDIR:-/tmp}/isocast-webkit.XXXXXXXX")
trap 'rm -rf "$tmp"' EXIT
mkdir -p "$tmp/native/pkg-inc"
cp ./*.blood "$tmp/"
cp native/*.c "$tmp/native/"
inc_flags=""
for flag in $(pkg-config --cflags-only-I webkitgtk-6.0 gio-unix-2.0); do
    case "$flag" in
        -I/usr/include|-I/usr/include/*|-I/usr/local/include|-I/usr/local/include/*)
            inc_flags="${inc_flags:+$inc_flags }$flag"
            ;;
        -I/*)
            dir="${flag#-I}"
            if [ -d "$dir" ]; then cp -RL "$dir"/. "$tmp/native/pkg-inc/"; fi
            ;;
        *)
            echo "isocast-browser-linux: unexpected include flag: $flag" >&2
            exit 1
            ;;
    esac
done
awk -v flags="$inc_flags" '
    /include_dirs: \[/ {
        sub(/\]$/, ", \"native/pkg-inc\"]")
    }
    /c_flags: \[/ {
        n = split(flags, words, " ")
        for (i = 1; i <= n; ++i) {
            if (words[i] !~ /^-I[-_+.a-zA-Z0-9\/]+$/) exit 1
            sub(/\]$/, ", \"" words[i] "\"]")
        }
    }
    { print }
' package.blood > "$tmp/package.blood"
test -s native/audio.js
od -An -v -t u1 native/audio.js | awk '{$1=$1; gsub(/ /,","); print $0 ","}' > "$tmp/native/audio.inc"
cd "$tmp"
"$BLOOD" --all-errors load .
if [ "$do_check" -eq 1 ]; then
    "$BLOOD" --all-errors check isocast-browser-linux
    "$BLOOD" lint isocast-browser-linux
fi
if [ "$do_test" -eq 1 ]; then
    BLOOD_RT_SCRUB=1 BLOOD_RT_NOCACHE=1 "$BLOOD" test --engine native isocast-browser-linux
fi
"$BLOOD" build --release --opt "$opt" --lto "$lto" isocast_browser_linux.main -o "$bin"
strip --strip-unneeded "$bin" || strip "$bin"
echo "isocast-browser: $(wc -c < "$bin" | tr -d ' ') bytes"
