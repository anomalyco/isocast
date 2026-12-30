#!/bin/sh
# Install the pinned Unix release without modifying PATH or the user's Blood installation.
set -eu

die() { echo "blood-toolchain: $*" >&2; exit 1; }
root=$(CDPATH='' cd "$(dirname "$0")/.." && pwd)
read -r version < "$root/blood/.blood-version"
dir="$root/.toolchain/blood-$version"
offline=0
print_bin=0
while [ "$#" -gt 0 ]; do
    case "$1" in
        --dir) dir=${2:?--dir needs a directory}; shift 2 ;;
        --offline) offline=1; shift ;;
        --print-bin) print_bin=1; shift ;;
        -h|--help) echo "Usage: scripts/blood-toolchain.sh [--dir DIR] [--offline] [--print-bin]"; exit 0 ;;
        *) die "unknown argument: $1" ;;
    esac
done

export BLOOD_TOOLCHAIN=local
# --version identifies the compiler's embedded stage record. The emit stage
# includes the C toolchain and target, so these IDs differ across the release.
case "$(uname -s)-$(uname -m)" in
    Darwin-arm64) target=macos-arm64; image=43475fb3 ;;
    Linux-x86_64) target=linux-x86_64; image=de7e0ab5 ;;
    Linux-aarch64|Linux-arm64) target=linux-arm64; image=cfa97bf2 ;;
    *) die "unsupported host: $(uname -s)-$(uname -m)" ;;
esac
verify() {
    [ -x "$1" ] || die "missing executable: $1"
    actual=$("$1" --version) || die "cannot run $1 --version"
    case "$actual" in
        "blood $version (#$image,"*) ;;
        *) die "expected blood $version (#$image), got '$actual' from $1" ;;
    esac
}

if [ -n "${BLOOD_BIN:-}" ]; then
    bin=$(command -v "$BLOOD_BIN") || die "BLOOD_BIN not found: $BLOOD_BIN"
else
    archive="blood-$version-$target.tar.gz"
    sha=$(awk -v file="$archive" '$2 == file { print $1 }' "$root/blood/toolchain.sha256")
    case "$sha" in *[!0-9a-f]*) die "invalid SHA-256 for $archive" ;; esac
    [ "${#sha}" = 64 ] || die "expected one SHA-256 for $archive"
    bin="$dir/blood"
    if [ ! -e "$bin" ]; then
        [ "$offline" = 0 ] || die "offline and $bin is missing"
        parent=$(dirname "$dir")
        mkdir -p "$parent"
        tmp=$(mktemp -d "$parent/.blood-install.XXXXXX")
        trap 'rm -rf "$tmp"' EXIT
        url="https://github.com/anomalyco/blood/releases/download/v$version/$archive"
        echo "blood-toolchain: downloading $archive" >&2
        curl -fsSL --proto '=https' --retry 3 --connect-timeout 15 --max-time 300 "$url" -o "$tmp/$archive"
        (
            cd "$tmp"
            if command -v sha256sum >/dev/null; then
                printf '%s  %s\n' "$sha" "$archive" | sha256sum -c - >&2
            else
                printf '%s  %s\n' "$sha" "$archive" | shasum -a 256 -c - >&2
            fi
        ) || die "SHA-256 mismatch for $archive"
        mkdir "$tmp/release"
        tar -xzf "$tmp/$archive" -C "$tmp/release"
        [ -s "$tmp/release/std-store/sysroot.k2" ] || die "$archive has no sealed std-store"
        verify "$tmp/release/blood"
        # Atomic even if another lane just installed it. Never move *into* an existing install.
        perl -e 'rename $ARGV[0], $ARGV[1] or -x "$ARGV[1]/blood" or die "install $ARGV[1]: $!\n"' \
            "$tmp/release" "$dir"
    fi
    [ -s "$dir/std-store/sysroot.k2" ] || die "missing $dir/std-store/sysroot.k2"
fi

bin=$(CDPATH='' cd "$(dirname "$bin")" && pwd)/$(basename "$bin")
verify "$bin"
if [ "$print_bin" = 1 ]; then
    printf '%s\n' "$bin"
else
    printf '%s: %s\n' "$bin" "$actual"
fi
