#!/bin/sh
# A complete function call is the final statement: a partial pipe never runs the kit.
hwtest() {
    set -eu
    umask 077
    base='@BASE@'
    case "$(uname -s)-$(uname -m)" in
        Darwin-arm64) archive='@macos-arm64@'; expected='@macos-arm64-sha@' ;;
        Linux-x86_64) archive='@linux-x86_64@'; expected='@linux-x86_64-sha@' ;;
        Linux-aarch64|Linux-arm64) archive='@linux-aarch64@'; expected='@linux-aarch64-sha@' ;;
        *) echo 'Supported: Apple Silicon, Linux x86_64 or aarch64.' >&2; exit 2 ;;
    esac
    kit=$(mktemp -d /tmp/isocast-hw.XXXXXXXX)
    preserve=no
    child=
    # Called indirectly through the exit trap.
    # shellcheck disable=SC2329
    cleanup() {
        trap '' INT HUP TERM QUIT
        if [ -n "$child" ]; then
            kill -TERM "$child" 2>/dev/null || :
            wait "$child" 2>/dev/null || :
        fi
        if [ "$preserve" = no ]; then
            rm -rf "$kit"
        else
            # Also discard volatile state if an interrupted child could
            # not complete its own deferred cleanup.
            for dir in "$kit"/run-*; do
                if [ -d "$dir" ]; then rm -rf "$dir"; fi
            done
        fi
    }
    trap 'cleanup' 0
    trap 'trap "" INT HUP TERM QUIT; exit 130' INT HUP TERM QUIT
    echo 'Downloading Isocast edge (@COMMIT@)...' >&2
    curl -q -fsSL --connect-timeout 45 --max-time 900 --speed-limit 1 --speed-time 45 \
        --retry 3 --retry-max-time 900 --retry-all-errors -o "$kit/kit.tgz" "$base/$archive" </dev/null &
    child=$!
    wait "$child"
    child=
    if command -v sha256sum >/dev/null 2>&1; then
        actual=$(sha256sum "$kit/kit.tgz")
    else
        actual=$(shasum -a 256 "$kit/kit.tgz")
    fi
    if [ "${actual%% *}" != "$expected" ]; then echo 'Isocast archive checksum mismatch.' >&2; exit 1; fi
    tar xzf "$kit/kit.tgz" -C "$kit"
    rm "$kit/kit.tgz"
    "$kit/hwprobe" "$kit" "$@" </dev/null &
    child=$!
    status=0
    wait "$child" || status=$?
    child=
    if [ "$status" -le 1 ]; then
        for arg in "$@"; do
            if [ "$arg" = --keep ]; then preserve=yes; fi
        done
    fi
    exit "$status"
}
hwtest "$@"
