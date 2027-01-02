#!/bin/sh
# Checks the app in a real window on a test Mac (docs/motion-testing.md):
#
#   scripts/motion.sh --live [--bin DIR] [--out DIR] [--payload rust|blood] [--allow-untimed]
#                              does it keep up with its display while a preview
#                              runs? Before every release is tagged
#                              (docs/releasing.md). --payload defaults to
#                              ISOCAST_RELEASE_PAYLOAD or scripts/release-payload.sh.
#                              --allow-untimed uses draw/layer-handoff times when
#                              no frame reports present_ms.
#   scripts/motion.sh --drag [--bin DIR] [--out DIR]   does what is dragged
#                              end where it was let go, in the engine too?
#
# DIR holds isocast, isocastd and isocast-rune (rust, default target/release),
# or isocast-ctl/isocast, isocastd-blood/isocastd and isocast-ui-blood/isocast-ui (blood).
set -eu

here="$(cd "$(dirname "$0")" && pwd)"
repo="$(cd "$here/.." && pwd)"
check=""
bin="${CARGO_TARGET_DIR:-$repo/target}/release"
out=""
allow_untimed=0
payload=""
has_payload=0
while [ $# -gt 0 ]; do
    case "$1" in
    --live | --drag) check="${1#--}" ;;
    --out) out="$2"; shift ;;
    --bin) bin="$2"; shift ;;
    --payload)
        [ $# -ge 2 ] && [ -n "$2" ] || { echo "motion.sh: --payload requires rust or blood (see --help)" >&2; exit 1; }
        payload="$2"; has_payload=1; shift ;;
    --allow-untimed) allow_untimed=1 ;;
    -h | --help) sed -n '2,15p' "$0"; exit 0 ;;
    *) echo "motion.sh: unknown option $1 (see --help)" >&2; exit 1 ;;
    esac
    shift
done
[ -n "$check" ] || { echo "motion.sh: choose --live or --drag (see --help)" >&2; exit 1; }
if [ "$allow_untimed" = 1 ] && [ "$check" != "live" ]; then
    echo "motion.sh: --allow-untimed is only valid with --live (see --help)" >&2
    exit 1
fi
if [ "$has_payload" = 1 ] && [ "$check" != "live" ]; then
    echo "motion.sh: --payload is only valid with --live (see --help)" >&2
    exit 1
fi

py=python3
for p in /opt/homebrew/bin/python3 /opt/homebrew/bin/python3.1[1-9]; do
    [ -x "$p" ] && py="$p" && break
done
set -- --bin "$bin"
[ -n "$out" ] && set -- "$@" --out "$out"
[ "$has_payload" = 1 ] && set -- "$@" --payload "$payload"
[ "$allow_untimed" = 1 ] && set -- "$@" --allow-untimed
exec "$py" "$here/motion/$check.py" "$@"
