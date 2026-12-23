#!/bin/sh
# Checks the app in a real window on a test Mac (docs/motion-testing.md):
#
#   scripts/motion.sh --live [--bin DIR] [--out DIR]   does it keep up with
#                              its display while a preview runs? Before every
#                              release is tagged (docs/releasing.md).
#   scripts/motion.sh --drag [--bin DIR] [--out DIR]   does what is dragged
#                              end where it was let go, in the engine too?
#
# DIR holds isocast, isocastd and isocast-rune (default target/release).
set -eu

here="$(cd "$(dirname "$0")" && pwd)"
repo="$(cd "$here/.." && pwd)"
check=""
bin="${CARGO_TARGET_DIR:-$repo/target}/release"
out=""
while [ $# -gt 0 ]; do
    case "$1" in
    --live | --drag) check="${1#--}" ;;
    --out) out="$2"; shift ;;
    --bin) bin="$2"; shift ;;
    -h | --help) sed -n '2,11p' "$0"; exit 0 ;;
    *) echo "motion.sh: unknown option $1 (see --help)" >&2; exit 1 ;;
    esac
    shift
done
[ -n "$check" ] || { echo "motion.sh: choose --live or --drag (see --help)" >&2; exit 1; }

py=python3
for p in /opt/homebrew/bin/python3 /opt/homebrew/bin/python3.1[1-9]; do
    [ -x "$p" ] && py="$p" && break
done
set -- --bin "$bin"
[ -n "$out" ] && set -- "$@" --out "$out"
exec "$py" "$here/motion/$check.py" "$@"
