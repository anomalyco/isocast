#!/bin/bash
# Type-check and lint the Windows code from a Mac, for scripts/gate.sh: clippy
# for x86_64-pc-windows-msvc over every crate that ships there, tests included.
#
# It never links, so the C and C++ that build scripts compile (ring,
# opus, NVENC) isn't needed, and a Mac has no MSVC headers for it: a stand-in
# compiler writes empty objects. So this finds Rust errors only; the C++ is
# compiled, and everything is run, by the Windows workflow.
set -euo pipefail
# Its own target: the stand-in's empty libraries must never meet a real build.
# Resolve to an absolute path (relative CC_*/CMAKE_* break inside crate dirs)
# and keep wrapper paths stable so cargo:rerun-if-env-changed does not rerun
# build scripts on every invocation.
if [ -n "${CARGO_TARGET_DIR:-}" ]; then
    mkdir -p "$CARGO_TARGET_DIR/windows-typecheck"
    target_dir="$(cd "$CARGO_TARGET_DIR/windows-typecheck" && pwd -P)"
else
    target_dir=""
fi
cd "$(dirname "$0")/../.."
if [ -z "$target_dir" ]; then
    mkdir -p target/windows-typecheck
    target_dir="$(cd target/windows-typecheck && pwd -P)"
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
write_tool "$tools/cmake" <<'EOF'
#!/bin/sh
exit 0
EOF

target=x86_64_pc_windows_msvc
export "CC_$target=$tools/cc" "CXX_$target=$tools/cc" "AR_$target=$tools/cc" "CMAKE_$target=$tools/cmake"
export CMAKE_GENERATOR=Ninja CMAKE="$tools/cmake"
installed="$(rustup target list --installed 2>/dev/null || true)"
if ! grep -qx x86_64-pc-windows-msvc <<<"$installed"; then
    rustup target add x86_64-pc-windows-msvc >/dev/null 2>&1 || true
fi
cargo clippy --locked --all-targets --target x86_64-pc-windows-msvc -p isocast-engine -p isocast-platform-stub \
    -p isocast-platform-windows -p isocast-vcam-wire -p isocast-vcam-dshow -p isocast-ipc -p isocast-discovery \
    -p isocast-client -p isocast-daemon -p isocast-cli -p isocast-platform-contracts -p isocast-browser \
    -p isocast-browser-protocol -p isocast-browser-host -p isocast-protocol -p isocast-diagnostics \
    -p isocast-obsws -p isocast-mux -p isocast-rune -p isocast-vst3 -p isocast-vst3-protocol \
    -p isocast-chat -p isocast-remote -p isocast-surfaces -p isocast-platform-credentials -- -D warnings
