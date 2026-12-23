#!/bin/sh
# The checks before a merge, on our own build hosts (scripts/gate.py).
#
#   scripts/gate.sh              test this branch, merged with main
#   scripts/gate.sh --help       everything it runs, and its options
exec python3 "$(dirname "$0")/gate.py" "$@"
