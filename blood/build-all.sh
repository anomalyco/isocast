#!/usr/bin/env bash
# Build, check, and test the optional Blood v0.0.28 tracks under blood/.
# Load each root before using it: the wrapper shares one --db across tracks.
set -euo pipefail

BLOOD_DIR="$(cd "$(dirname "$0")" && pwd)"
BLOOD_SRC="${BLOOD_SRC:-}"
OUT_DIR=""
DO_TEST=0
DO_CHECK=0
WITH_VERIFY=0
ONLY_TRACKS=""
OS="$(uname -s)"
ARCH="$(uname -m)"
IS_WIN=0
EXE=""
case "$OS" in
  MINGW*|MSYS*|CYGWIN*) IS_WIN=1; EXE=".exe"; BLOOD="${BLOOD:-blood}" ;;
  *) BLOOD="${BLOOD:-$BLOOD_DIR/../scripts/b}" ;;
esac

VALID_NAMES="pkg isocastd isocast-ui isocast-browser isocast-browser-linux isocast-media isocast-vst2 isocast-vst3 isocast-run vaapi-smoke sdk chat-hud ctl flac log-relay mcp plugins deck gain-wasm projector take-qa verify"
DEFAULT_TRACKS="pkg isocastd isocast-ui isocast-browser isocast-browser-linux isocast-media isocast-vst2 isocast-vst3 isocast-run vaapi-smoke sdk chat-hud ctl flac log-relay mcp deck gain-wasm projector take-qa verify"

usage() {
  cat <<'EOF'
Usage: blood/build-all.sh [OPTIONS]

Build (and optionally check/test) the optional Blood v0.0.28 tracks in blood/.
Without --out, each track writes into its own gitignored out/ directory.

Options:
  --out DIR        Install stripped (and on macOS, ad-hoc-signed) artifacts
                   into DIR.
  --test           Run native unit/model tests for each selected track.
  --check          Run lint/dead-code checks, mcp/gen_openrpc.py --check, and
                   SHA-256 checks on already-staged upstream pkg/ directories.
  --only NAME      Run one track (repeatable). Valid names:
                   pkg, isocastd, isocast-ui, isocast-browser,
                   isocast-browser-linux, isocast-media, isocast-vst2,
                   isocast-vst3, isocast-run, vaapi-smoke, sdk, chat-hud, ctl,
                   flac, log-relay, mcp, plugins,
                   deck (plugins/deck), gain-wasm (plugins/gain-wasm),
                   projector, take-qa, verify.
  --with-verify    Fetch blood/verify/pkg/verify if not already staged.
                   Otherwise verify is skipped unless pkg/verify exists.
  --blood-src DIR  Local anomalyco/blood v0.0.28 checkout for offline staging
                   of flac/pkg, isocast-run/pkg/regex and verify/pkg/verify
                   (or set BLOOD_SRC; set PS_SRC for offline PsychoScript).
  -h, --help       Show this help and exit.

Environment:
  BLOOD                     Compiler or wrapper (default: scripts/b on Unix).
  BLOOD_BIN                 Pinned local compiler for scripts/b.
  BLOOD_CPU                 Target CPU (default: generic on x86_64).
  PYTHON                    Python 3.11+ interpreter for the MCP index check.
  BLOOD_SRC                 Same as --blood-src.
  BLOOD_OPT, BLOOD_LTO      Override per-track --opt / --lto defaults.
  BLOOD_LIB_LTO             Override libisoflac.a --lto (thin on macOS, off else).
  BLOOD_WASM_LD             Path to wasm-ld for gain-wasm (auto-detected if unset).
  MACOSX_DEPLOYMENT_TARGET  macOS minos (default and minimum: 14.4).
EOF
}

die() { echo "error: $*" >&2; exit 2; }

# Stamp the same product version into all local handoff participants.
# ISOCAST_BUILD_VERSION is the separate, monotonically increasing build number.
product_version() {
  local v
  v=$(sed -n '/^\[workspace.package\]/,/^\[/s/^version = "\([^"]*\)".*/\1/p' "$BLOOD_DIR/../Cargo.toml")
  [[ "$v" =~ ^[0-9]+\.[0-9]+\.[0-9]+$ ]] || die "workspace.package.version must be X.Y.Z"
  printf '%s' "$v"
}

add_track() {
  local t="$1"
  case " $ONLY_TRACKS " in
    *" $t "*) ;;
    *) ONLY_TRACKS="${ONLY_TRACKS:+$ONLY_TRACKS }$t" ;;
  esac
}

select_track() {
  case "$1" in
    pkg|isocastd|isocast-ui|isocast-browser|isocast-browser-linux|isocast-media|isocast-vst2|isocast-vst3|isocast-run|vaapi-smoke|sdk|chat-hud|ctl|flac|log-relay|mcp|projector|take-qa|verify) add_track "$1" ;;
    deck|plugins/deck) add_track deck ;;
    gain-wasm|plugins/gain-wasm) add_track gain-wasm ;;
    plugins) add_track deck; add_track gain-wasm ;;
    *) die "unknown --only track '$1' (valid: $VALID_NAMES)" ;;
  esac
}

while [ "$#" -gt 0 ]; do
  case "$1" in
    --out) [ "$#" -ge 2 ] && [ -n "$2" ] || die "--out requires a directory"; OUT_DIR="$2"; shift 2 ;;
    --out=*) [ -n "${1#*=}" ] || die "--out requires a directory"; OUT_DIR="${1#*=}"; shift ;;
    --only) [ "$#" -ge 2 ] && [ -n "$2" ] || die "--only requires a track name"; select_track "$2"; shift 2 ;;
    --only=*) [ -n "${1#*=}" ] || die "--only requires a track name"; select_track "${1#*=}"; shift ;;
    --blood-src) [ "$#" -ge 2 ] && [ -n "$2" ] || die "--blood-src requires a directory"; BLOOD_SRC="$2"; shift 2 ;;
    --blood-src=*) [ -n "${1#*=}" ] || die "--blood-src requires a directory"; BLOOD_SRC="${1#*=}"; shift ;;
    --test) DO_TEST=1; shift ;;
    --check) DO_CHECK=1; shift ;;
    --with-verify) WITH_VERIFY=1; shift ;;
    -h|--help) usage; exit 0 ;;
    *) die "unknown option '$1' (run with --help)" ;;
  esac
done

case "$BLOOD" in
  */*)
    [ -x "$BLOOD" ] || die "BLOOD is not executable: $BLOOD"
    BLOOD="$(cd "$(dirname "$BLOOD")" && pwd)/$(basename "$BLOOD")"
    ;;
  *)
    command -v "$BLOOD" >/dev/null 2>&1 || die "BLOOD not found on PATH: $BLOOD"
    ;;
esac
export BLOOD
# Resolve local overrides before the per-track builds change directory.
case "${BLOOD_BIN:-}" in
  /*) ;;
  */*) export BLOOD_BIN="$PWD/$BLOOD_BIN" ;;
esac

if [ -n "$BLOOD_SRC" ]; then
  [ -d "$BLOOD_SRC" ] || die "BLOOD_SRC is not a directory: $BLOOD_SRC"
  BLOOD_SRC="$(cd "$BLOOD_SRC" && pwd)"
  export BLOOD_SRC
fi

if [ "$OS" = Darwin ]; then
  # Blood silently falls back to 15.0 for invalid or older targets. Match
  # otool's spelling for a bare major or an optional zero patch component.
  MACOSX_DEPLOYMENT_TARGET=$(printf '%s\n' "${MACOSX_DEPLOYMENT_TARGET:-14.4}" | awk -F. '
    NR != 1 || !/^[0-9]+(\.[0-9]+)?(\.[0-9]+)?$/ || $1 < 14 || ($1 == 14 && $2 + 0 < 4) { exit 1 }
    { printf "%d.%d", $1, $2; if ($3 + 0 > 0) printf ".%d", $3 }
  ') || die "MACOSX_DEPLOYMENT_TARGET must be a macOS version >= 14.4"
  export MACOSX_DEPLOYMENT_TARGET
fi
if [ "$ARCH" = x86_64 ]; then export BLOOD_CPU="${BLOOD_CPU:-generic}"; fi

if [ -n "$OUT_DIR" ]; then
  mkdir -p "$OUT_DIR"
  OUT_DIR="$(cd "$OUT_DIR" && pwd)"
fi

SCRATCH="$(mktemp -d "${TMPDIR:-/tmp}/iso-blood-all.XXXXXX")"
cleanup() { rm -rf "${SCRATCH:?}"; }
trap cleanup EXIT

RAN=""
SKIPPED=""
INSTALLED=""
note_ran() { RAN="${RAN:+$RAN }$1"; }
note_skip() { echo "==> [$1] skipped: $2"; SKIPPED="${SKIPPED:+$SKIPPED, }$1 ($2)"; }

check_sums() {
  local dir="$1" sums="$2"
  if command -v sha256sum >/dev/null 2>&1; then
    (cd "$dir" && sha256sum -c "$sums" >/dev/null)
  else
    (cd "$dir" && shasum -a 256 -c "$sums" >/dev/null)
  fi
}

check_imports() {
  local imports
  imports="$(nm -u "$1")"
  case "$imports" in
    *___ulock_*) die "$(basename "$1"): imports private __ulock_* symbols" ;;
  esac
}

verify_darwin_bin() {
  local bin="$1" kind="$2" minos dylibs
  [ "$OS" = "Darwin" ] || return 0
  codesign --verify --strict "$bin"
  check_imports "$bin"
  minos="$(otool -l "$bin" | awk '/LC_BUILD_VERSION/{f=1} f&&/minos/{print $2; exit}')"
  if [ "$minos" != "$MACOSX_DEPLOYMENT_TARGET" ]; then
    echo "error: $(basename "$bin"): minos=${minos:-missing} != $MACOSX_DEPLOYMENT_TARGET" >&2
    exit 1
  fi
  dylibs="$(otool -L "$bin" | tail -n +2 | awk '{print $1}')"
  if [ "$kind" = "libsystem" ]; then
    if [ "$dylibs" != "/usr/lib/libSystem.B.dylib" ]; then
      echo "error: $(basename "$bin"): expected only libSystem.B.dylib, got: $dylibs" >&2
      exit 1
    fi
    case "$(nm -u "$bin")" in *___getdirentries64*) die "$(basename "$bin"): private directory import" ;; esac
  fi
  if [ "$kind" = "ctl" ]; then
    for lib in $dylibs; do
      case "$lib" in
        /usr/lib/libSystem.B.dylib|/System/Library/Frameworks/Security.framework/*|/System/Library/Frameworks/CoreFoundation.framework/*) ;;
        *) die "$(basename "$bin"): unexpected dependency $lib" ;;
      esac
    done
    case "$(nm -u "$bin")" in *___getdirentries64*) die "$(basename "$bin"): private directory import" ;; esac
  fi
  if [ "$kind" = "nometal" ] && printf '%s\n' "$dylibs" | grep -q 'Metal\.framework'; then
    echo "error: $(basename "$bin"): unexpectedly links Metal.framework" >&2
    exit 1
  fi
  if [ "$kind" = "headless" ]; then
    if printf '%s\n' "$dylibs" | grep -qE '(AppKit|WebKit)\.framework'; then
      echo "error: $(basename "$bin"): unexpectedly links AppKit or WebKit" >&2
      exit 1
    fi
    case "$(nm -u "$bin")" in
      *___getdirentries64*) die "$(basename "$bin"): imports private __getdirentries64" ;;
    esac
  fi
  if [ "$kind" = "gui" ]; then
    case "$(nm -u "$bin")" in
      *___getdirentries64*) die "$(basename "$bin"): imports private __getdirentries64" ;;
    esac
  fi
}

# Pick a C23 #embed-capable Clang (Clang 19+ / Apple Clang 17+) when BLOOD_CC
# points at an older Homebrew LLVM (e.g. llvm@18 on macos-15 for wasm32).
select_embed_cc() {
  local label="$1" embed_probe="$SCRATCH/embed-probe.bin" cand
  printf 'x' > "$embed_probe"
  if ! printf 'static const unsigned char b[] = {\n#embed "%s" suffix(,)\n0};\n' "$embed_probe" | "${BLOOD_CC:-clang}" -x objective-c -std=c23 -fsyntax-only - >/dev/null 2>&1; then
    for cand in /opt/homebrew/opt/llvm/bin/clang /opt/homebrew/opt/llvm@22/bin/clang /opt/homebrew/opt/llvm@21/bin/clang /opt/homebrew/opt/llvm@20/bin/clang /opt/homebrew/opt/llvm@19/bin/clang /usr/bin/clang /Applications/Xcode*.app/Contents/Developer/Toolchains/XcodeDefault.xctoolchain/usr/bin/clang; do
      if [ -x "$cand" ] && printf 'static const unsigned char b[] = {\n#embed "%s" suffix(,)\n0};\n' "$embed_probe" | "$cand" -x objective-c -std=c23 -fsyntax-only - >/dev/null 2>&1; then
        export BLOOD_CC="$cand"
        export BLOOD_LLVM_BIN="${cand%/*}"
        echo "$label: using $BLOOD_CC for C23 #embed"
        break
      fi
    done
  fi
}

# The pinned pkg/ui uses __has_include, ELF .deplibs and /usr/local.
# For release builds give only this track the exact SDK, replace its search
# paths and drop the development rpath. Never install headers on the host.
linux_release_gpu() {
  local digest sdk="$SCRATCH/wgpu" zip="$SCRATCH/wgpu.zip"
  case "$ARCH" in
    x86_64) digest=95a4d90c071005a98d03eab348beaa6b07e16eb00d1dcdb9f8348f75eb97ec5a ;;
    aarch64) digest=015fcdf1dbae82e614a783cc38017e5399ae0927a889fe9b69c9b664bc61b47a ;;
    *) die "wgpu-native: unsupported Linux architecture: $ARCH" ;;
  esac
  pkg-config --exists wayland-client xcb xcb-randr xkbcommon harfbuzz fontconfig freetype2 ||
    die "Linux desktop requires Wayland, XCB/RandR, xkbcommon, HarfBuzz, Fontconfig and FreeType headers"
  curl --proto '=https' -fsSL --retry 3 --max-time 300 -o "$zip" \
    "https://github.com/gfx-rs/wgpu-native/releases/download/v29.0.1.1/wgpu-linux-$ARCH-release.zip"
  echo "$digest  $zip" | sha256sum -c -
  unzip -q "$zip" include/webgpu/webgpu.h include/webgpu/wgpu.h lib/libwgpu_native.a -d "$sdk"
  export WGPU_SDK="$sdk" WGPU_CC="${BLOOD_CC:-clang}" BLOOD_DIRECT_LD=0
  # Blood accepts SDK headers under the selected compiler's prefix.
  mkdir "$sdk/bin"
  cat > "$sdk/bin/clang" <<'WRAPPER'
#!/usr/bin/env bash
set -eu
args=()
for arg in "$@"; do
  case "$arg" in
    -I/usr/local/include) arg="-I$WGPU_SDK/include" ;;
    -L/usr/local/lib) arg="-L$WGPU_SDK/lib"; args+=("-Wl,-Map,$WGPU_SDK/link.map") ;;
    -Wl,-rpath,/usr/local/lib) continue ;;
  esac
  args+=("$arg")
done
exec "$WGPU_CC" "${args[@]}"
WRAPPER
  chmod 755 "$sdk/bin/clang"
  export BLOOD_CC="$sdk/bin/clang"
}

# Remove platform-specific pkg/ leaves that cannot link on the current host.
prune_pkg_leaves() {
  local root="$1"
  if [ "$IS_WIN" -eq 1 ]; then
    rm -rf "$root/mediaio/posix" "$root/ipc/unix" "$root/reactor/posix"
  else
    rm -rf "$root/mediaio/win" "$root/ipc/winpipe" "$root/reactor/iocp" \
      "$root/frame/dxgi" "$root/compositor/d3d11" "$root/audiograph/wasapi" \
      "$root/codec/mf" "$root/codec/nvencwin" "$root/secrets/wincred" "$root/capture/dxgi" \
      "$root/capture/mf" "$root/capture/wgc" \
      "$root/display/dcomp" "$root/typeset/dwrite"
  fi
  if [ "$OS" != "Linux" ]; then
    if [ "$IS_WIN" -eq 1 ]; then
      rm -rf "$root/codec/nvenc/package.blood" "$root/codec/nvenc/live.blood" "$root/codec/nvenc/native"
    else
      rm -rf "$root/codec/nvenc"
    fi
    rm -rf "$root/frame/dmabuf" "$root/codec/vaapi" \
      "$root/compositor/vulkan" "$root/audiograph/pipewire" \
      "$root/capture/v4l2" "$root/capture/pipewire" \
      "$root/display/wayland" "$root/secrets/secretservice" "$root/typeset/pango"
  fi
  if [ "$OS" != "Darwin" ]; then
    rm -rf "$root/frame/iosurface" "$root/compositor/metal" \
      "$root/audiograph/coreaudio" "$root/codec/vt" \
      "$root/codec/audiotoolbox" "$root/capture/sck" \
      "$root/capture/avf" "$root/display/calayer" \
      "$root/typeset/coretext" "$root/secrets/keychain"
  fi
}

finalize_bin() {
  local bin="$1" kind="$2"
  if [ "$OS" = "Darwin" ]; then
    strip "$bin"
    codesign --force --sign - "$bin"
    verify_darwin_bin "$bin" "$kind"
  elif [ "$IS_WIN" -eq 0 ]; then
    strip --strip-unneeded "$bin" || true
  fi
}

install_file() {
  local src="$1" mode="$2" dst_dir="$3" name
  name="$(basename "$src")"
  mkdir -p "$dst_dir"
  if [ "$src" != "$dst_dir/$name" ]; then
    install -m "$mode" "$src" "$dst_dir/$name"
  fi
  if [ "$OS" = "Darwin" ] && [ "$mode" = "0755" ]; then
    codesign --verify --strict "$dst_dir/$name"
  fi
  if [ -n "$OUT_DIR" ] && [ "$dst_dir" = "$OUT_DIR" ]; then
    INSTALLED="${INSTALLED:+$INSTALLED }$name"
  fi
}

stage_dir() {
  local name="$1" fallback="$2"
  if [ -n "$OUT_DIR" ]; then
    mkdir -p "$SCRATCH/$name"
    printf '%s\n' "$SCRATCH/$name"
  else
    mkdir -p "$fallback"
    printf '%s\n' "$fallback"
  fi
}

run_fetch() {
  local script="$1"
  if [ -n "$BLOOD_SRC" ]; then
    "$script" --from "$BLOOD_SRC"
  else
    "$script"
  fi
}

run_mode_script() {
  local script="$1" stage="$2"
  if [ "$DO_CHECK" -eq 1 ] && [ "$DO_TEST" -eq 1 ]; then
    OUT_DIR="$stage" "$script" all
  else
    if [ "$DO_CHECK" -eq 1 ]; then OUT_DIR="$stage" "$script" lint; fi
    if [ "$DO_TEST" -eq 1 ]; then OUT_DIR="$stage" "$script" test; fi
    OUT_DIR="$stage" "$script" build
  fi
}

run_helper_script() {
  local script="$1" stage="$2"
  set --
  if [ "$DO_CHECK" -eq 1 ]; then set -- "$@" --check; fi
  if [ "$DO_TEST" -eq 1 ]; then set -- "$@" --test; fi
  BLOOD="$BLOOD" OUT_DIR="$stage" "$script" "$@"
}

run_simple_bin() {
  local name="$1" dir="$2" entry="$3" bin_name="$4" def_opt="$5" kind="$6"
  local opt="${BLOOD_OPT:-$def_opt}" lto="${BLOOD_LTO:-full}" dst built
  echo "==> [$name]"
  (
    cd "$dir"
    "$BLOOD" --all-errors load .
    if [ "$DO_CHECK" -eq 1 ]; then
      "$BLOOD" lint --dead --entry "$entry"
    fi
    if [ "$DO_TEST" -eq 1 ]; then
      BLOOD_RT_SCRUB=1 BLOOD_RT_NOCACHE=1 "$BLOOD" test --engine native .
    fi
    mkdir -p "$SCRATCH/$name"
    "$BLOOD" build --release --opt "$opt" --lto "$lto" "$entry" -o "$SCRATCH/$name/$bin_name"
  )
  built="$SCRATCH/$name/$bin_name"
  finalize_bin "$built" "$kind"
  dst="${OUT_DIR:-$dir/out}"
  install_file "$built" 0755 "$dst"
  echo "  built $dst/$bin_name ($(wc -c < "$dst/$bin_name" | tr -d ' ') bytes)"
  note_ran "$name"
}

run_track() {
  local track="$1" dir stage py ent_xml
  case "$track" in
    pkg)
      echo "==> [pkg]"
      stage="$SCRATCH/pkg-ws"
      rm -rf "$stage"
      cp -R "$BLOOD_DIR/pkg" "$stage"
      prune_pkg_leaves "$stage"
      (
        cd "$stage"
        if [ -n "$BLOOD_SRC" ] && [ -d "$BLOOD_SRC/.git" ]; then
          export BLOOD_PKG_OFFICIAL_REPO="$BLOOD_SRC"
          export BLOOD_PKG_ALLOW_LOCAL=1
        fi
        if [ -f package.lock ]; then
          "$BLOOD" pkg fetch
        fi
        # reactor.posix's 128-client test opens >256 descriptors (macOS default soft limit).
        ulimit -n 4096 2>/dev/null || true
        if [ "$OS" = "Darwin" ] && [ -x "$stage/compositor/metal/build-shaders.sh" ] && xcrun -sdk macosx -f metal >/dev/null 2>&1; then
          "$stage/compositor/metal/build-shaders.sh" "$SCRATCH/compositor.metallib"
          export BLOOD_COMPOSITOR_METALLIB="$SCRATCH/compositor.metallib"
        fi
        if [ "$OS" = "Linux" ] && [ -f "$stage/compositor/vulkan/build-shaders.sh" ] && command -v glslangValidator >/dev/null 2>&1; then
          sh "$stage/compositor/vulkan/build-shaders.sh" "$SCRATCH/vk-shaders"
          export BLOOD_VK_SHADERS="$SCRATCH/vk-shaders"
        fi
        "$BLOOD" --all-errors load .
        "$BLOOD" --all-errors check .
        if [ "$DO_CHECK" -eq 1 ]; then "$BLOOD" lint .; fi
        if [ "$DO_TEST" -eq 1 ]; then
          BLOOD_RT_SCRUB=1 BLOOD_RT_NOCACHE=1 "$BLOOD" test --engine native .
        fi
      )
      note_ran pkg
      ;;
    isocastd)
      if [ "$OS" = "Darwin" ] && [ "$ARCH" = "arm64" ]; then
        app_pkg=isocastd
      elif [ "$OS" = "Linux" ]; then
        app_pkg=isocastd-linux
      else
        note_skip isocastd "macOS arm64 and Linux only (Windows uses build-windows.ps1)"
        return 0
      fi
      echo "==> [isocastd]"
      dir="$SCRATCH/isocastd-ws"
      rm -rf "$dir"
      mkdir -p "$dir/apps"
      cp -R "$BLOOD_DIR/pkg" "$dir/pkg"
      rm -f "$dir/pkg/workspace.blood" "$dir/pkg/package.lock"
      prune_pkg_leaves "$dir/pkg"
      cp -R "$BLOOD_DIR/apps/isocastd-core" "$dir/apps/isocastd-core"
      version=$(product_version)
      printf 'namespace isocastd_core\npriv const PRODUCT: str = "%s"\n' "$version" > "$dir/apps/isocastd-core/build.blood"
      cp -R "$BLOOD_DIR/apps/$app_pkg" "$dir/apps/$app_pkg"
      printf 'Workspace {\n    toolchain: "0.0.28"\n    members: ["pkg/**", "apps/*"]\n}\n' > "$dir/workspace.blood"
      if [ -f "$BLOOD_DIR/apps/$app_pkg/package.lock" ]; then
        cp "$BLOOD_DIR/apps/$app_pkg/package.lock" "$dir/package.lock"
      fi
      stage="$(stage_dir isocastd "$BLOOD_DIR/apps/$app_pkg/out")"
      (
        cd "$dir"
        if [ -n "$BLOOD_SRC" ] && [ -d "$BLOOD_SRC/.git" ]; then
          export BLOOD_PKG_OFFICIAL_REPO="$BLOOD_SRC"
          export BLOOD_PKG_ALLOW_LOCAL=1
        fi
        if [ -f package.lock ]; then
          "$BLOOD" pkg fetch
        fi
        BLOOD="$BLOOD" OUT_DIR="$stage" "$dir/apps/$app_pkg/build.sh"
        if [ "$DO_CHECK" -eq 1 ]; then
          "$BLOOD" --all-errors check isocastd-core
          "$BLOOD" lint isocastd-core
          "$BLOOD" --all-errors check "$app_pkg"
          "$BLOOD" lint "$app_pkg"
        fi
        if [ "$DO_TEST" -eq 1 ]; then
          BLOOD_RT_SCRUB=1 BLOOD_RT_NOCACHE=1 "$BLOOD" test --engine native isocastd-core "$app_pkg"
        fi
      )
      if [ "$OS" = "Darwin" ]; then
        verify_darwin_bin "$stage/isocastd-blood" headless
      fi
      if [ -n "$OUT_DIR" ]; then install_file "$stage/isocastd-blood" 0755 "$OUT_DIR"; fi
      note_ran isocastd
      ;;
    isocast-ui)
      if [ "$OS" = Linux ] && [ "${ISOCAST_APP_TARGET:-}" = isocast-ui-blood ]; then
        : # Set up the pinned SDK below, after selecting Clang.
      elif [ "$OS" = "Linux" ]; then
        # The UI needs both WebGPU headers and the matching native library.
        # wgpuGetVersion packs the major version into the high byte.
        if [ ! -f /usr/include/wayland-client.h ] || [ ! -f /usr/include/harfbuzz/hb.h ] ||
           ! printf '%s\n' '#include <webgpu/webgpu.h>' '#include <webgpu/wgpu.h>' \
             'int main(void) { return (wgpuGetVersion() >> 24) != 29; }' |
             "${BLOOD_CC:-clang}" -x c - -I/usr/local/include -L/usr/local/lib -Wl,-rpath,/usr/local/lib \
               -lwgpu_native -o "$SCRATCH/wgpu-version" >/dev/null 2>&1 ||
           ! "$SCRATCH/wgpu-version" >/dev/null 2>&1; then
          note_skip isocast-ui "Linux requires wgpu-native v29 (/usr/local/{include/webgpu,lib}) and Wayland/HarfBuzz dev headers"
          return 0
        fi
      elif [ "$OS" != "Darwin" ] || [ "$ARCH" != "arm64" ]; then
        note_skip isocast-ui "macOS arm64 and Linux only (Windows uses build-windows.ps1)"
        return 0
      fi
      echo "==> [isocast-ui]"
      dir="$SCRATCH/isocast-ui-ws"
      rm -rf "$dir"
      mkdir -p "$dir/apps"
      cp -R "$BLOOD_DIR/pkg" "$dir/pkg"
      rm -rf "$dir/pkg/svg"
      rm -f "$dir/pkg/workspace.blood" "$dir/pkg/package.lock"
      prune_pkg_leaves "$dir/pkg"
      cp -R "$BLOOD_DIR/apps/isocast-ui" "$dir/apps/isocast-ui"
      commit=${ISOCAST_BUILD_COMMIT:-unknown}
      case "$commit" in *[!A-Za-z0-9._+-]*) die "invalid ISOCAST_BUILD_COMMIT" ;; esac
      [ "${#commit}" -le 64 ] || die "build commit too long for Hello"
      if [ "$commit" = unknown ] && [ -n "${ISOCAST_RELEASE_BUILD:-}${ISOCAST_BUILD_VERSION:-}" ]; then
        die "release requires ISOCAST_BUILD_COMMIT"
      fi
      version=$(product_version)
      printf 'namespace isocast_ui\npub const VERSION: str = "%s"\npub const BUILD_COMMIT: str = "%s"\n' \
        "$version" "$commit" > "$dir/apps/isocast-ui/build.blood"
      printf 'Workspace {\n    toolchain: "0.0.28"\n    members: ["pkg/**", "apps/*"]\n}\n' > "$dir/workspace.blood"
      if [ -f "$BLOOD_DIR/apps/isocast-ui/package.lock" ]; then
        cp "$BLOOD_DIR/apps/isocast-ui/package.lock" "$dir/package.lock"
      fi
      stage="$(stage_dir isocast-ui "$BLOOD_DIR/apps/isocast-ui/out")"
      (
        cd "$dir"
        if [ -n "$BLOOD_SRC" ] && [ -d "$BLOOD_SRC/.git" ]; then
          export BLOOD_PKG_OFFICIAL_REPO="$BLOOD_SRC"
          export BLOOD_PKG_ALLOW_LOCAL=1
        fi
        # Upstream pkg/ui uses C23 #embed (Clang 19+ / Apple Clang 17+). When
        # BLOOD_CC points at an older Homebrew LLVM (e.g. llvm@18 on macos-15
        # chosen for wasm32), pick a #embed-capable compiler for this track.
        embed_probe="$SCRATCH/embed-probe.bin"
        printf 'x' > "$embed_probe"
        embed_lang="objective-c"
        if [ "$OS" = "Linux" ]; then embed_lang="c"; fi
        if ! printf 'static const unsigned char b[] = {\n#embed "%s" suffix(,)\n0};\n' "$embed_probe" | "${BLOOD_CC:-clang}" -x "$embed_lang" -std=c23 -fsyntax-only - >/dev/null 2>&1; then
          for cand in /opt/homebrew/opt/llvm/bin/clang /opt/homebrew/opt/llvm@22/bin/clang /opt/homebrew/opt/llvm@21/bin/clang /opt/homebrew/opt/llvm@20/bin/clang /opt/homebrew/opt/llvm@19/bin/clang /usr/bin/clang-20 /usr/bin/clang-19 /usr/bin/clang /Applications/Xcode*.app/Contents/Developer/Toolchains/XcodeDefault.xctoolchain/usr/bin/clang; do
            if [ -x "$cand" ] && printf 'static const unsigned char b[] = {\n#embed "%s" suffix(,)\n0};\n' "$embed_probe" | "$cand" -x "$embed_lang" -std=c23 -fsyntax-only - >/dev/null 2>&1; then
              export BLOOD_CC="$cand"
              export BLOOD_LLVM_BIN="${cand%/*}"
              echo "isocast-ui: using $BLOOD_CC for C23 #embed"
              break
            fi
          done
        fi
        if [ -f package.lock ]; then
          "$BLOOD" pkg fetch
        fi
        if [ "$OS" = Linux ] && [ "${ISOCAST_APP_TARGET:-}" = isocast-ui-blood ]; then
          linux_release_gpu
        fi
        BLOOD="$BLOOD" OUT_DIR="$stage" "$dir/apps/isocast-ui/build.sh"
        if [ "$OS" = Linux ] && [ "${ISOCAST_APP_TARGET:-}" = isocast-ui-blood ]; then
          grep -Fq "$WGPU_SDK/lib/libwgpu_native.a(" "$WGPU_SDK/link.map" ||
            die "Linux desktop did not link the pinned static wgpu-native"
          dynamic=$(readelf -d "$stage/isocast-ui-blood")
          if printf '%s\n' "$dynamic" | grep -Eq 'libwgpu_native|RPATH|RUNPATH'; then
            die "Linux desktop has a non-portable wgpu dependency or rpath"
          fi
        fi
        if [ "$DO_CHECK" -eq 1 ]; then
          "$BLOOD" --all-errors check isocast-ui
          "$BLOOD" lint isocast-ui
        fi
        if [ "$DO_TEST" -eq 1 ]; then
          BLOOD_RT_SCRUB=1 BLOOD_RT_NOCACHE=1 "$BLOOD" test --engine native isocast-ui
        fi
      )
      verify_darwin_bin "$stage/isocast-ui-blood" gui
      if [ -n "$OUT_DIR" ]; then install_file "$stage/isocast-ui-blood" 0755 "$OUT_DIR"; fi
      note_ran isocast-ui
      ;;
    isocast-browser)
      if [ "$OS" != "Darwin" ] || [ "$ARCH" != "arm64" ]; then
        note_skip isocast-browser "macOS arm64 only (Linux uses isocast-browser-linux; Windows uses build-windows.ps1)"
        return 0
      fi
      echo "==> [isocast-browser]"
      dir="$SCRATCH/isocast-browser-ws"
      rm -rf "$dir"
      cp -R "$BLOOD_DIR/apps/isocast-browser" "$dir"
      stage="$(stage_dir isocast-browser "$BLOOD_DIR/apps/isocast-browser/out")"
      (
        cd "$dir"
        select_embed_cc isocast-browser
        BLOOD="$BLOOD" OUT_DIR="$stage" "$dir/build.sh"
        if [ "$DO_CHECK" -eq 1 ]; then
          "$BLOOD" --all-errors check .
          "$BLOOD" lint .
        fi
        if [ "$DO_TEST" -eq 1 ]; then
          BLOOD_RT_SCRUB=1 BLOOD_RT_NOCACHE=1 "$BLOOD" test --engine native .
        fi
      )
      verify_darwin_bin "$stage/isocast-browser" gui
      if [ -n "$OUT_DIR" ]; then install_file "$stage/isocast-browser" 0755 "$OUT_DIR"; fi
      note_ran isocast-browser
      ;;
    isocast-browser-linux)
      if [ "$OS" != "Linux" ]; then
        note_skip isocast-browser-linux "Linux-only (macOS uses isocast-browser; Windows uses build-windows.ps1)"
        return 0
      fi
      if ! command -v pkg-config >/dev/null 2>&1 ||
         ! pkg-config --exists webkitgtk-6.0 gtk4 gio-unix-2.0; then
        if [ -n "$ONLY_TRACKS" ]; then
          die "isocast-browser-linux requires GTK 4 and WebKitGTK 6 dev packages (webkitgtk-6.0, gtk4, gio-unix-2.0)"
        fi
        note_skip isocast-browser-linux "Linux requires GTK 4 and WebKitGTK 6 dev packages (webkitgtk-6.0, gtk4, gio-unix-2.0)"
        return 0
      fi
      echo "==> [isocast-browser-linux]"
      stage="$(stage_dir isocast-browser-linux "$BLOOD_DIR/apps/isocast-browser-linux/out")"
      run_helper_script "$BLOOD_DIR/apps/isocast-browser-linux/build.sh" "$stage"
      if [ -n "$OUT_DIR" ]; then install_file "$stage/isocast-browser" 0755 "$OUT_DIR"; fi
      note_ran isocast-browser-linux
      ;;
    isocast-media)
      if [ "$OS" != "Linux" ]; then
        note_skip isocast-media "Linux-only"
        return 0
      fi
      if ! command -v pkg-config >/dev/null 2>&1 ||
         ! pkg-config --exists gstreamer-1.0 gstreamer-app-1.0 gstreamer-video-1.0 gstreamer-pbutils-1.0; then
        if [ -n "$ONLY_TRACKS" ]; then
          die "isocast-media requires GStreamer 1.0 dev packages (gstreamer-1.0, gstreamer-app-1.0, gstreamer-video-1.0, gstreamer-pbutils-1.0)"
        fi
        note_skip isocast-media "Linux requires GStreamer 1.0 dev packages (gstreamer-1.0, gstreamer-app-1.0, gstreamer-video-1.0, gstreamer-pbutils-1.0)"
        return 0
      fi
      echo "==> [isocast-media]"
      dir="$SCRATCH/isocast-media-ws"
      rm -rf "$dir"
      cp -R "$BLOOD_DIR/apps/isocast-media" "$dir"
      stage="$(stage_dir isocast-media "$BLOOD_DIR/apps/isocast-media/out")"
      run_helper_script "$dir/build.sh" "$stage"
      if [ -n "$OUT_DIR" ]; then install_file "$stage/isocast-media" 0755 "$OUT_DIR"; fi
      note_ran isocast-media
      ;;
    isocast-vst2)
      if [ "$OS" != "Linux" ] || { [ "$ARCH" != "x86_64" ] && [ "$ARCH" != "aarch64" ]; }; then
        note_skip isocast-vst2 "Linux x86_64/aarch64 only"
        return 0
      fi
      echo "==> [isocast-vst2]"
      dir="$SCRATCH/isocast-vst2-ws"
      rm -rf "$dir"
      cp -R "$BLOOD_DIR/apps/isocast-vst2" "$dir"
      stage="$(stage_dir isocast-vst2 "$BLOOD_DIR/apps/isocast-vst2/out")"
      run_helper_script "$dir/build.sh" "$stage"
      if [ -n "$OUT_DIR" ]; then install_file "$stage/isocast-vst2" 0755 "$OUT_DIR"; fi
      note_ran isocast-vst2
      ;;
    isocast-vst3)
      if [ "$OS" = "Darwin" ] && [ "$ARCH" = "arm64" ]; then
        :
      elif [ "$OS" = "Linux" ]; then
        if ! command -v pkg-config >/dev/null 2>&1 || ! pkg-config --exists xcb; then
          if [ -n "$ONLY_TRACKS" ]; then
            die "isocast-vst3 requires XCB dev headers (xcb)"
          fi
          note_skip isocast-vst3 "Linux requires XCB dev headers (xcb)"
          return 0
        fi
      else
        note_skip isocast-vst3 "macOS arm64 and Linux only (Windows uses build-windows.ps1)"
        return 0
      fi
      echo "==> [isocast-vst3]"
      dir="$SCRATCH/isocast-vst3-ws"
      rm -rf "$dir"
      cp -R "$BLOOD_DIR/apps/isocast-vst3" "$dir"
      stage="$(stage_dir isocast-vst3 "$BLOOD_DIR/apps/isocast-vst3/out")"
      ISOCAST_VST3_ENTITLEMENTS="$BLOOD_DIR/../scripts/release-vst3-entitlements.plist"         run_helper_script "$dir/build.sh" "$stage"
      if [ "$OS" = "Darwin" ]; then
        verify_darwin_bin "$stage/isocast-vst3" gui
        ent_xml="$(codesign -d --entitlements - --xml "$stage/isocast-vst3" 2>/dev/null)" ||
          die "isocast-vst3: failed to inspect entitlements"
        case "$ent_xml" in
          *'<key>com.apple.security.cs.disable-library-validation</key>'*) ;;
          *) die "isocast-vst3: missing disable-library-validation entitlement" ;;
        esac
      fi
      if [ -n "$OUT_DIR" ]; then install_file "$stage/isocast-vst3" 0755 "$OUT_DIR"; fi
      note_ran isocast-vst3
      ;;
    isocast-run)
      echo "==> [isocast-run]"
      dir="$BLOOD_DIR/apps/isocast-run"
      stage="$(stage_dir isocast-run "$dir/out")"
      run_mode_script "$dir/build.sh" "$stage"
      verify_darwin_bin "$stage/isocast-run" libsystem
      if [ -n "$OUT_DIR" ]; then install_file "$stage/isocast-run$EXE" 0755 "$OUT_DIR"; fi
      note_ran isocast-run
      ;;
    vaapi-smoke)
      if [ "$OS" != "Linux" ]; then
        note_skip vaapi-smoke "Linux only"
        return 0
      fi
      echo "==> [vaapi-smoke]"
      dir="$SCRATCH/vaapi-smoke-ws"
      rm -rf "$dir"
      mkdir -p "$dir/apps"
      cp -R "$BLOOD_DIR/pkg" "$dir/pkg"
      rm -rf "$dir/pkg/svg"
      rm -f "$dir/pkg/workspace.blood" "$dir/pkg/package.lock"
      prune_pkg_leaves "$dir/pkg"
      cp -R "$BLOOD_DIR/apps/vaapi-smoke" "$dir/apps/vaapi-smoke"
      printf 'Workspace {\n    toolchain: "0.0.28"\n    members: ["pkg/**", "apps/*"]\n}\n' > "$dir/workspace.blood"
      stage="$(stage_dir vaapi-smoke "$BLOOD_DIR/apps/vaapi-smoke/out")"
      (
        cd "$dir"
        BLOOD="$BLOOD" OUT_DIR="$stage" "$dir/apps/vaapi-smoke/build.sh"
        if [ "$DO_CHECK" -eq 1 ]; then
          "$BLOOD" --all-errors check vaapi-smoke
          "$BLOOD" lint vaapi-smoke
        fi
        if [ "$DO_TEST" -eq 1 ]; then
          BLOOD_RT_SCRUB=1 BLOOD_RT_NOCACHE=1 "$BLOOD" test --engine native vaapi-smoke
        fi
      )
      if [ -n "$OUT_DIR" ]; then install_file "$stage/vaapi-smoke" 0755 "$OUT_DIR"; fi
      note_ran vaapi-smoke
      ;;
    sdk)
      echo "==> [sdk]"
      (
        cd "$BLOOD_DIR/sdk"
        "$BLOOD" --all-errors load .
        "$BLOOD" --all-errors check .
        if [ "$DO_CHECK" -eq 1 ]; then "$BLOOD" lint .; fi
        if [ "$DO_TEST" -eq 1 ]; then
          BLOOD_RT_SCRUB=1 BLOOD_RT_NOCACHE=1 "$BLOOD" test --engine native .
        fi
      )
      note_ran sdk
      ;;
    chat-hud)
      if [ "$OS" != "Darwin" ]; then note_skip chat-hud "macOS-only"; return 0; fi
      echo "==> [chat-hud]"
      dir="$BLOOD_DIR/chat-hud"
      stage="$(stage_dir chat-hud "$dir/out")"
      run_mode_script "$dir/build.sh" "$stage"
      verify_darwin_bin "$stage/isocast-chat-hud" nometal
      if [ -n "$OUT_DIR" ]; then install_file "$stage/isocast-chat-hud" 0755 "$OUT_DIR"; fi
      note_ran chat-hud
      ;;
    ctl)
      if [ "$IS_WIN" -eq 1 ]; then
        note_skip ctl "Unix-only (POSIX signal/execve and Unix socket IPC)"
        return 0
      fi
      echo "==> [ctl]"
      dir="$SCRATCH/ctl-ws"
      mkdir -p "$dir/pkg/isocast" "$dir/ctl"
      cp -R "$BLOOD_DIR/pkg/tlsx" "$BLOOD_DIR/pkg/secrets" "$dir/pkg/"
      cp -R "$BLOOD_DIR/pkg/isocast/remote" "$BLOOD_DIR/pkg/isocast/handoff" "$dir/pkg/isocast/"
      cp -R "$BLOOD_DIR/remote-client" "$dir/remote-client"
      prune_pkg_leaves "$dir/pkg"
      cp -R "$BLOOD_DIR/ctl/native" "$BLOOD_DIR/ctl/"*.blood "$dir/ctl/"
      cp "$BLOOD_DIR/ctl/package.lock" "$dir/package.lock"
      printf 'Workspace { toolchain: "0.0.28", members: ["pkg/**", "remote-client", "ctl"] }\n' > "$dir/workspace.blood"
      (
        cd "$dir"
        provider=keychain
        if [ "$OS" = Linux ]; then provider=secretservice; fi
        sed "s/secrets.keychain/secrets.$provider/" "$BLOOD_DIR/ctl/package.blood" > ctl/package.blood
        commit=${ISOCAST_BUILD_COMMIT:-unknown}
        case "$commit" in *[!A-Za-z0-9._+-]*) die "invalid ISOCAST_BUILD_COMMIT" ;; esac
        [ "${#commit}" -le 64 ] || die "build commit too long for Hello"
        if [ "$commit" = unknown ] && [ -n "${ISOCAST_RELEASE_BUILD:-}${ISOCAST_BUILD_VERSION:-}" ]; then
          die "release requires ISOCAST_BUILD_COMMIT"
        fi
        version=$(product_version)
        printf 'namespace isocast_ctl\npriv const CTL_VERSION: str = "%s"\npriv const BUILD_COMMIT: str = "%s"\npriv bundle Credentials = { secrets.%s.Sys, secrets.%s.Live }\n' \
          "$version" "$commit" "$provider" "$provider" > ctl/build.blood
        if [ -n "$BLOOD_SRC" ] && [ -d "$BLOOD_SRC/.git" ]; then
          export BLOOD_PKG_OFFICIAL_REPO="$BLOOD_SRC" BLOOD_PKG_ALLOW_LOCAL=1
        fi
        "$BLOOD" pkg fetch
        "$BLOOD" --all-errors load .
        if [ "$DO_CHECK" -eq 1 ]; then
          "$BLOOD" --all-errors check isocast.remote_client isocast_ctl
          "$BLOOD" lint isocast.remote_client
          "$BLOOD" lint --dead --entry isocast_ctl.main
        fi
        if [ "$DO_TEST" -eq 1 ]; then
          BLOOD_RT_SCRUB=1 BLOOD_RT_NOCACHE=1 "$BLOOD" test --engine native isocast.remote_client isocast_ctl
        fi
        "$BLOOD" build --release --opt "${BLOOD_OPT:-z}" --lto "${BLOOD_LTO:-full}" isocast_ctl.main -o "$dir/isocast-ctl"
      )
      finalize_bin "$dir/isocast-ctl" ctl
      install_file "$dir/isocast-ctl" 0755 "${OUT_DIR:-$BLOOD_DIR/ctl/out}"
      note_ran ctl
      ;;
    flac)
      if [ "$OS" = "Darwin" ] && [ "$ARCH" != "arm64" ]; then
        note_skip flac "Blood v0.0.28 staticlib requires arm64 on macOS"
        return 0
      fi
      echo "==> [flac]"
      dir="$BLOOD_DIR/flac"
      if [ ! -d "$dir/pkg/flac" ] || [ ! -d "$dir/pkg/audio" ]; then
        run_fetch "$dir/fetch-pkgs.sh"
      elif [ "$DO_CHECK" -eq 1 ]; then
        check_sums "$dir/pkg" "$dir/pkg.sha256"
        echo "  pkg/ checksums ok"
      fi
      (
        cd "$dir"
        "$BLOOD" --all-errors load .
        if [ "$DO_CHECK" -eq 1 ]; then
          "$BLOOD" --all-errors check isoflac cli audio_qa
          "$BLOOD" lint isoflac cli audio_qa
        fi
        if [ "$DO_TEST" -eq 1 ]; then
          BLOOD_RT_SCRUB=1 BLOOD_RT_NOCACHE=1 \
            "$BLOOD" test --engine native --release isoflac cli audio_qa
        fi
      )
      stage="$(stage_dir flac "$dir/out")"
      OUT_DIR="$stage" "$dir/build.sh"
      if [ "$OS" = Darwin ]; then check_imports "$stage/libisoflac.a"; fi
      verify_darwin_bin "$stage/isocast-flac" libsystem
      verify_darwin_bin "$stage/isocast-audio-qa" libsystem
      if [ -n "$OUT_DIR" ]; then
        if [ "$IS_WIN" -eq 1 ]; then
          install_file "$stage/isoflac.dll" 0755 "$OUT_DIR"
          if [ -f "$stage/isoflac.lib" ]; then
            install_file "$stage/isoflac.lib" 0644 "$OUT_DIR"
          fi
        else
          install_file "$stage/libisoflac.a" 0644 "$OUT_DIR"
        fi
        install_file "$stage/isoflac.h" 0644 "$OUT_DIR"
        install_file "$stage/isocast-flac$EXE" 0755 "$OUT_DIR"
        install_file "$stage/isocast-audio-qa$EXE" 0755 "$OUT_DIR"
      fi
      note_ran flac
      ;;
    log-relay)
      if [ "$IS_WIN" -eq 1 ]; then
        note_skip log-relay "Unix-only (POSIX signal/fcntl/poll; Rust hook is cfg(unix))"
        return 0
      fi
      run_simple_bin log-relay "$BLOOD_DIR/log-relay" isocast_log_relay.main isocast-log-relay z libsystem
      ;;
    mcp)
      if [ "$DO_CHECK" -eq 1 ]; then
        echo "==> [mcp] checking gen_index.blood"
        py="${PYTHON:-}"
        if [ -z "$py" ]; then
          for py in python3.13 python3.12 python3.11 python3 python; do
            if command -v "$py" >/dev/null && "$py" -c 'import tomllib' 2>/dev/null; then break; fi
            py=""
          done
          [ -n "$py" ] || die "MCP --check needs Python 3.11+ (set PYTHON)"
        fi
        "$py" "$BLOOD_DIR/mcp/gen_openrpc.py" --check
      fi
      echo "==> [mcp]"
      dir="$SCRATCH/mcp-ws"
      rm -rf "$dir"
      mkdir -p "$dir/pkg/isocast" "$dir/mcp"
      cp -R "$BLOOD_DIR/pkg/tlsx" "$BLOOD_DIR/pkg/secrets" "$dir/pkg/"
      cp -R "$BLOOD_DIR/pkg/isocast/remote" "$BLOOD_DIR/pkg/isocast/handoff" "$dir/pkg/isocast/"
      cp -R "$BLOOD_DIR/remote-client" "$dir/remote-client"
      prune_pkg_leaves "$dir/pkg"
      cp -R "$BLOOD_DIR/mcp/native" "$BLOOD_DIR/mcp/"*.blood "$dir/mcp/"
      cp "$BLOOD_DIR/mcp/package.lock" "$dir/package.lock"
      printf 'Workspace { toolchain: "0.0.28", members: ["pkg/**", "remote-client", "mcp"] }\n' > "$dir/workspace.blood"
      (
        cd "$dir"
        commit=${ISOCAST_BUILD_COMMIT:-unknown}
        case "$commit" in *[!A-Za-z0-9._+-]*) die "invalid ISOCAST_BUILD_COMMIT" ;; esac
        [ "${#commit}" -le 64 ] || die "build commit too long for Hello"
        if [ "$commit" = unknown ] && [ -n "${ISOCAST_RELEASE_BUILD:-}${ISOCAST_BUILD_VERSION:-}" ]; then
          die "release requires ISOCAST_BUILD_COMMIT"
        fi
        if [ "$OS" = Darwin ]; then
          # On macOS, sibling `isocast __mcp-tunnel` owns Keychain access;
          # drop secrets.keychain so isocast-mcp links only libSystem.B.dylib.
          grep -v 'secrets\.keychain' "$BLOOD_DIR/mcp/package.blood" > mcp/package.blood
          printf 'namespace isocast_mcp\npriv const BUILD_COMMIT: str = "%s"\npriv bundle Credentials = { secrets.Secrets.Disabled }\n' \
            "$commit" > mcp/build.blood
        else
          provider=secretservice
          if [ "$IS_WIN" -eq 1 ]; then provider=wincred; fi
          sed "s/secrets.keychain/secrets.$provider/" "$BLOOD_DIR/mcp/package.blood" > mcp/package.blood
          printf 'namespace isocast_mcp\npriv const BUILD_COMMIT: str = "%s"\npriv bundle Credentials = { secrets.%s.Sys, secrets.%s.Live }\n' \
            "$commit" "$provider" "$provider" > mcp/build.blood
        fi
        if [ -n "$BLOOD_SRC" ] && [ -d "$BLOOD_SRC/.git" ]; then
          export BLOOD_PKG_OFFICIAL_REPO="$BLOOD_SRC" BLOOD_PKG_ALLOW_LOCAL=1
        fi
        "$BLOOD" pkg fetch
        "$BLOOD" --all-errors load .
        if [ "$DO_CHECK" -eq 1 ]; then
          "$BLOOD" --all-errors check isocast.remote_client isocast_mcp
          "$BLOOD" lint isocast.remote_client
          "$BLOOD" lint --dead --entry isocast_mcp.main
        fi
        if [ "$DO_TEST" -eq 1 ]; then
          BLOOD_RT_SCRUB=1 BLOOD_RT_NOCACHE=1 "$BLOOD" test --engine native isocast.remote_client isocast_mcp
        fi
        "$BLOOD" build --release --opt "${BLOOD_OPT:-z}" --lto "${BLOOD_LTO:-full}" isocast_mcp.main -o "$dir/isocast-mcp$EXE"
      )
      finalize_bin "$dir/isocast-mcp$EXE" libsystem
      install_file "$dir/isocast-mcp$EXE" 0755 "${OUT_DIR:-$BLOOD_DIR/mcp/out}"
      echo "  built ${OUT_DIR:-$BLOOD_DIR/mcp/out}/isocast-mcp$EXE ($(wc -c < "${OUT_DIR:-$BLOOD_DIR/mcp/out}/isocast-mcp$EXE" | tr -d ' ') bytes)"
      note_ran mcp
      ;;
    deck)
      if [ "$IS_WIN" -eq 1 ]; then
        note_skip deck "Unix-only (getppid/Unix socket; process plugins unsupported on Windows)"
        return 0
      fi
      echo "==> [deck]"
      dir="$BLOOD_DIR/plugins/deck"
      stage="$(stage_dir deck "$dir/out")"
      run_mode_script "$dir/build.sh" "$stage"
      verify_darwin_bin "$stage/deck-blood" libsystem
      if [ -n "$OUT_DIR" ]; then install_file "$stage/deck-blood" 0755 "$OUT_DIR"; fi
      note_ran deck
      ;;
    gain-wasm)
      echo "==> [gain-wasm]"
      dir="$BLOOD_DIR/plugins/gain-wasm"
      if [ "$DO_CHECK" -eq 1 ] || [ "$DO_TEST" -eq 1 ]; then
        (
          cd "$dir"
          "$BLOOD" --all-errors load .
          if [ "$DO_CHECK" -eq 1 ]; then "$BLOOD" lint .; fi
          if [ "$DO_TEST" -eq 1 ]; then
            BLOOD_RT_SCRUB=1 BLOOD_RT_NOCACHE=1 "$BLOOD" test --engine native .
          fi
        )
      fi
      stage="$(stage_dir gain-wasm "$dir/out")"
      OUT_DIR="$stage" "$dir/build.sh"
      if [ -n "$OUT_DIR" ]; then install_file "$stage/gain-blood.wasm" 0644 "$OUT_DIR"; fi
      note_ran gain-wasm
      ;;
    projector)
      if [ "$OS" != "Darwin" ] && [ "$OS" != "Linux" ]; then note_skip projector "macOS and Linux only (Windows uses build-windows.ps1)"; return 0; fi
      run_simple_bin projector "$BLOOD_DIR/projector" projector.main isocast-projector 3 nometal
      ;;
    take-qa)
      echo "==> [take-qa]"
      dir="$BLOOD_DIR/take-qa"
      (
        cd "$dir"
        "$BLOOD" --all-errors load .
        if [ "$DO_CHECK" -eq 1 ]; then
          "$BLOOD" lint --dead --entry isocast_take_qa.main
        fi
        if [ "$DO_TEST" -eq 1 ]; then
          BLOOD_RT_SCRUB=1 BLOOD_RT_NOCACHE=1 "$BLOOD" test --engine native .
        fi
      )
      stage="$(stage_dir take-qa "$dir/out")"
      BLOOD_SKIP_LOAD=1 OUT_DIR="$stage" "$dir/build.sh"
      verify_darwin_bin "$stage/isocast-take-qa" libsystem
      if [ -n "$OUT_DIR" ]; then install_file "$stage/isocast-take-qa$EXE" 0755 "$OUT_DIR"; fi
      note_ran take-qa
      ;;
    verify)
      dir="$BLOOD_DIR/verify"
      if [ ! -d "$dir/pkg/verify" ]; then
        if [ "$WITH_VERIFY" -eq 0 ]; then
          note_skip verify "pkg/verify not staged; pass --with-verify or run blood/verify/fetch-verify.sh"
          return 0
        fi
        echo "==> [verify] staging pkg/verify"
        run_fetch "$dir/fetch-verify.sh"
      elif [ "$DO_CHECK" -eq 1 ]; then
        check_sums "$dir/pkg/verify" "$dir/pkg-verify.sha256"
        echo "==> [verify] pkg/verify checksums ok"
      fi
      echo "==> [verify]"
      (
        cd "$dir"
        "$BLOOD" --all-errors load .
        if [ "$DO_CHECK" -eq 1 ] || [ "$DO_TEST" -eq 0 ]; then
          "$BLOOD" --all-errors check models
        fi
        if [ "$DO_CHECK" -eq 1 ]; then "$BLOOD" lint models; fi
        if [ "$DO_TEST" -eq 1 ]; then
          "$BLOOD" test --engine native --release models
        fi
      )
      note_ran verify
      ;;
  esac
}

blood_version=$("$BLOOD" --version)
echo "==> blood: $blood_version"
TRACKS="${ONLY_TRACKS:-$DEFAULT_TRACKS}"
for t in $TRACKS; do
  run_track "$t"
done

echo "==> summary"
echo "  ran: ${RAN:-none}"
if [ -n "$SKIPPED" ]; then echo "  skipped: $SKIPPED"; fi
if [ -n "$OUT_DIR" ] && [ -n "$INSTALLED" ]; then
  echo "  installed in $OUT_DIR:"
  for f in $INSTALLED; do
    printf '    %-22s %10s bytes\n' "$f" "$(wc -c < "$OUT_DIR/$f" | tr -d ' ')"
  done
fi
