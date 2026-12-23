#!/bin/bash
# Check the committed lane on GitHub's Windows and Linux runners before it
# merges: scripts/ci.sh --windows, on ci/windows/<lane>.
#
#   scripts/windows-ci.sh --dry-run   # export HEAD and scan, no GitHub writes
#   scripts/windows-ci.sh             # snapshot, push only ci/windows/<lane>, wait
#
# Also passes on --merge-main, --no-wait and --allow-workflow-changes (see
# ci.sh). Evidence goes under $ISOCAST_CI_DIR/windows/<lane>.
set -euo pipefail
for arg in "$@"; do
    case "$arg" in
        --dry-run|--merge-main|--no-wait|--allow-workflow-changes) ;;
        -h|--help) sed -n 2,9p "$0"; exit 0 ;;
        *) echo "windows-ci: valid options are --dry-run, --merge-main, --no-wait, --allow-workflow-changes" >&2; exit 2 ;;
    esac
done
exec "$(dirname "$0")/ci.sh" --windows "$@"
