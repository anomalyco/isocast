#!/bin/sh
# A complete function call is the final statement: a partial pipe never runs the kit.
hwtest() {
    set -eu
    umask 077
    base='@BASE@'
    case "$(uname -s)-$(uname -m)" in
        Darwin-arm64)
            archive='@macos-arm64@'; expected='@macos-arm64-sha@'
            app_archive='@macos-arm64-app@'; app_expected='@macos-arm64-app-sha@' ;;
        Linux-x86_64)
            archive='@linux-x86_64@'; expected='@linux-x86_64-sha@'
            app_archive='@linux-x86_64-app@'; app_expected='@linux-x86_64-app-sha@' ;;
        Linux-aarch64|Linux-arm64)
            archive='@linux-aarch64@'; expected='@linux-aarch64-sha@'
            app_archive='@linux-aarch64-app@'; app_expected='@linux-aarch64-app-sha@' ;;
        *) echo 'Supported: Apple Silicon, Linux x86_64 or aarch64.' >&2; exit 2 ;;
    esac
    handson=no
    for arg in "$@"; do
        if [ "$arg" = --hands-on ]; then handson=yes; fi
    done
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
    fetch_tgz() {
        url=$1; dest=$2; want=$3; target=$4
        curl -q -fsSL --connect-timeout 45 --max-time 900 --speed-limit 1 --speed-time 45 \
            --retry 3 --retry-max-time 900 -o "$dest" "$url" </dev/null &
        child=$!
        wait "$child"
        child=
        if command -v sha256sum >/dev/null 2>&1; then
            actual=$(sha256sum "$dest")
        else
            actual=$(shasum -a 256 "$dest")
        fi
        if [ "${actual%% *}" != "$want" ]; then echo 'Isocast archive checksum mismatch.' >&2; exit 1; fi
        tar xzf "$dest" -C "$target"
        rm "$dest"
    }
    trap 'cleanup' 0
    trap 'trap "" INT HUP TERM QUIT; exit 130' INT HUP TERM QUIT
    echo 'Downloading Isocast edge (@COMMIT@)...' >&2
    fetch_tgz "$base/$archive" "$kit/kit.tgz" "$expected" "$kit"
    if [ "$handson" = yes ]; then
        echo 'Downloading Isocast desktop app (@COMMIT@)...' >&2
        mkdir "$kit/app"
        fetch_tgz "$base/$app_archive" "$kit/app.tgz" "$app_expected" "$kit/app"
        # Let the Linux daemon's sibling --x11-pick call use the real desktop app.
        if [ -x "$kit/app/isocast-ui" ]; then
            ln -sf "$kit/app/isocast-ui" "$kit/isocast-ui"
        fi
    fi
    "$kit/hwprobe" "$kit" "$@" </dev/null &
    child=$!
    status=0
    wait "$child" || status=$?
    child=
    if [ "$status" -le 1 ] && [ "$handson" = no ]; then
        for arg in "$@"; do
            if [ "$arg" = --keep ]; then preserve=yes; fi
        done
    fi
    exit "$status"
}
hwtest "$@"
