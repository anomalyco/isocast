#!/usr/bin/env bash
# Build, lint, and test the sandboxed `isocast-run` helper binary (macOS/Linux).
#
# Usage:
#   ./build.sh              # build (default)
#   ./build.sh lint         # check + dead-code lint
#   ./build.sh test         # native tests (with scrub/nocache)
#   ./build.sh build        # release build + strip + ad-hoc codesign (macOS) + no-fmod check
#   ./build.sh all          # lint + test + build
set -euo pipefail

ROOT="$(cd "$(dirname "$0")" && pwd -P)"
MODE="${1:-build}"
OUT="${OUT_DIR:-$ROOT/out}"
BLOOD="${BLOOD:-blood}"
OPT="${BLOOD_OPT:-z}"
LTO="${BLOOD_LTO:-thin}"
OS="$(uname -s)"
if [ "$OS" = "Darwin" ]; then
  export MACOSX_DEPLOYMENT_TARGET="${MACOSX_DEPLOYMENT_TARGET:-14.4}"
elif [ "$OS" = "Linux" ] && [ "$(uname -m)" = "x86_64" ] && [ -z "${BLOOD_CPU+x}" ]; then
  export BLOOD_CPU=generic
fi

"$ROOT/fetch-pkgs.sh"

cd "$ROOT"
"$BLOOD" --all-errors load .

do_lint() {
  "$BLOOD" --all-errors check isocast_run
  "$BLOOD" lint --dead --entry isocast_run.main isocast_run
}

do_test() {
  BLOOD_RT_SCRUB=1 BLOOD_RT_NOCACHE=1 "$BLOOD" test --engine native isocast_run
}

do_build() {
  mkdir -p "$OUT"
  local bin
  bin="$(cd "$OUT" && pwd)/isocast-run"
  "$BLOOD" build --release --opt "$OPT" --lto "$LTO" isocast_run.main -o "$bin"
  if [ "$OS" = "Darwin" ]; then
    strip "$bin"
    codesign --force --sign - --options runtime "$bin"
    codesign --verify --strict "$bin"
  else
    strip --strip-unneeded "$bin" || strip "$bin"
  fi
  if command -v nm >/dev/null 2>&1; then
    if nm -u "$bin" 2>/dev/null | grep -qE '(^|[[:space:]_])fmod($|@)'; then
      echo "error: isocast-run unexpectedly imports fmod" >&2
      exit 1
    fi
  fi
  echo "isocast-run: $(wc -c < "$bin" | tr -d ' ') bytes"
}

case "$MODE" in
  lint)  do_lint ;;
  test)  do_test ;;
  build) do_build ;;
  all)   do_lint; do_test; do_build ;;
  *)     echo "usage: $0 [lint|test|build|all]" >&2; exit 2 ;;
esac
