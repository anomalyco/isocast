#!/bin/sh
# Checks that the app's window keeps up with its display while a preview
# runs (docs/motion-testing.md):
#
#   scripts/motion.sh --live [--bin DIR] [--out DIR]
#
# Run it on a test Mac before a release is tagged (docs/releasing.md). DIR
# holds isocast, isocastd and isocast-rune (default target/release).
set -eu

here="$(cd "$(dirname "$0")" && pwd)"
repo="$(cd "$here/.." && pwd)"
live=0
bin="${CARGO_TARGET_DIR:-$repo/target}/release"
out=""
while [ $# -gt 0 ]; do
    case "$1" in
    --live) live=1 ;;
    --out) out="$2"; shift ;;
    --bin) bin="$2"; shift ;;
    -h | --help) sed -n '2,8p' "$0"; exit 0 ;;
    *) echo "motion.sh: unknown option $1 (see --help)" >&2; exit 1 ;;
    esac
    shift
done
[ "$live" = 1 ] || { echo "motion.sh: --live is the only check (see --help)" >&2; exit 1; }

py=python3
for p in /opt/homebrew/bin/python3 /opt/homebrew/bin/python3.1[1-9]; do
    [ -x "$p" ] && py="$p" && break
done
set -- --bin "$bin"
[ -n "$out" ] && set -- "$@" --out "$out"
exec "$py" "$here/motion/live.py" "$@"
