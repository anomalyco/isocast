#!/bin/bash
# Run in a fresh CI container with the native package from the build job.
set -euo pipefail
case $1 in
archlinux)
  pacman -Syu --noconfirm vulkan-swrast
  pacman -U --noconfirm dist/isocast-git-*.pkg.tar.zst
  ;;
fedora)
  dnf --disablerepo='*cisco*' install -y ./dist/*/isocast-[0-9]*.rpm noopenh264 mesa-vulkan-drivers
  ;;
*) exit 2 ;;
esac

# Check the installed payload before adding the smoke harness's tools.
for exe in /usr/bin/isocast{,d,-ui,-browser,-media,-vst2,-vst3}; do
  test -x "$exe"
  libs=$(ldd "$exe")
  if grep -F 'not found' <<< "$libs"; then exit 1; fi
done
grep -Fx 'Exec=isocast-ui' /usr/share/applications/dev.isocast.Isocast.desktop
test -s /usr/share/icons/hicolor/scalable/apps/dev.isocast.Isocast.svg
command -v gtk4-broadwayd
export XDG_RUNTIME_DIR=/tmp/isocast-runtime LP_NUM_THREADS=2
mkdir -m 700 "$XDG_RUNTIME_DIR"
if [[ ${ISOCAST_RELEASE_PAYLOAD:-} == blood ]]; then
  dnf --disablerepo='*cisco*' install -y python3
  scripts/package-linux.sh --verify-blood /usr/bin
  test -s /usr/share/isocast/fonts/MonaSans-Regular.ttf
  test -s /usr/lib64/isocast/libvo-aacenc.so.0
  test -s /usr/lib64/isocast/NOTICE-vo-aacenc
  aac_libs=$(ldd -r /usr/lib64/isocast/libvo-aacenc.so.0 2>&1)
  if grep -Eq 'not found|undefined symbol' <<< "$aac_libs"; then echo "$aac_libs" >&2; exit 1; fi
  python3 -c 'import ctypes; ctypes.CDLL("/usr/lib64/isocast/libvo-aacenc.so.0").voGetAACEncAPI'
  # A missing bundled AAC library must remain fatal on startup, even if a
  # system copy is installed.
  tmp=$(mktemp -d)
  mkdir "$tmp/lib"
  cp /usr/bin/isocastd "$tmp/isocastd"
  cp /usr/lib64/isocast/NOTICE-vo-aacenc "$tmp/lib/"
  rc=0
  ISOCAST_SOCKET="$tmp/engine.sock" ISOCAST_SETUP="$tmp/setup.toml" \
    timeout 10 "$tmp/isocastd" >"$tmp/out" 2>&1 || rc=$?
  if [[ $rc -ne 1 ]]; then cat "$tmp/out" >&2; rm -rf "$tmp"; exit 1; fi
  grep -F 'libvo-aacenc.so.0' "$tmp/out"
  rm -rf "$tmp"
else
  /usr/bin/isocast-ui --version | grep -F '(Rune)'
fi
if [[ $1 == archlinux ]]; then
  pacman -S --needed --noconfirm python ffmpeg
else
  dnf --disablerepo='*cisco*' install -y python3 ffmpeg-free
fi
python3 scripts/linux-distro-smoke.py "$1"
if [[ $1 == fedora ]]; then
  dnf --enablerepo=fedora-cisco-openh264 swap -y noopenh264 openh264
  python3 scripts/linux-distro-smoke.py fedora-cisco
fi
