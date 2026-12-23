#!/bin/bash
# Type-check and lint the Linux app from a Mac, for scripts/gate.sh: clippy for
# x86_64-unknown-linux-gnu over isocast-rune, tests included.
#
# It never links, so no GTK is needed: a stand-in pkg-config says every library
# is there, and a stand-in compiler writes empty objects. So this finds Rust
# errors only. The engine's Linux code needs PipeWire's headers and is checked,
# and everything is run, by the Windows and Linux workflow.
set -euo pipefail
cd "$(dirname "$0")/../.."
tools="$(mktemp -d "/tmp/isocast-typecheck.XXXXXX")"
trap 'rm -rf "${tools:?}"' EXIT
cp scripts/stand-in-cc.py "$tools/cc"
printf '#!/bin/sh\ncase "$*" in *--version*) echo 2.0 ;; *--modversion*) echo 99.0.0 ;; esac\n' >"$tools/pkg-config"
printf '#!/bin/sh\nexit 0\n' >"$tools/cmake"
chmod +x "$tools/cc" "$tools/pkg-config" "$tools/cmake"
target=x86_64_unknown_linux_gnu
export "CC_$target=$tools/cc" "CXX_$target=$tools/cc" "AR_$target=$tools/cc" "CMAKE_$target=$tools/cmake"
export PKG_CONFIG="$tools/pkg-config" PKG_CONFIG_ALLOW_CROSS=1
# Its own target: the stand-in's empty libraries must never meet a real build.
export CARGO_TARGET_DIR="${CARGO_TARGET_DIR:-target}/linux-typecheck" CARGO_PROFILE_DEV_DEBUG=0
rustup target add x86_64-unknown-linux-gnu >/dev/null 2>&1 || true
cargo clippy --locked --all-targets --target x86_64-unknown-linux-gnu -p isocast-rune -- -D warnings
