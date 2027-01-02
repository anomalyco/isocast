#!/bin/sh
# Package a Linux build: dist/isocast-linux-<arch>.tar.gz holding isocast,
# isocastd, isocast-ui and the source and VST helpers (from BIN_DIR, default
# target/release), the desktop entry, icons, install.sh and
# README.txt (packaging/linux). No OpenH264: install.sh downloads Cisco's
# binary on the user's computer.
#
#   scripts/package-linux.sh [BIN_DIR]
# ISOCAST_BLOOD_DIR holds the independently selected Blood builds (build the
# daemon with ISOCAST_PACKAGED_BUILD=1 blood/build-all.sh ... so it carries
# the packaged AAC stamp). The Debian and RPM packagers use --stage-blood
# BIN_DEST FONT_DEST too.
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
if [ "$cli" = isocast-ctl ] && [ "$bundle" != 1 ]; then die 'isocast-ctl requires ISOCAST_BLOOD_BUNDLE=1 (isocast-mcp and isocast-run)'; fi
if [ "${ISOCAST_RELEASE_PAYLOAD:-}" = blood ]; then
  [ "$engine:$ui:$cli:$bundle" = isocastd-blood:isocast-ui-blood:isocast-ctl:1 ] ||
    die 'incomplete Blood release selectors'
  ISOCAST_BLOOD_DIR=${ISOCAST_BLOOD_DIR:-target/release}
  export ISOCAST_BLOOD_DIR
fi

if [ "${1:-}" = --build-blood ]; then
  [ "${ISOCAST_RELEASE_PAYLOAD:-}" = blood ] || die 'select the Blood release payload before building'
  commit=${ISOCAST_BUILD_COMMIT:-$(git rev-parse HEAD)}
  case $commit in *[!0-9a-f]*) die 'invalid ISOCAST_BUILD_COMMIT' ;; esac
  [ "${#commit}" = 40 ] || die 'expected the full release commit'
  if [ -d .git ]; then [ "$(git rev-parse HEAD)" = "$commit" ] || die 'checkout differs from ISOCAST_BUILD_COMMIT'; fi
  export ISOCAST_BUILD_COMMIT="$commit" BLOOD_MIN_FREE_GB="${BLOOD_MIN_FREE_GB:-3}" BLOOD_TIMEOUT_SEC=2400
  # Use matching LLVM and LLD for whole-program LTO (including on bookworm).
  if [ -x /usr/lib/llvm-19/bin/clang ]; then
    export BLOOD_CC=/usr/lib/llvm-19/bin/clang BLOOD_LLVM_BIN=/usr/lib/llvm-19/bin
    export PATH="$BLOOD_LLVM_BIN:$PATH"
  fi
  # Stamp both release and nightly packages (ISOCAST_RELEASE_BUILD may be empty).
  export BLOOD_REQUIRE_VK=1 BLOOD_TOOLCHAIN=local ISOCAST_PACKAGED_BUILD=1
  BLOOD_BIN=$(scripts/blood-toolchain.sh --print-bin)
  export BLOOD_BIN
  blood/build-all.sh --only isocastd --only ctl --only isocast-ui --only isocast-media \
    --only isocast-browser-linux --only isocast-vst2 --only isocast-vst3 --only log-relay \
    --only mcp --only isocast-run --only projector --check --out "$ISOCAST_BLOOD_DIR"
  grep -aFq "$commit" "$ISOCAST_BLOOD_DIR/isocast-ctl" || die 'CLI is missing the release commit'
  # Preserve the SDK's MIT notice alongside the app and its fonts.
  notice="$ISOCAST_BLOOD_DIR/LICENSE-wgpu-native"
  curl --proto '=https' -fsSL --retry 3 --max-time 120 -o "$notice" \
    https://raw.githubusercontent.com/gfx-rs/wgpu-native/v29.0.1.1/LICENSE.MIT
  echo "c7fea58d1cfe49634cd92e54fc10a9d871f4b275321a4cd8c09e449122caaeb4  $notice" | sha256sum -c -
  LD_BIND_NOW=1 "$ISOCAST_BLOOD_DIR/isocast-browser" --sandbox-status
  LD_BIND_NOW=1 "$ISOCAST_BLOOD_DIR/isocast-ui-blood" --version | grep -F '(blood)'
  version=$(sed -n '/^\[workspace.package\]/,/^\[/s/^version = "\(.*\)"/\1/p' Cargo.toml)
  "$ISOCAST_BLOOD_DIR/isocastd-blood" --build-identity | python3 -c '
import json, os, sys
identity = json.load(sys.stdin)
if (identity["version"] != sys.argv[1] or identity["commit"] != os.environ["ISOCAST_BUILD_COMMIT"]
        or (os.getenv("ISOCAST_RELEASE_BUILD") and identity["provenance"] != "release")):
    sys.exit(f"Incorrect build identity: {identity}")
print("Verified build identity:", identity)' "$version"
  exit 0
fi

# Run after installation in a clean distro, before adding any build tools.
if [ "${1:-}" = --verify-blood ]; then
  [ "${ISOCAST_RELEASE_PAYLOAD:-}" = blood ] || die 'expected the Blood release payload'
  dir=${2:?missing installed binary directory}
  for name in isocast isocastd isocast-ui isocast-media isocast-browser isocast-vst2 isocast-vst3 isocast-log-relay isocast-mcp isocast-run isocast-projector; do
    test -x "$dir/$name" || die "missing installed executable: $name"
    libs=$(ldd -r "$dir/$name" 2>&1) || die "$name: $libs"
    if echo "$libs" | grep -Eq 'not found|undefined symbol|libwgpu_native'; then die "$name: $libs"; fi
  done
  LD_BIND_NOW=1 "$dir/isocast-ui" --version | grep -F '(blood)'
  LD_BIND_NOW=1 "$dir/isocast-projector" --version | grep -F 'isocast-projector'
  python3 - <<'PY'
from ctypes import CDLL
for name in ("libpipewire-0.3.so.0", "libdbus-1.so.3", "libsecret-1.so.0",
             "libglib-2.0.so.0", "libgobject-2.0.so.0", "libgdk_pixbuf-2.0.so.0",
             "libpango-1.0.so.0", "libpangocairo-1.0.so.0", "libpangoft2-1.0.so.0",
             "libcairo.so.2", "libfontconfig.so.1", "libwayland-client.so.0",
             "libvulkan.so.1", "libva.so.2", "libva-drm.so.2", "libopus.so.0"):
    CDLL(name)
PY
  exit 0
fi

stage_exe() {
  src=${ISOCAST_BLOOD_DIR:?set ISOCAST_BLOOD_DIR to the Blood build output}/$1
  [ -f "$src" ] && [ -s "$src" ] && [ -x "$src" ] || die "missing or non-executable Blood binary: $src"
  mkdir -p "$2"
  install -m 755 "$src" "$2/$3"
}
stage_blood() {
  if [ "$engine" = isocastd-blood ]; then
    daemon_src=${ISOCAST_BLOOD_DIR:?set ISOCAST_BLOOD_DIR to the Blood build output}/$engine
    [ -f "$daemon_src" ] && [ -s "$daemon_src" ] && [ -x "$daemon_src" ] ||
      die "missing or non-executable Blood binary: $daemon_src"
    grep -aFq 'isocast:packaged-linux-aac=1' "$daemon_src" ||
      die "$daemon_src was not built for packaging (missing AAC stamp); rebuild with: ISOCAST_PACKAGED_BUILD=1 blood/build-all.sh --only isocastd ..."
    stage_exe "$engine" "$1" isocastd
    stage_exe isocast-media "$1" isocast-media
    stage_exe isocast-browser "$1" isocast-browser
    stage_exe isocast-vst2 "$1" isocast-vst2
    stage_exe isocast-vst3 "$1" isocast-vst3
  fi
  if [ "$cli" = isocast-ctl ]; then stage_exe "$cli" "$1" isocast; fi
  if [ "$ui" = isocast-ui-blood ]; then
    stage_exe "$ui" "$1" isocast-ui
  fi
  if [ "$ui" = isocast-ui-blood ] || [ "$engine" = isocastd-blood ]; then
    req_fonts="MonaSans-Regular.ttf MonaSans-Light.ttf MonaSans-Medium.ttf MonaSans-SemiBold.ttf HubotSans-Medium.ttf MartianMono-ExtraLight.ttf"
    fonts=$ISOCAST_BLOOD_DIR/fonts
    fonts_ok=1
    for rf in $req_fonts; do
      if [ ! -s "$fonts/$rf" ]; then fonts_ok=0; break; fi
    done
    if [ "$fonts_ok" -ne 1 ]; then fonts=assets/fonts; fi
    if [ "${ISOCAST_RELEASE_PAYLOAD:-}" = blood ] || [ "$engine" = isocastd-blood ]; then
      for rf in $req_fonts; do
        [ -s "$fonts/$rf" ] || die "missing bundled font $rf in $fonts"
      done
    fi
    if [ "${ISOCAST_RELEASE_PAYLOAD:-}" = blood ] && [ "$ui" = isocast-ui-blood ]; then
      mkdir -p "$2"
      install -m 644 "$ISOCAST_BLOOD_DIR/LICENSE-wgpu-native" "$2/"
    fi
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
    stage_exe isocast-projector "$1" isocast-projector
  fi
}
# CLI and desktop prefer this adjacent launcher. The native engine loads a
# SONAME or BLOOD_OPENH264_PATH; the per-user installer downloads a differently
# named file. Reuse its exact pins, without putting a home directory on the
# library search path. The real isocastd remains an ordinary sibling ELF.
codec_launcher() {
  {
    echo '#!/bin/sh'
    echo 'set -eu'
    sed -n '/^openh264_version=/,/^esac$/p' packaging/linux/install.sh
    cat <<'DIR'
dir=$(dirname "$(readlink -f "$0")")
DIR
    if [ "${2:-}" = bundled ]; then
      cat <<'AAC'
if [ ! -s "$dir/lib/libvo-aacenc.so.0" ]; then
  echo "isocastd-blood: missing bundled AAC library: $dir/lib/libvo-aacenc.so.0" >&2
  exit 1
fi
AAC
    fi
    cat <<'LAUNCH'
if [ -z "${BLOOD_OPENH264_PATH:-}" ] && [ -n "${HOME:-}" ] && [ -n "$openh264_file" ]; then
  codec="$HOME/.local/lib/isocast/$openh264_file"
  if [ -f "$codec" ] && [ "$(sha256sum < "$codec" | cut -d' ' -f1)" = "$openh264_sha256" ]; then
    export BLOOD_OPENH264_PATH="$codec"
  fi
fi
exec "$dir/isocastd" "$@"
LAUNCH
  } > "$1/isocastd-blood"
  grep -q 'openh264_sha256=' "$1/isocastd-blood" || die 'missing OpenH264 pins'
  chmod 755 "$1/isocastd-blood"
}
# Fedora and portable installs cannot rely on a distro vo-aacenc package.
# Extract only Debian's Apache-2.0 shared object and attribution (never run
# maintainer scripts). isocastd loads it from its sibling lib dir without
# rewriting the ELF binary, and fails startup if AAC is missing.
bundle_aac() (
  case $(uname -m) in
    x86_64) cpu=amd64; digest=58677862f52f5246ed2f77c0329552b5a2ee714989044a1e1790cb373d0fa90b ;;
    aarch64) cpu=arm64; digest=b86d13dae80e35813d01492f4056aa924b08b41698468ab1d17425860f3d0151 ;;
    *) die 'unsupported AAC architecture' ;;
  esac
  tmp=$(mktemp -d)
  trap 'rm -rf "$tmp"' EXIT
  curl --proto '=https' -fsSL --retry 3 --max-time 120 -o "$tmp/vo.deb" \
    "https://deb.debian.org/debian/pool/main/v/vo-aacenc/libvo-aacenc0_0.1.3-2_$cpu.deb"
  echo "$digest  $tmp/vo.deb" | sha256sum -c -
  ar p "$tmp/vo.deb" data.tar.xz | tar -xJf - -C "$tmp" \
    "./usr/lib/$(uname -m)-linux-gnu/libvo-aacenc.so.0.0.4" ./usr/share/doc/libvo-aacenc0/copyright
  mkdir -p "$1"
  install -m 755 "$tmp"/usr/lib/*/libvo-aacenc.so.0.0.4 "$1/libvo-aacenc.so.0"
  install -m 644 "$tmp/usr/share/doc/libvo-aacenc0/copyright" "$1/NOTICE-vo-aacenc"
)
if [ "${1:-}" = --stage-blood ]; then
  stage_blood "${2:?missing binary destination}" "${3:?missing font destination}"
  if [ "$engine" = isocastd-blood ] && [ "${4:-}" = deb ]; then codec_launcher "$2"; fi
  if [ "$engine" = isocastd-blood ] && [ "${4:-}" = rpm ]; then
    bundle_aac "$2/../lib64/isocast"
  fi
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
if [ "$bundle" = 1 ]; then exes="$exes isocast-log-relay isocast-mcp isocast-run isocast-projector"; fi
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
if [ "$engine" = isocastd-blood ]; then
  codec_launcher "$out" bundled
  bundle_aac "$out/lib"
fi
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
