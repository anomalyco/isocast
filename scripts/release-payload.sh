#!/bin/sh
# Release switch. Change this line to payload=blood in the commit being
# packaged. Read it after checkout, including on signing and install jobs.
# CI: sh scripts/release-payload.sh >> "$GITHUB_ENV"
# Local: sh scripts/release-payload.sh command [args ...]
set -eu
payload=blood
case "$payload" in
  rust) ;;
  blood)
    export ISOCAST_APP_TARGET=isocast-ui-blood ISOCAST_ENGINE_TARGET=isocastd-blood
    export ISOCAST_CLI_TARGET=isocast-ctl ISOCAST_BLOOD_BUNDLE=1
    ;;
  *) echo "Unknown release payload: $payload (expected rust or blood)" >&2; exit 1 ;;
esac
export ISOCAST_RELEASE_PAYLOAD=$payload
if [ "$#" -gt 0 ]; then exec "$@"; fi
echo "ISOCAST_RELEASE_PAYLOAD=$payload"
if [ "$payload" = blood ]; then
  printf '%s\n' "ISOCAST_APP_TARGET=$ISOCAST_APP_TARGET" "ISOCAST_ENGINE_TARGET=$ISOCAST_ENGINE_TARGET" \
    "ISOCAST_CLI_TARGET=$ISOCAST_CLI_TARGET" "ISOCAST_BLOOD_BUNDLE=$ISOCAST_BLOOD_BUNDLE"
fi
