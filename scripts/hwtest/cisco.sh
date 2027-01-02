#!/bin/sh
# Called once on Linux, only after the engine finds no H.264 provider.
set -eu
umask 077
dest=$1
case "$(uname -m)" in
    x86_64)
        lib=libopenh264-2.6.0-linux64.8.so
        packed=27ab53323c110b76214c1c72222f459d17febbcd1e252136cadc292b0308d75b
        plain=2f0cde7c6a6abcf5cae76942894ea42897fa677bce4ed6c91a24dd1b041d5f04 ;;
    aarch64|arm64)
        lib=libopenh264-2.6.0-linux-arm64.8.so
        packed=a78aea7970150f46bcd3bb7994c9e6dd90bd7a9ea785920f5a73f6964e3fcda7
        plain=12e7b33623667cdab0e575170c147b1b36eadb77d0d2aa7ceb5afd3e58902140 ;;
    *) exit 1 ;;
esac
curl -q -fsSL --proto '=https' --proto-redir '=https' --tlsv1.2 --connect-timeout 45 --max-time 900 \
    --speed-limit 1 --speed-time 45 --retry 3 --retry-all-errors --retry-max-time 900 \
    -o "$dest.bz2" "https://ciscobinary.openh264.org/$lib.bz2"
echo "$packed  $dest.bz2" | sha256sum -c -
bzip2 -dc "$dest.bz2" > "$dest.part"
echo "$plain  $dest.part" | sha256sum -c -
mv "$dest.part" "$dest"
