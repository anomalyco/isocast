#!/bin/bash
# Type-check and lint the Linux app and non-PipeWire crates from a Mac, for
# scripts/gate.sh: clippy for x86_64-unknown-linux-gnu, tests included.
#
# It never links, so no GTK is needed: a stand-in pkg-config says every library
# is there, and a stand-in compiler writes empty objects. So this finds Rust
# errors only. isocast-platform-linux needs PipeWire/xaac headers (bindgen) and
# is checked, and everything is run, by the Windows and Linux workflow.
set -euo pipefail
# Its own target: the stand-in's empty libraries must never meet a real build.
# Resolve to an absolute path (relative CC_*/CMAKE_*/PKG_CONFIG break inside
# crate dirs) and keep wrapper paths stable so cargo:rerun-if-env-changed does
# not rerun build scripts on every invocation.
if [ -n "${CARGO_TARGET_DIR:-}" ]; then
    mkdir -p "$CARGO_TARGET_DIR/linux-typecheck"
    target_dir="$(cd "$CARGO_TARGET_DIR/linux-typecheck" && pwd -P)"
else
    target_dir=""
fi
cd "$(dirname "$0")/../.."
if [ -z "$target_dir" ]; then
    mkdir -p target/linux-typecheck
    target_dir="$(cd target/linux-typecheck && pwd -P)"
fi
export CARGO_TARGET_DIR="$target_dir" CARGO_PROFILE_DEV_DEBUG=0

tools="$CARGO_TARGET_DIR/tools"
mkdir -p "$tools"
write_tool() {
    local dest="$1" tmp
    tmp="$dest.tmp.$$"
    cat >"$tmp"
    chmod +x "$tmp"
    if [ -f "$dest" ] && [ -x "$dest" ] && cmp -s "$tmp" "$dest"; then
        rm -f "$tmp"
    else
        mv -f "$tmp" "$dest"
    fi
}
write_tool "$tools/cc" <scripts/stand-in-cc.py
write_tool "$tools/pkg-config" <<'EOF'
#!/bin/sh
case "$*" in *--version*) echo 2.0 ;; *--modversion*) echo 99.0.0 ;; esac
EOF
write_tool "$tools/cmake" <<'EOF'
#!/bin/sh
exit 0
EOF

target=x86_64_unknown_linux_gnu
export "CC_$target=$tools/cc" "CXX_$target=$tools/cc" "AR_$target=$tools/cc" "CMAKE_$target=$tools/cmake"
export CMAKE_GENERATOR=Ninja CMAKE="$tools/cmake"
export PKG_CONFIG="$tools/pkg-config" PKG_CONFIG_ALLOW_CROSS=1
installed="$(rustup target list --installed 2>/dev/null || true)"
if ! grep -qx x86_64-unknown-linux-gnu <<<"$installed"; then
    rustup target add x86_64-unknown-linux-gnu >/dev/null 2>&1 || true
fi
cargo clippy --locked --all-targets --target x86_64-unknown-linux-gnu \
    -p isocast-rune -p isocast-chat -p isocast-remote -p isocast-surfaces -p isocast-ipc \
    -p isocast-platform-credentials -p isocast-browser-protocol -p isocast-browser-host \
    -p isocast-mux -p isocast-openh264 -p isocast-vst3 -p isocast-vst3-protocol -- -D warnings
