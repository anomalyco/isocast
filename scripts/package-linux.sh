#!/bin/sh
# Package a Linux build: dist/isocast-linux-<arch>.tar.gz holding isocast,
# isocastd, isocast-ui and the source and VST helpers (from BIN_DIR, default
# target/release), the desktop entry, icons, install.sh and
# README.txt (packaging/linux). No OpenH264: install.sh downloads Cisco's
# binary on the user's computer.
#
#   scripts/package-linux.sh [BIN_DIR]
set -eu
. scripts/native-app-target.sh
bin=${1:-target/release}
for tool in nm strings strip; do
  command -v "$tool" >/dev/null || { echo "package-linux: $tool is needed (binutils)" >&2; exit 1; }
done
arch=$(uname -m)
name=isocast-linux-$arch
out=dist/$name
rm -rf "$out" "dist/$name.tar.gz"
mkdir -p "$out"
for exe in isocast isocastd isocast-ui isocast-media isocast-browser isocast-vst2 isocast-vst3; do
  src=$bin/$exe
  if [ "$exe" = isocast-ui ]; then src=$bin/$app_target; fi
  test -x "$src" || { echo "package-linux: no $src" >&2; exit 1; }
  # No OpenH264 compiled in: Cisco's licence covers only its own binary,
  # which install.sh downloads (crates/isocast-openh264 loads it).
  symbols=$(nm "$src")
  if [ -z "$symbols" ]; then
    echo "package-linux: $src has no symbols; pass an unstripped build so the OpenH264 check cannot be bypassed" >&2
    exit 1
  fi
  if printf '%s\n' "$symbols" | grep -E -q ' [TtWw] _?(WelsCreateSVCEncoder|WelsCreateDecoder)$'; then
    echo "package-linux: $src has OpenH264 compiled in; build without openh264's source feature" >&2
    exit 1
  fi
  cp "$src" "$out/$exe"
  # Symbols off the copies: about half the size (crash logs keep their
  # addresses; the build keeps its own symbols).
  strip "$out/$exe"
  # OpenH264's own log strings, there only if it was compiled in (the
  # loader names the entry points it looks up, so those prove nothing).
  text=$(strings "$out/$exe")
  if printf '%s\n' "$text" | grep -E -q 'openh264 codec version|CWelsDecoder::'; then
    echo "package-linux: $out/$exe contains OpenH264 code" >&2
    exit 1
  fi
done
cp -R packaging/linux/icons "$out/"
cp packaging/linux/dev.isocast.Isocast.desktop \
  packaging/linux/install.sh packaging/linux/README.txt packaging/linux/CISCO_H264_LICENSE.txt "$out/"
cp LICENSE-MIT LICENSE-APACHE THIRD_PARTY_NOTICES "$out/"
chmod 755 "$out/install.sh"
if find "$out" -iname '*openh264*' | grep -q .; then
  echo "package-linux: the package must not contain OpenH264" >&2
  exit 1
fi
python3 scripts/linux-glibc-check.py "$out"
tar -C dist -czf "dist/$name.tar.gz" "$name"
echo "dist/$name.tar.gz"
