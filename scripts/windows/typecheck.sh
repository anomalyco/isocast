#!/bin/bash
# Type-check and lint the Windows code from a Mac, for scripts/gate.sh: clippy
# for x86_64-pc-windows-msvc over every crate that ships there, tests included.
#
# It never links, so the C and C++ that build scripts compile (ring,
# opus, NVENC) isn't needed, and a Mac has no MSVC headers for it: a stand-in
# compiler writes empty objects. So this finds Rust errors only; the C++ is
# compiled, and everything is run, by the Windows workflow.
set -euo pipefail
cd "$(dirname "$0")/../.."
tools="$(mktemp -d "/tmp/isocast-typecheck.XXXXXX")"
trap 'rm -rf "${tools:?}"' EXIT
cat >"$tools/cc" <<'PY'
#!/usr/bin/env python3
import os, sys
args = sys.argv[1:]
if "-E" in args or "/E" in args:  # cc-rs asks which compiler this is
    print("clang")
    sys.exit(0)
for i, arg in enumerate(args):
    path = next((arg[len(p):] for p in ("-Fo", "/Fo", "-out:", "/out:", "-OUT:", "/OUT:") if arg.startswith(p)), None)
    if arg == "-o":
        path = args[i + 1]
    if path:
        os.makedirs(os.path.dirname(path) or ".", exist_ok=True)
        open(path, "wb").close()
PY
printf '#!/bin/sh\nexit 0\n' >"$tools/cmake"
chmod +x "$tools/cc" "$tools/cmake"
target=x86_64_pc_windows_msvc
export "CC_$target=$tools/cc" "CXX_$target=$tools/cc" "AR_$target=$tools/cc" "CMAKE_$target=$tools/cmake"
export CMAKE_GENERATOR=Ninja CMAKE="$tools/cmake"
# Its own target: the stand-in's empty libraries must never meet a real build.
export CARGO_TARGET_DIR="${CARGO_TARGET_DIR:-target}/windows-typecheck" CARGO_PROFILE_DEV_DEBUG=0
rustup target add x86_64-pc-windows-msvc >/dev/null 2>&1 || true
cargo clippy --locked --all-targets --target x86_64-pc-windows-msvc -p isocast-engine -p isocast-platform-stub \
    -p isocast-platform-windows -p isocast-vcam-wire -p isocast-vcam-dshow -p isocast-ipc -p isocast-discovery \
    -p isocast-client -p isocast-daemon -p isocast-cli -p isocast-platform-contracts -p isocast-browser \
    -p isocast-browser-protocol -p isocast-browser-host -p isocast-protocol -p isocast-diagnostics \
    -p isocast-obsws -p isocast-mux -p isocast-rune -- -D warnings
