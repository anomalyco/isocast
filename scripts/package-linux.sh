#!/bin/sh
# Package a Linux build: dist/isocast-linux-<arch>.tar.gz holding isocast,
# isocastd, isocast-ui and the source and VST helpers (from BIN_DIR, default
# target/release), the desktop entry, icons, install.sh and
# README.txt (packaging/linux). No OpenH264: install.sh downloads Cisco's
# binary on the user's computer.
#
#   scripts/package-linux.sh [BIN_DIR]
# ISOCAST_BLOOD_DIR holds the independently selected Blood builds. The
# Debian and RPM packagers use --stage-blood BIN_DEST FONT_DEST too.
set -eu
. scripts/native-app-target.sh
engine=${ISOCAST_ENGINE_TARGET:-isocastd}
ui=${ISOCAST_APP_TARGET:-$app_target}
cli=${ISOCAST_CLI_TARGET:-isocast}
bundle=${ISOCAST_BLOOD_BUNDLE-0}
die() { echo "package-linux: $*" >&2; exit 1; }
case $engine in isocastd|isocastd-blood) ;; *) die 'ISOCAST_ENGINE_TARGET must be isocastd or isocastd-blood' ;; esac
case $ui in isocast-rune|isocast-ui-blood) ;; *) die 'ISOCAST_APP_TARGET must be isocast-rune or isocast-ui-blood' ;; esac
case $cli in isocast|isocast-ctl) ;; *) die 'ISOCAST_CLI_TARGET must be isocast or isocast-ctl' ;; esac
case $bundle in 0|1) ;; *) die 'ISOCAST_BLOOD_BUNDLE must be 0 or 1' ;; esac

stage_exe() {
  src=${ISOCAST_BLOOD_DIR:?set ISOCAST_BLOOD_DIR to the Blood build output}/$1
  [ -f "$src" ] && [ -s "$src" ] && [ -x "$src" ] || die "missing or non-executable Blood binary: $src"
  mkdir -p "$2"
  install -m 755 "$src" "$2/$3"
}
stage_blood() {
  if [ "$engine" = isocastd-blood ]; then
    stage_exe "$engine" "$1" isocastd
    stage_exe isocast-media "$1" isocast-media
    stage_exe isocast-browser "$1" isocast-browser
    stage_exe isocast-vst2 "$1" isocast-vst2
    stage_exe isocast-vst3 "$1" isocast-vst3
  fi
  if [ "$cli" = isocast-ctl ]; then stage_exe "$cli" "$1" isocast; fi
  if [ "$ui" = isocast-ui-blood ]; then
    stage_exe "$ui" "$1" isocast-ui
    fonts=$ISOCAST_BLOOD_DIR/fonts
    if [ ! -d "$fonts" ]; then fonts=assets/fonts; fi
    if [ -d "$fonts" ]; then
      for font in "$fonts"/*.ttf "$fonts"/LICENSE-*; do
        if [ -f "$font" ]; then mkdir -p "$2"; install -m 644 "$font" "$2/"; fi
      done
    fi
  fi
  if [ "$bundle" = 1 ]; then
    stage_exe isocast-log-relay "$1" isocast-log-relay
    stage_exe isocast-mcp "$1" isocast-mcp
    stage_exe isocast-run "$1" isocast-run
  fi
}
if [ "${1:-}" = --stage-blood ]; then
  stage_blood "${2:?missing binary destination}" "${3:?missing font destination}"
  exit 0
fi
bin=${1:-target/release}
for tool in nm strings strip; do
  command -v "$tool" >/dev/null || { echo "package-linux: $tool is needed (binutils)" >&2; exit 1; }
done
arch=$(uname -m)
name=isocast-linux-$arch
out=dist/$name
rm -rf "$out" "dist/$name.tar.gz"
mkdir -p "$out"
stage_blood "$out" "$out/fonts"
exes="isocast isocastd isocast-ui isocast-media isocast-browser isocast-vst2 isocast-vst3"
if [ "$bundle" = 1 ]; then exes="$exes isocast-log-relay isocast-mcp isocast-run"; fi
for exe in $exes; do
  src=$bin/$exe
  if [ "$exe" = isocast-ui ]; then src=$bin/$app_target; fi
  if [ -f "$out/$exe" ]; then src=$out/$exe; fi
  test -x "$src" || { echo "package-linux: no $src" >&2; exit 1; }
  # No OpenH264 compiled in: Cisco's licence covers only its own binary,
  # which install.sh downloads (crates/isocast-openh264 loads it).
  # build-all strips Blood binaries. Check any remaining dynamic definitions
  # and still scan their strings below. Rust must arrive unstripped.
  symbols=$(nm "$src")
  if [ -z "$symbols" ] && [ "$src" = "$out/$exe" ]; then
    symbols=$(nm -D "$src")
  elif [ -z "$symbols" ]; then
    echo "package-linux: $src has no symbols; pass an unstripped build so the OpenH264 check cannot be bypassed" >&2
    exit 1
  fi
  if printf '%s\n' "$symbols" | grep -E -q ' [TtWw] _?(WelsCreateSVCEncoder|WelsCreateDecoder)$'; then
    echo "package-linux: $src has OpenH264 compiled in; build without openh264's source feature" >&2
    exit 1
  fi
  if [ "$src" != "$out/$exe" ]; then cp "$src" "$out/$exe"; fi
  # Symbols off the copies: about half the size (crash logs keep their
  # addresses; the build keeps its own symbols).
  strip "$out/$exe"
  if [ "$exe" = isocast-vst2 ]; then
    # The daemon refuses symlinks or group/world-writable or suid/sgid helpers ((mode & 06022) != 0).
    chmod go-w,a-s "$out/$exe"
    mode=$(stat -c '%a' "$out/$exe" 2>/dev/null || stat -f '%Lp' "$out/$exe")
    if [ -L "$out/$exe" ] || [ ! -f "$out/$exe" ] || [ $(( 0$mode & 06022 )) -ne 0 ]; then
      die "isocast-vst2 must be a regular file with (mode & 06022) == 0, got 0$mode"
    fi
  fi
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
# The portable installer uses an explicit file list. Extend only the copy
# shipped with this payload, including the engine-only helper set.
if [ "$bundle" = 1 ] || [ -d "$out/fonts" ]; then
  extra=
  if [ "$bundle" = 1 ]; then extra="isocast-log-relay isocast-mcp isocast-run "; fi
  sed -e "s/^exes='/exes='$extra/" -e '/^  for name in \$exes install.sh; do/i\
  if [ "$engine_only" = 0 ] && [ -d "$here/fonts" ]; then\
    mkdir -p "$lib/fonts"\
    install -m 644 "$here"/fonts/* "$lib/fonts/"\
  fi
' packaging/linux/install.sh > "$out/install.sh"
fi
chmod 755 "$out/install.sh"
if find "$out" -iname '*openh264*' | grep -q .; then
  echo "package-linux: the package must not contain OpenH264" >&2
  exit 1
fi
python3 scripts/linux-glibc-check.py "$out"
tar -C dist -czf "dist/$name.tar.gz" "$name"
echo "dist/$name.tar.gz"
