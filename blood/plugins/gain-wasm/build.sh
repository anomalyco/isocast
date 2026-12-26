#!/usr/bin/env bash
# Build gain-blood.wasm (wasm32-unknown-unknown --emit cdylib) with Blood v0.0.21.
# Requires a wasm32-capable clang and wasm-ld (auto-detected from PATH or rustup,
# or set BLOOD_WASM_LD). Optionally runs wasm-opt -Oz when available.
set -euo pipefail

ROOT="$(cd "$(dirname "$0")" && pwd)"
BLOOD="${BLOOD:-blood}"
OUT_DIR="${OUT_DIR:-$ROOT/out}"

if [ -z "${BLOOD_WASM_LD:-}" ]; then
  if command -v wasm-ld >/dev/null 2>&1; then
    export BLOOD_WASM_LD="$(command -v wasm-ld)"
  else
    for cand in "$HOME"/.rustup/toolchains/stable-*/lib/rustlib/*/bin/gcc-ld/wasm-ld \
                "$HOME"/.rustup/toolchains/stable-*/lib/rustlib/*/bin/gcc-ld/wasm-ld.exe \
                "$HOME"/.rustup/toolchains/*/lib/rustlib/*/bin/gcc-ld/wasm-ld \
                "$HOME"/.rustup/toolchains/*/lib/rustlib/*/bin/gcc-ld/wasm-ld.exe; do
      if [ -x "$cand" ]; then export BLOOD_WASM_LD="$cand"; break; fi
    done
  fi
fi

mkdir -p "$OUT_DIR"
cd "$ROOT"
"$BLOOD" --all-errors load .
"$BLOOD" build --release --opt z --target wasm32-unknown-unknown --emit cdylib \
  gain_wasm -o "$OUT_DIR/gain-blood.raw.wasm"

if command -v wasm-opt >/dev/null 2>&1; then
  wasm-opt -Oz --converge --enable-simd --enable-bulk-memory --enable-mutable-globals \
    --enable-sign-ext --enable-nontrapping-float-to-int \
    --strip-debug --strip-producers \
    "$OUT_DIR/gain-blood.raw.wasm" -o "$OUT_DIR/gain-blood.wasm"
else
  cp "$OUT_DIR/gain-blood.raw.wasm" "$OUT_DIR/gain-blood.wasm"
fi

for f in "$OUT_DIR/gain-blood.raw.wasm" "$OUT_DIR/gain-blood.wasm"; do
  echo "$(basename "$f"): raw=$(wc -c < "$f" | tr -d ' ')B gz=$(gzip -c -9 "$f" | wc -c | tr -d ' ')B"
done
