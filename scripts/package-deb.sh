#!/bin/sh
# Build the Debian package of a Linux build: dist/isocast_<version>-1~<distro>_<arch>.deb
# with the CLI, engine, desktop and helpers in /usr/bin (from BIN_DIR), the
# per-user isocast-openh264-install command (packaging/linux/install.sh),
# the desktop entry and icon in /usr/share, and the docs, notices and
# Cisco's licence in /usr/share/doc/isocast. No OpenH264. Only Ubuntu
# installs maintainer scripts, to manage the browser's AppArmor profile.
#
#   scripts/package-deb.sh BIN_DIR DISTRO     DISTRO: ubuntu24.04 or debian12
#
# Runs on the distribution it packages for (dpkg-shlibdeps reads its
# libraries to compute Depends).
set -eu
. scripts/native-app-target.sh
bin=${1:?usage: scripts/package-deb.sh BIN_DIR DISTRO}
distro=${2:?usage: scripts/package-deb.sh BIN_DIR DISTRO}
case $distro in
ubuntu24.04 | debian12) ;;
*) echo "package-deb: DISTRO must be ubuntu24.04 or debian12, not $distro" >&2; exit 2 ;;
esac
for tool in dpkg-deb dpkg-shlibdeps dpkg-architecture gzip md5sum strip nm strings readelf; do
  command -v "$tool" >/dev/null || { echo "package-deb: $tool is needed (dpkg-dev, binutils)" >&2; exit 1; }
done
version=$(sed -n '/^\[workspace.package\]/,/^\[/s/^version = "\(.*\)"/\1/p' Cargo.toml)
test -n "$version" || { echo "package-deb: no [workspace.package] version in Cargo.toml" >&2; exit 1; }
arch=$(dpkg-architecture -qDEB_HOST_ARCH)
debversion=$version-1~$distro
name=isocast_${debversion}_$arch
work=dist/deb/$name
root=$work/root
maintainer=${DEB_MAINTAINER:-Ryan Vogel <ryan@anoma.ly>}
rm -rf "$work" "dist/$name.deb"
mkdir -p "$root/DEBIAN" "$root/usr/bin" "$root/usr/share/doc/isocast" \
  "$root/usr/share/applications" "$root/usr/share/icons"

if [ "${ISOCAST_RELEASE_PAYLOAD:-}" = blood ]; then export ISOCAST_BLOOD_DIR="${ISOCAST_BLOOD_DIR:-$bin}"; fi
# All helpers must come from the same distribution build as isocastd.
scripts/package-linux.sh --stage-blood "$work/blood" "$root/usr/share/isocast/fonts" deb
if [ -f "$work/blood/isocastd-blood" ]; then install -m 755 "$work/blood/isocastd-blood" "$root/usr/bin/"; fi
exes="isocast isocastd isocast-ui isocast-media isocast-browser isocast-vst2 isocast-vst3"
if [ "${ISOCAST_BLOOD_BUNDLE-0}" = 1 ]; then exes="$exes isocast-log-relay isocast-mcp isocast-run isocast-projector"; fi
for exe in $exes; do
  src=$bin/$exe
  if [ "$exe" = isocast-ui ]; then src=$bin/$app_target; fi
  if [ -f "$work/blood/$exe" ]; then src=$work/blood/$exe; fi
  test -x "$src" || { echo "package-deb: no $src" >&2; exit 1; }
  # Before stripping: OpenH264's entry points defined in a binary mean it
  # was compiled in. (The tarball's binaries arrive stripped, checked the
  # same way by package-linux.sh; nm finds nothing in them here.)
  symbols=$(nm "$src" 2>/dev/null || true)
  if printf '%s\n' "$symbols" | grep -E -q ' [TtWw] _?(WelsCreateSVCEncoder|WelsCreateDecoder)$'; then
    echo "package-deb: $src has OpenH264 compiled in; build without openh264's source feature" >&2
    exit 1
  fi
  install -m 755 "$src" "$root/usr/bin/$exe"
  strip --strip-unneeded "$root/usr/bin/$exe"
  if [ "$exe" = isocast-vst2 ]; then
    mode=$(stat -c '%a' "$root/usr/bin/$exe" 2>/dev/null || stat -f '%Lp' "$root/usr/bin/$exe")
    if [ -L "$root/usr/bin/$exe" ] || [ ! -f "$root/usr/bin/$exe" ] || [ $(( 0$mode & 06022 )) -ne 0 ]; then
      echo "package-deb: isocast-vst2 must be a regular file with (mode & 06022) == 0, got 0$mode" >&2
      exit 1
    fi
  fi
  # No OpenH264 in the package (Cisco's licence covers only its own
  # binary, which each user downloads): OpenH264's own log strings are in
  # a binary only if it was compiled in.
  text=$(strings "$root/usr/bin/$exe")
  if printf '%s\n' "$text" | grep -E -q 'openh264 codec version|CWelsDecoder::'; then
    echo "package-deb: $src contains OpenH264 code" >&2
    exit 1
  fi
done
install -m 755 packaging/linux/install.sh "$root/usr/bin/isocast-openh264-install"
{
  grep -v '^Exec=' packaging/linux/dev.isocast.Isocast.desktop
  echo 'Exec=isocast-ui'
} >"$root/usr/share/applications/dev.isocast.Isocast.desktop"
chmod 644 "$root/usr/share/applications/dev.isocast.Isocast.desktop"
# The icon at every size (hicolor-icon-theme's dpkg trigger updates the
# icon cache).
cp -R packaging/linux/icons/hicolor "$root/usr/share/icons/"
find "$root/usr/share/icons" -type d -exec chmod 755 {} + -o -type f -exec chmod 644 {} +
doc=$root/usr/share/doc/isocast
install -m 644 packaging/deb/copyright packaging/deb/README.Debian packaging/linux/CISCO_H264_LICENSE.txt "$doc/"
gzip -9n -c THIRD_PARTY_NOTICES >"$doc/THIRD_PARTY_NOTICES.gz"
date=$(date -R -u -d "@${SOURCE_DATE_EPOCH:-$(git log -1 --format=%ct 2>/dev/null || date +%s)}")
cat <<CHANGELOG | gzip -9n >"$doc/changelog.Debian.gz"
isocast ($debversion) unstable; urgency=medium

  * Isocast $version for $distro, built from the same sources as the
    isocast-linux tarball.

 -- $maintainer  $date
CHANGELOG
chmod 644 "$doc"/*
if [ "$distro" = ubuntu24.04 ]; then
  # WebKit's sandbox needs unprivileged user namespaces, which Ubuntu
  # restricts to programs with a profile allowing them; the profile
  # attaches to /usr/bin/isocast-browser.
  test -f packaging/deb/apparmor/isocast-browser || { echo "package-deb: no packaging/deb/apparmor/isocast-browser" >&2; exit 1; }
  grep -Eq '^profile[[:space:]]+isocast-browser[[:space:]]+/usr/bin/isocast-browser[[:space:]]' packaging/deb/apparmor/isocast-browser || {
    echo "package-deb: AppArmor profile must attach to /usr/bin/isocast-browser" >&2
    exit 1
  }
  install -D -m 644 packaging/deb/apparmor/isocast-browser "$root/etc/apparmor.d/isocast-browser"
  echo /etc/apparmor.d/isocast-browser >"$root/DEBIAN/conffiles"
  install -m 755 packaging/deb/postinst packaging/deb/postrm "$root/DEBIAN/"
  chmod 644 "$root/DEBIAN/conffiles"
fi
if find "$root" -iname '*openh264*' ! -name isocast-openh264-install | grep -q .; then
  echo "package-deb: the package must not contain OpenH264" >&2
  exit 1
fi

# Depends: the libraries the binaries link (dpkg-shlibdeps), plus those
# they load at run time, which it can't see: Vulkan (with a driver: Mesa's,
# whose lavapipe works without a GPU, unless another vulkan-icd is there), Wayland, X11 and xkbcommon for the window, and
# curl/bzip2/certificates for isocast-openh264-install.
mkdir -p "$work/debian"
printf 'Source: isocast\n\nPackage: isocast\nArchitecture: any\n' >"$work/debian/control"
set --
for exe in $exes; do set -- "$@" "root/usr/bin/$exe"; done
shlibs=$(cd "$work" && dpkg-shlibdeps -O "$@" |
  sed -n 's/^shlibs:Depends=//p')
test -n "$shlibs" || { echo "package-deb: dpkg-shlibdeps found no dependencies" >&2; exit 1; }
# Per-buffer audio timestamps need PipeWire >= 1.0.5, but startup doesn't.
pw=libpipewire-0.3-0
[ "$distro" != ubuntu24.04 ] || pw=libpipewire-0.3-0t64
for exe in isocastd isocast-ui; do
  needed=$(readelf -d "$root/usr/bin/$exe")
  case "$needed" in *libpipewire*) echo "package-deb: $exe still links PipeWire" >&2; exit 1 ;; esac
done
# Only the media helper links GStreamer. dpkg-shlibdeps includes its libraries
# in this full desktop package; decoder plugins remain recommendations.
for exe in isocastd isocast-media; do
  needed=$(readelf -d "$root/usr/bin/$exe")
  case "$exe:$needed" in
    isocastd:*libgst*) echo 'isocastd still links GStreamer' >&2; exit 1 ;;
    isocast-media:*libgstreamer-1.0.so*) ;;
    isocast-media:*) echo 'media helper missing GStreamer dependency' >&2; exit 1 ;;
  esac
done
case $shlibs in
*libgstreamer1.0-0*) ;;
*) echo "package-deb: isocast-media is packaged but Depends lacks libgstreamer1.0-0: $shlibs" >&2; exit 1 ;;
esac
runtime="libvulkan1, mesa-vulkan-drivers | vulkan-icd, libwayland-client0, libwayland-cursor0, libwayland-egl1, libxkbcommon0, libxkbcommon-x11-0, libx11-6, libx11-xcb1, libxcursor1, libxrandr2, libxi6, curl, bzip2, ca-certificates"
# gtk4-broadwayd is a separate executable, invisible to dpkg-shlibdeps.
runtime="$runtime, libgtk-4-bin"
needed=$(readelf -d "$root/usr/bin/isocast-browser")
case $needed in
*libwebkitgtk-6.0.so.4*) ;;
*) echo 'package-deb: browser helper missing WebKitGTK 6 dependency' >&2; exit 1 ;;
esac
case $shlibs in
*libwebkitgtk-6.0-4*) ;;
*) echo "package-deb: isocast-browser is packaged but Depends lacks libwebkitgtk-6.0-4: $shlibs" >&2; exit 1 ;;
esac
size=$(du -sk --exclude=DEBIAN "$root" | cut -f1)
# dlopen dependencies do not appear in shlibs. The two supported distributions
# differ on time64 library package names. NVIDIA's driver is hardware-specific.
if [ "${ISOCAST_ENGINE_TARGET:-isocastd}" = isocastd-blood ]; then
  glib=libglib2.0-0
  [ "$distro" != ubuntu24.04 ] || glib=libglib2.0-0t64
  runtime="$runtime, $pw, libdbus-1-3, libsecret-1-0, $glib, libgdk-pixbuf-2.0-0, libpango-1.0-0, libpangocairo-1.0-0, libpangoft2-1.0-0, libcairo2, libfontconfig1, libva2, libva-drm2, libvo-aacenc0, libopus0"
fi
cat >"$root/DEBIAN/control" <<CONTROL
Package: isocast
Version: $debversion
Architecture: $arch
Maintainer: $maintainer
Installed-Size: $size
Depends: $shlibs, $runtime
Recommends: $pw (>= 1.0.5), pipewire, wireplumber, xdg-desktop-portal, xdg-utils, gstreamer1.0-plugins-base, gstreamer1.0-plugins-good, gstreamer1.0-libav
Section: video
Priority: optional
Homepage: https://isocast.com
Description: screen and camera recorder that records every source as its own file
 Isocast records your scenes, and every source as its own file (ISO), with
 a desktop app laid out like OBS Studio, a CLI (isocast) and an MCP server
 for agents, all controlling one engine (isocastd).
 .
 H.264 needs Cisco's OpenH264, which each user downloads with
 isocast-openh264-install (not included in this package).
CONTROL
(cd "$root" && find usr -type f | LC_ALL=C sort | xargs md5sum) >"$root/DEBIAN/md5sums"
chmod 644 "$root/DEBIAN/control" "$root/DEBIAN/md5sums"
find "$root" -type d -exec chmod 755 {} +
dpkg-deb --root-owner-group -Zxz --build "$root" "dist/$name.deb" >/dev/null
echo "dist/$name.deb"
