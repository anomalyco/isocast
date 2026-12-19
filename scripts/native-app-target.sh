#!/bin/sh
# Sourced by native builders and packagers. Only the Cargo input varies;
# installed launchers, shortcuts and updates always use isocast-ui.
app_target=${ISOCAST_APP_TARGET:-isocast-ui}
case "$app_target" in
isocast-ui|isocast-rune) ;;
*) echo "ISOCAST_APP_TARGET: choose isocast-ui or isocast-rune" >&2; exit 2 ;;
esac
