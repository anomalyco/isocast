#!/bin/sh
# Check an installed isocast .deb (CI, on a clean machine): the engine
# starts without OpenH264 and doctor says how to get it, the per-user
# command installs it, a 5 s recording of test sources completes through
# the CLI, and purging the package leaves the user's data alone.
#
#   packaging/deb/test-installed.sh SETUP_TOML DEB
#
# Both packages ship the browser helper. Ubuntu's AppArmor profile is
# a conffile, AppArmor (where it runs) has it loaded after install and
# after reinstalling the .deb over itself (the upgrade path of the
# maintainer scripts), and it is unloaded and gone after purge.
set -eu
setup=${1:?usage: packaging/deb/test-installed.sh SETUP_TOML DEB}
deb=${2:?usage: packaging/deb/test-installed.sh SETUP_TOML DEB}
sudo=$(command -v sudo || true)
step() { printf '\n== %s\n' "$*"; }
# AppArmor can load profiles here (not in a container without it).
apparmor() {
  [ "$(cat /sys/module/apparmor/parameters/enabled 2>/dev/null)" = Y ] &&
    command -v apparmor_parser >/dev/null 2>&1 &&
    $sudo test -r /sys/kernel/security/apparmor/profiles
}
loaded() { $sudo cat /sys/kernel/security/apparmor/profiles | grep -q '^isocast-browser '; }
profile=
case $(dpkg-query -W -f='${Version}' isocast) in
*~ubuntu*) profile=1 ;;
*~debian12) test ! -e /etc/apparmor.d/isocast-browser ;;
esac

step "installed files"
dpkg -L isocast | grep -E '^/usr/(bin|share/(applications|icons|doc))/' | grep -v '/$' | sort
for exe in isocast-media isocast-vst2 isocast-vst3 isocast isocastd isocast-ui isocast-openh264-install; do
  command -v "$exe" >/dev/null || { echo "missing $exe on PATH" >&2; exit 1; }
done
vst2_mode=$(stat -c '%a' /usr/bin/isocast-vst2)
if [ -L /usr/bin/isocast-vst2 ] || [ $(( 0$vst2_mode & 06022 )) -ne 0 ]; then
  echo "untrusted /usr/bin/isocast-vst2 mode 0$vst2_mode" >&2
  exit 1
fi
if [ -e /usr/bin/isocast-mcp ]; then
  test -x /usr/bin/isocast-run || { echo "isocast-mcp installed without executable isocast-run" >&2; exit 1; }
  test -x /usr/bin/isocast-projector || { echo "isocast-mcp installed without executable isocast-projector" >&2; exit 1; }
fi
# Only the per-user command's name may mention it (Cisco's licence is
# CISCO_H264_LICENSE.txt).
if dpkg -L isocast | grep -i openh264 | grep -v -x /usr/bin/isocast-openh264-install; then
  echo "the package contains OpenH264" >&2
  exit 1
fi

step "browser helper and private display"
test -x /usr/bin/isocast-browser
dpkg -L isocast | grep -Fx /usr/bin/isocast-browser
command -v gtk4-broadwayd
gtk4-broadwayd --help | grep -F -- --unixsocket
# Resolve even lazy symbols against the distribution's installed libraries.
sandbox=$(LD_BIND_NOW=1 /usr/bin/isocast-browser --sandbox-status)
echo "$sandbox"
if [ -n "$profile" ]; then
  step "browser helper's AppArmor profile"
  test -f /etc/apparmor.d/isocast-browser
  dpkg-query -W -f='${Conffiles}' isocast | grep -q /etc/apparmor.d/isocast-browser ||
    { echo "the profile isn't a conffile" >&2; exit 1; }
  if apparmor; then
    loaded || { echo "AppArmor hasn't loaded isocast-browser" >&2; exit 1; }
    test "$sandbox" = "sandbox on"
    echo "AppArmor: isocast-browser loaded"
  else
    echo "AppArmor isn't running here: the profile is installed, not loaded"
  fi
fi

step "upgrade path: the package installed over itself"
$sudo dpkg -i "$deb" >/dev/null
dpkg-query -W -f='${Status}\n' isocast
if [ -n "$profile" ] && apparmor; then
  loaded || { echo "AppArmor lost isocast-browser on reinstall" >&2; exit 1; }
  echo "AppArmor: isocast-browser still loaded"
fi

if [ "${ISOCAST_RELEASE_PAYLOAD:-}" = blood ]; then
  step "Blood desktop and runtime libraries"
  scripts/package-linux.sh --verify-blood /usr/bin
  python3 -c 'import ctypes; ctypes.CDLL("libvo-aacenc.so.0").voGetAACEncAPI'
  test -x /usr/bin/isocastd-blood
  test -s /usr/share/isocast/fonts/MonaSans-Regular.ttf
  # Separate from the regular engine and the later first-run check.
  # shellcheck disable=SC2030,SC2031
  (
    work=$(mktemp -d)
    export ISOCAST_SOCKET="$work/engine.sock" ISOCAST_SETUP="$work/setup.toml" ISOCAST_CALIBRATION=off
    trap 'isocast engine shutdown >/dev/null 2>&1 || true; rm -rf "$work"' EXIT
    # Blood does not implement the Rune accessibility tree or codec doctor.
    # Exercise the actual missing-codec refusal before installing Cisco's file.
    export ISOCAST_VIDEO_ENCODER=openh264 BLOOD_OPENH264_PATH=/nonexistent
    isocast apply --revision 0 "$setup"
    if isocast start --json >"$work/start" 2>&1; then
      isocast stop --wait
      echo 'recording started without an encoder' >&2
      exit 1
    fi
    grep -i openh264 "$work/start"
    isocast-ui --snapshot "$work/screens"
    test -s "$work/screens/studio-1280x800.png"
    test -s "$work/screens/settings-output-1440x900.png"
  )
  isocast-openh264-install
  # shellcheck disable=SC2031 # The encoder must also be set for the new engine.
  export ISOCAST_VIDEO_ENCODER=openh264
else
step "doctor without OpenH264"
rm -f "$HOME"/.local/lib/isocast/libopenh264-*.so
doctor=$(isocast doctor 2>&1 || true)
printf '%s\n' "$doctor"
printf '%s\n' "$doctor" | grep -q 'codec: OpenH264' || { echo "doctor didn't report the missing OpenH264" >&2; exit 1; }
printf '%s\n' "$doctor" | grep -q 'isocast-openh264-install' || { echo "doctor didn't name isocast-openh264-install" >&2; exit 1; }

step "first run and per-user OpenH264 installation"
# Offscreen runs refuse the regular engine. Start with a blank setup:
# only an installed .deb puts the approved installer beside /usr/bin/isocastd.
(
  work=$(mktemp -d)
  # shellcheck disable=SC2031 # This is the independent Rune branch.
  export ISOCAST_SOCKET="$work/engine.sock" ISOCAST_SETUP="$work/setup.toml" ISOCAST_CALIBRATION=off
  trap 'isocast engine shutdown >/dev/null 2>&1 || true; rm -rf "$work"' EXIT
  isocast-ui --tree "$work/before.json" --size 1280x800 --scale 1 --wait-ms 3000
  grep -F 'Welcome to Isocast' "$work/before.json"
  grep -F 'OpenH264 Video Codec provided by Cisco Systems, Inc.' "$work/before.json"
  grep -F 'Download OpenH264' "$work/before.json"

  isocast-openh264-install
  isocast-ui --tree "$work/after.json" --size 1280x800 --scale 1 --wait-ms 3000
  grep -F 'Welcome to Isocast' "$work/after.json"
  if grep -Fq 'Download OpenH264' "$work/after.json"; then
    echo "the wizard still offers a codec that is already installed" >&2
    exit 1
  fi

  step "app snapshot (offscreen, no display server)"
  isocast apply --revision 0 "$setup" >/dev/null
  isocast-ui --snapshot "$work/ui.png" --size 640x400 --scale 1
  python3 - "$work/ui.png" <<'PY'
import struct, sys
data = open(sys.argv[1], "rb").read()
assert data[:8] == b"\x89PNG\r\n\x1a\n", "not a PNG"
width, height = struct.unpack(">II", data[16:24])
print(f"snapshot: {width}x{height}, {len(data)} bytes")
assert (width, height) == (640, 400), (width, height)
PY
)
doctor=$(isocast doctor 2>&1 || true)
printf '%s\n' "$doctor" | grep -F "Cisco's OpenH264 2.6.0 (" || { echo "doctor didn't select the installed Cisco binary" >&2; exit 1; }
fi

step "apply the test setup"
isocast apply --revision 0 "$setup"

step "record 5 s of test sources"
isocast start --seconds 5 --json >/tmp/isocast-start.json
# The take's session manifest sits beside its files.
manifest=$(python3 -c '
import glob, json, os
files = json.load(open("/tmp/isocast-start.json"))["files"]
folder = os.path.dirname(files[0])
print(max(glob.glob(os.path.join(folder, "*.session.json")) or [os.path.join(folder, "missing.session.json")], key=os.path.getmtime))')
for _ in $(seq 60); do
  status=$(python3 -c 'import json,sys; print(json.load(open(sys.argv[1])).get("status",""))' "$manifest" 2>/dev/null || true)
  [ "$status" = complete ] && break
  sleep 1
done
python3 - "$manifest" <<'PY'
import json, os, sys
m = json.load(open(sys.argv[1]))
files = [(f["source"], f["frames"], f["dropped_frames"], f["audio_dropouts"]) for f in m["files"]]
print("take:", m["status"], m["duration_seconds"], "s", files)
assert m["status"] == "complete", m["status"]
assert m["files"] and all(f["frames"] > 0 for f in m["files"]), files
for f in m["files"]:
    path = os.path.join(os.path.dirname(sys.argv[1]), f["path"]) if not os.path.isabs(f["path"]) else f["path"]
    assert os.path.getsize(path) > 0, path
PY
isocast engine shutdown >/dev/null 2>&1 || true

step "purge leaves user data"
$sudo apt-get purge -y isocast >/dev/null
if dpkg-query -W -f='${Status}' isocast 2>/dev/null | grep -q installed || [ -e /usr/bin/isocast ]; then
  echo "isocast still installed" >&2
  exit 1
fi
test -f "$manifest" || { echo "purge removed the recording" >&2; exit 1; }
test -d "${XDG_DATA_HOME:-$HOME/.local/share}/isocast" || { echo "purge removed the settings" >&2; exit 1; }
ls "$HOME"/.local/lib/isocast/libopenh264-*.so >/dev/null || { echo "purge removed the user's OpenH264" >&2; exit 1; }
test ! -e /usr/bin/isocast-browser || { echo "purge left isocast-browser" >&2; exit 1; }
test ! -e /usr/bin/isocast-vst3 || { echo "purge left isocast-vst3" >&2; exit 1; }
test ! -e /usr/bin/isocastd-blood || { echo "purge left the Blood launcher" >&2; exit 1; }
test ! -e /usr/bin/isocast-mcp || { echo "purge left isocast-mcp" >&2; exit 1; }
test ! -e /usr/bin/isocast-run || { echo "purge left isocast-run" >&2; exit 1; }
test ! -e /usr/bin/isocast-projector || { echo "purge left isocast-projector" >&2; exit 1; }
if [ -n "$profile" ]; then
  test ! -e /etc/apparmor.d/isocast-browser || { echo "purge left /etc/apparmor.d/isocast-browser" >&2; exit 1; }
  if apparmor && loaded; then
    echo "purge left isocast-browser loaded in AppArmor" >&2
    exit 1
  fi
  echo "purged: the AppArmor profile is unloaded and gone"
fi
echo "purged: the program is gone; recordings, settings and the user's OpenH264 remain"
