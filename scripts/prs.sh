#!/bin/sh
# Whether main is green, and open pull requests: gate, review, hardware, age, session.
#   scripts/prs.sh [--json | --main]
# Details: scripts/pr_flow.py.
exec python3 "$(dirname "$0")/pr_flow.py" prs "$@"
