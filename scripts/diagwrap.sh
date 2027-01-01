#!/bin/sh
log=$(mktemp)
{ "$@" 2>&1; echo $? > "$log.rc"; } | tee "$log"
rc=$(cat "$log.rc")
if [ "$rc" != 0 ]; then
  { echo "rc=$rc: $*"; grep -E '^==>' "$log" | tail -2; grep -iE 'error|fail|missing|not found|abort|assert' "$log" | grep -v '^+ ' | tail -15 | cut -c1-250; echo ---; tail -30 "$log" | cut -c1-250; } | tail -c 3800 | sed 's/%/%25/g' | awk 'BEGIN{printf "::error::"} {printf "%s%%0A",$0} END{print ""}'
fi
exit "$rc"
