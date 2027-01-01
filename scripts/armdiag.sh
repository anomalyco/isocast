#!/bin/bash
# one-off: find why isocastd dies on Debian 12 aarch64
set -u
note() { python3 -c 'import sys; t=sys.stdin.read()[-3800:]; print("::error::"+t.replace("%","%25").replace("\n","%0A"))'; }
B=/opt/b; mkdir -p $B
cp target/release/isocast-ctl $B/isocast; cp target/release/isocastd-blood $B/isocastd
curl -fsSL https://ciscobinary.openh264.org/libopenh264-2.6.0-linux-arm64.8.so.bz2 | bunzip2 > $B/oh.so
export PATH=$B:$PATH BLOOD_OPENH264_PATH=$B/oh.so ISOCAST_VIDEO_ENCODER=openh264 ISOCAST_CALIBRATION=off ISOCAST_DAEMON=/nonexistent
mk() { # name audio filter iso
cat > /tmp/$1.toml <<T
version = 1
name = "t"
canvas = { width = 320, height = 180, fps = 30 }
[recording]
folder = "/tmp/w-$1/takes"
program = { encoder = {codec = "h264"}$2 }
$4
[[sources]]
id = "bars"
kind = "test_pattern"
width = 320
height = 180
fps = 30
$3
[[sources]]
id = "tone"
kind = "tone"
[[scenes]]
id = "main"
items = [{source = "bars", rect = {x = 0, y = 0, width = 320, height = 180}}]
T
}
mk plain "" "" ""
mk audio ', audio = ["tone"]' "" ""
mk filt "" 'filters = [{ kind = "color_correction", color_multiply = "#ff00ff" }]' ""
mk iso "" "" 'iso = { enabled = true, sources = ["bars"] }'
cp packaging/linux/test-setup.toml /tmp/full.toml
envfor() { W=/tmp/w-$1; rm -rf $W; mkdir -m 700 $W; export ISOCAST_SOCKET=$W/s.sock ISOCAST_SETUP=$W/setup.toml ISOCAST_LOG_DIR=$W/logs XDG_RUNTIME_DIR=$W HOME=$W; }
drive() { for i in $(seq 100); do [ -S $ISOCAST_SOCKET ] && break; sleep 0.1; done
  timeout 30 isocast apply --revision 0 /tmp/$1.toml >/dev/null 2>$W/cli || echo "apply rc=$?" >>$W/cli
  timeout 40 isocast start --seconds 2 --json >/dev/null 2>>$W/cli; echo "start rc=$?" >>$W/cli
  sleep 4; timeout 10 isocast engine shutdown >/dev/null 2>&1; }
: > /tmp/sum
for c in full plain audio filt iso; do
  envfor $c
  ( isocastd >$W/out 2>&1; echo "exit=$?" >>$W/out ) &
  drive $c; sleep 1
  { echo "## $c"; cat $W/cli; tail -15 $W/out; find $W -type f -path '*log*' | head -3 | while read f; do tail -8 "$f"; done; } | cut -c1-300 >> /tmp/sum
  pkill -f "^isocastd$" || true
done
note < /tmp/sum
envfor full
gdb -batch -ex 'set pagination off' -ex 'handle SIGPIPE nostop noprint pass' -ex 'handle SIGUSR1 nostop noprint pass' -ex 'handle SIGUSR2 nostop noprint pass' -ex run -ex 'info registers pc lr' -ex 'x/4i $pc' -ex 'bt 30' -ex 'info sharedlibrary' --args $B/isocastd > $W/gdb 2>&1 &
G=$!
drive full; sleep 5; kill $G 2>/dev/null
grep -v 'New Thread\|exited\]' $W/gdb | cut -c1-220 > $W/g2
grep -n -A45 'received signal\|Program terminated' $W/g2 | head -60 | note
tail -40 $W/g2 | note
exit 1