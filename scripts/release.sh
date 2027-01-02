#!/bin/bash
# Prepare a signed app/DMG; --notarize resumes those bytes without rebuilding.
# No checkout history is pushed. --draft-release creates at most one draft.
set -euo pipefail

cd "$(dirname "$0")/.."
root="$PWD"
app_target="${ISOCAST_APP_TARGET:-isocast-rune}"
engine_target="${ISOCAST_ENGINE_TARGET:-isocastd}"
cli_target="${ISOCAST_CLI_TARGET:-isocast}"
blood_bundle="${ISOCAST_BLOOD_BUNDLE-0}"
identity="${ISOCAST_SIGN_IDENTITY:-Developer ID Application: Ryan Vogel (9G68SMNHEU)}"
keychain="${ISOCAST_SIGN_KEYCHAIN:-$HOME/Library/Keychains/login.keychain-db}"
target="${CARGO_TARGET_DIR:-$root/target}"
dry_run=0
ad_hoc=0
build_only=0
sign_only=0
draft=0
notarize=0
output=
runtime=0
update_test=
extra=()
# Sparkle (#40): the released app's update feed; its EdDSA public key is in
# scripts/sparkle/public-ed-key.txt and the private key never touches a build.
feed_url=https://github.com/anomalyco/isocast/releases/latest/download/appcast.xml
# Virtual camera (#67): Developer ID provisioning profiles for the engine
# helper (System Extension capability) and its embedded camera extension.
engine_profile="${ISOCAST_ENGINE_PROFILE:-$HOME/.config/isocast-release-secrets/isocast-engine.provisionprofile}"
camera_profile="${ISOCAST_CAMERA_PROFILE:-$HOME/.config/isocast-release-secrets/isocast-camera.provisionprofile}"

usage() {
    cat <<'EOF'
Usage: scripts/release.sh [--dry-run] [--ad-hoc] [--build-only|--sign-only] [--output DIRECTORY]
       scripts/release.sh --notarize [--draft-release] [--dry-run] --output DIRECTORY
       scripts/release.sh --draft-release [--dry-run] --output DIRECTORY

Default: build arm64 dist binaries, save .dSYM bundles in OUTPUT/dSYMs/, strip
and package Isocast.app, sign inside out with Developer ID, make/sign a DMG and
write its SHA-256 file. No notarization or upload. Output must be new; default:
$CARGO_TARGET_DIR/dist/VERSION.

--dry-run        Print every step without building, signing, writing or uploading.
--ad-hoc         Local testing only; no Developer ID, notarization or Gatekeeper claim.
--build-only     Build, archive .dSYMs, strip and assemble unsigned Isocast.app
                 without signing keys or provisioning profiles (CI build job).
--sign-only      Sign an existing --build-only --output directory and create its
                 signed DMG, SHA-256 and release.json without running Cargo.
--notarize       Resume prepared Developer ID output: notarize/staple app, repack
                 its DMG, sign/notarize/staple/re-verify. No Cargo build or binary
                 re-signing. Final artifacts go into OUTPUT/notarized/.
--draft-release  Upload verified notarized DMG/checksum as ONE GitHub draft;
                 reuse a matching existing draft, refuse mismatched/published ones.
                 Its notes (GitHub body and appcast) are docs/releases/VERSION.md.
                 Combine with --notarize for the single morning command.
--output DIR     Build into, or resume from, this directory. Test before drafting.
--verify-runtime Run the mounted bundled CLI/engine and short synthetic takes.
--hosted         With --verify-runtime: qualify the existing E2E 720p30 loss policy.
--replace-draft  With --draft-release: replace assets on an existing draft only.
--verify-tag     With --draft-release: require the version tag to exist remotely.
--update-test FEED  Local update proofs only: a separate dev.isocast.update-test
                 app whose Sparkle feed is FEED and public key is
                 ISOCAST_SPARKLE_PUBLIC_KEY. Finalization refuses it.
                 ISOCAST_UPDATE_TEST_ENV (KEY=VALUE lines, e.g. ISOCAST_SOCKET)
                 becomes its LSEnvironment, so relaunches stay isolated.

Requirements: Apple-silicon Mac, Rust, Xcode (actool/notarytool/stapler), Python 3,
dmgbuild (scripts/dmg/requirements.txt; or uv runs the pin);
gh for drafts. Developer ID builds embed Sparkle (scripts/sparkle/sparkle.sh: pinned,
hash-verified download) and need the real key in scripts/sparkle/public-ed-key.txt;
--ad-hoc builds have no updater. Drafts sign the appcast with SPARKLE_ED_PRIVATE_KEY
(CI) or the login keychain's Sparkle key (local). Credentials stay in the login keychain's isocast-notary profile.
Developer ID builds embed the virtual camera extension and need its two Developer ID
provisioning profiles: ISOCAST_ENGINE_PROFILE (dev.isocast.isocastd, System Extension
capability) and ISOCAST_CAMERA_PROFILE (dev.isocast.isocastd.camera); defaults
~/.config/isocast-release-secrets/isocast-{engine,camera}.provisionprofile.
ISOCAST_APP_TARGET=isocast-rune, ISOCAST_ENGINE_TARGET=isocastd and
ISOCAST_CLI_TARGET=isocast are the macOS 14.0 defaults. Opt in separately to
isocast-ui-blood, isocastd-blood (includes isocast-browser and isocast-vst3)
or isocast-ctl for macOS 14.4+. Keep target selections the same across build
and sign.
ISOCAST_BLOOD_BUNDLE=1 includes the macOS 14.4+ log relay, projector,
standalone isocast-mcp and its isocast-run helper. Set it for both
--build-only and --sign-only.
Notarization uses the login keychain profile isocast-notary. Waits report progress
every 20s; submission ids are saved for safe resume. Never publishes or pushes git.
CI: ISOCAST_SIGN_KEYCHAIN/ISOCAST_SIGN_IDENTITY select the temporary signing key;
APPLE_API_KEY_PATH + APPLE_API_KEY_ID + APPLE_API_ISSUER_ID select API-key
notarization instead of the local profile. APPLE_TEAM_ID defaults to 9G68SMNHEU.
EOF
}
die() { echo "release: $*" >&2; exit 1; }
run() {
    printf '+'
    printf ' %q' "$@"
    printf '\n'
    if [ "$dry_run" = 0 ]; then "$@"; fi
}
# Strip cloud, signing, notarization and CI-token variables before running
# builds, downloads or packaging helpers that never need them.
run_clean() {
    local unsets=() name
    while IFS= read -r name; do
        case "$name" in
            AWS_*|APPLE_*|SPARKLE_*|DEVELOPER_ID_*|ENGINE_PROVISIONING_PROFILE_B64|CAMERA_PROVISIONING_PROFILE_B64|ISOCAST_SIGN_*|ISOCAST_ENGINE_PROFILE|ISOCAST_CAMERA_PROFILE|GH_TOKEN|GITHUB_TOKEN|ACTIONS_ID_TOKEN_REQUEST_*)
                unsets+=(-u "$name")
                ;;
        esac
    done <<<"$(compgen -e)"
    run env ${unsets[@]+"${unsets[@]}"} "$@"
}
# release-finalize.py needs Python 3.11+ (hashlib.file_digest); macOS's
# /usr/bin/python3 is 3.9, so fall back to Homebrew when PATH's is older.
pick_python() {
    local candidate
    for candidate in python3 /opt/homebrew/bin/python3 /opt/homebrew/bin/python3.14 /opt/homebrew/bin/python3.13 /opt/homebrew/bin/python3.12 /opt/homebrew/bin/python3.11; do
        if command -v "$candidate" >/dev/null 2>&1 &&
            "$candidate" -c 'import sys; sys.exit(sys.version_info < (3, 11))' 2>/dev/null; then
            printf '%s\n' "$candidate"
            return 0
        fi
    done
    die 'Python 3.11+ is required (install via Homebrew or put python3 >= 3.11 on PATH)'
}
while [ $# -gt 0 ]; do
    case "$1" in
        --dry-run) dry_run=1; shift ;;
        --ad-hoc) ad_hoc=1; shift ;;
        --build-only) build_only=1; shift ;;
        --sign-only) sign_only=1; shift ;;
        --draft-release) draft=1; shift ;;
        --notarize) notarize=1; shift ;;
        --verify-runtime) runtime=1; extra+=(--verify-runtime); shift ;;
        --hosted|--replace-draft|--verify-tag) extra+=("$1"); shift ;;
        --output) [ $# -ge 2 ] || die '--output needs a directory'; output="$2"; shift 2 ;;
        --update-test) [ $# -ge 2 ] || die '--update-test needs a feed URL'; update_test="$2"; shift 2 ;;
        -h|--help) usage; exit 0 ;;
        *) die "unknown option: $1 (see --help)" ;;
    esac
done
case "$app_target" in
    isocast-rune|isocast-ui-blood) app_executable=isocast-ui ;;
    *) die "ISOCAST_APP_TARGET: expected isocast-rune or isocast-ui-blood, got $app_target" ;;
esac
case "$engine_target" in
    isocastd|isocastd-blood) ;;
    *) die "ISOCAST_ENGINE_TARGET: expected isocastd or isocastd-blood, got $engine_target" ;;
esac
case "$cli_target" in
    isocast|isocast-ctl) ;;
    *) die "ISOCAST_CLI_TARGET: expected isocast or isocast-ctl, got $cli_target" ;;
esac
[ "$build_only:$sign_only" != 1:1 ] || die 'choose --build-only or --sign-only, not both'
if [ "$build_only:$sign_only" != 0:0 ]; then
    [ "$draft:$notarize:$runtime" = 0:0:0 ] || die '--build-only/--sign-only cannot be combined with finalization options'
fi
do_build=1
do_sign=1
if [ "$build_only" = 1 ]; then do_sign=0; fi
if [ "$sign_only" = 1 ]; then do_build=0; fi
[ "$ad_hoc" = 0 ] || { [ "$draft:$notarize:$runtime" = 0:0:0 ] || die 'finalization refuses ad-hoc artifacts'; }
[ "$(uname -s)/$(uname -m)" = Darwin/arm64 ] || die 'build on an Apple-silicon Mac'
if [ -n "$update_test" ]; then
    [ "$ad_hoc:$draft:$notarize:$runtime" = 0:0:0:0 ] || die '--update-test builds are Developer ID signed and never finalized'
    [[ "$update_test" =~ ^https?://[^[:space:]]+$ ]] || die '--update-test needs an http(s) feed URL'
fi
py="$(pick_python)"

# Resume from the saved version/target, even if this checkout changes overnight.
if [ "$notarize:$draft:$runtime" != 0:0:0 ]; then
    [ -n "$output" ] || die '--notarize/--draft-release need --output with a prepared build'
    args=(--output "$output")
    if [ "$notarize" = 1 ]; then args+=(--notarize); fi
    if [ "$draft" = 1 ]; then args+=(--draft-release); fi
    if [ "$dry_run" = 1 ]; then args+=(--dry-run); fi
    if [ "${#extra[@]}" -gt 0 ]; then args+=("${extra[@]}"); fi
    exec "$py" scripts/release-finalize.py "${args[@]}"
fi
[ "${#extra[@]}" = 0 ] || die 'finalization options need --notarize, --draft-release or --verify-runtime'

if [ "${ISOCAST_RELEASE_PAYLOAD:-}" = blood ] &&
    [ "$engine_target:$app_target:$cli_target:$blood_bundle" != isocastd-blood:isocast-ui-blood:isocast-ctl:1 ]; then
    die 'incomplete Blood release selectors'
fi
if [ "$cli_target" = isocast-ctl ] && [ "$blood_bundle" != 1 ]; then
    die 'isocast-ctl requires ISOCAST_BLOOD_BUNDLE=1 (isocast-mcp and isocast-run)'
fi
case "$blood_bundle" in
    0|1) ;;
    *) die 'ISOCAST_BLOOD_BUNDLE must be 0 or 1' ;;
esac

# One version source; reading it does not build or resolve dependencies in dry runs.
version="$(sed -n '/^\[workspace.package\]/,/^\[/s/^version = "\([^"]*\)"/\1/p' Cargo.toml)"
[[ "$version" =~ ^[0-9]+\.[0-9]+\.[0-9]+$ ]] || die 'workspace.package.version must be X.Y.Z'
case "$target" in /*) ;; *) target="$root/$target" ;; esac
if [ "$sign_only" = 1 ] && [ -z "$output" ]; then die '--sign-only needs --output with a --build-only directory'; fi
output="${output:-$target/dist/$version}"
case "$output" in /*) ;; *) output="$root/$output" ;; esac
app="$output/Isocast.app"
engine="$app/Contents/Helpers/Isocast Engine.app"
# The engine's executable (#83): macOS names it in prompts such as the camera
# extension's approval alert. Its installed name is independent of the target.
engine_executable="Isocast Engine"
dmg="$output/Isocast-$version-arm64.dmg"
entitlements="$root/scripts/release-entitlements.plist"
app_entitlements="$root/scripts/release-app-entitlements.plist"
# Blood has no Wasmtime JIT. Start with just camera/audio; vcam-package
# adds the engine's app group and, for Developer ID, its profile grants.
if [ "$engine_target" = isocastd-blood ]; then entitlements="$app_entitlements"; fi
vst3_entitlements="$root/scripts/release-vst3-entitlements.plist"
camera_id=dev.isocast.isocastd.camera
extension="$engine/Contents/Library/SystemExtensions/$camera_id.systemextension"
camera_work="$output/work/camera"
dsym_dir="$output/dSYMs"
# The daemon looks beside its own executable. The UI prefers Contents/Helpers;
# isocast-mcp stays beside isocast for its macOS remote tunnel and sibling helpers.
relay="$engine/Contents/MacOS/isocast-log-relay"
projector="$app/Contents/Helpers/isocast-projector"
mcp="$app/Contents/MacOS/isocast-mcp"
run_helper="$app/Contents/MacOS/isocast-run"
companions=("$relay" "$projector" "$mcp" "$run_helper")
# web_helper resolves ../Helpers from the nested engine's MacOS directory.
browser="$engine/Contents/Helpers/isocast-browser"

verify_app() {
    run codesign --verify --deep --strict --verbose=2 "$app"
    # The app and its engine must both be allowed to ask for the camera and
    # microphone, or macOS denies them silently with no prompt (#50).
    if [ "$dry_run" = 1 ]; then
        printf '+ python3 scripts/vcam-package.py verify-release %q %s\n' "$engine" "$ad_hoc_flag"
        return 0
    fi
    local bundle key signed_entitlements
    for bundle in "$app" "$engine"; do
        signed_entitlements="$(codesign -d --entitlements - --xml "$bundle" 2>/dev/null)" ||
            die "could not inspect entitlements on $bundle"
        if grep -Fq '<key>com.apple.security.cs.disable-library-validation</key>' <<<"$signed_entitlements"; then
            die "$bundle must keep library validation enabled"
        fi
        for key in com.apple.security.device.camera com.apple.security.device.audio-input; do
            grep -Fq "<key>$key</key>" <<<"$signed_entitlements" ||
                die "$bundle is missing the $key entitlement; camera/microphone would be denied without a prompt"
        done
        # Without it macOS denies the local network silently (#57).
        /usr/libexec/PlistBuddy -c 'Print :NSLocalNetworkUsageDescription' "$bundle/Contents/Info.plist" 2>/dev/null | grep -q . ||
            die "$bundle has no NSLocalNetworkUsageDescription; streaming to a local-network server would fail without a prompt"
        /usr/libexec/PlistBuddy -c 'Print :NSBonjourServices' "$bundle/Contents/Info.plist" 2>/dev/null | grep -qx '[[:space:]]*_isocast._tcp' ||
            die "$bundle doesn't declare _isocast._tcp in NSBonjourServices; finding remote engines would fail"
    done
    local cli="$app/Contents/MacOS/isocast" vst3="$app/Contents/MacOS/isocast-vst3" bin info signed
    local hardened=("$cli" "$vst3")
    if [ "$blood_bundle" = 1 ]; then hardened+=("${companions[@]}"); fi
    if [ "$engine_target" = isocastd-blood ]; then hardened+=("$browser"); fi
    for bin in "${hardened[@]}"; do
        codesign --verify --strict "$bin" || die "invalid signature: $bin"
        info="$(codesign -dvv "$bin" 2>&1)" ||
            die "could not inspect signature on $bin"
        printf '%s\n' "$info" | grep -E 'flags=0x[0-9a-f]+\([^)]*runtime[^)]*\)' >/dev/null ||
            die "$bin is missing the hardened runtime flag"
        # Only the VST3 host may load third-party plug-ins. The CLI and
        # companions need no entitlements (capture runs in the engine).
        if [ "$bin" != "$vst3" ]; then
            signed="$(codesign -d --entitlements - --xml "$bin" 2>/dev/null)" ||
                die "could not inspect entitlements on $bin"
            [[ "$signed" != *'<key>'* ]] || die "unexpected entitlements: $bin"
        fi
    done
    codesign -d --entitlements - --xml "$vst3" 2>/dev/null | "$py" -c 'import plistlib,sys
entitlements=plistlib.loads(sys.stdin.buffer.read())
sys.exit(entitlements != {"com.apple.security.cs.disable-library-validation": True})' ||
        die "$vst3 must carry only the library validation exception"
    # Every stripped, signed Rust binary must keep its saved .dSYM's LC_UUID so
    # crash reports remain symbolicatable.
    local dsym bin_uuid dsym_uuid
    local rust_bins=()
    if [ "$cli_target" = isocast ]; then rust_bins+=("$cli"); fi
    if [ "$app_target" = isocast-rune ]; then rust_bins+=("$app/Contents/MacOS/$app_executable"); fi
    if [ "$engine_target" = isocastd ]; then
        rust_bins+=("$engine/Contents/MacOS/$engine_executable" "$vst3")
    fi
    for bin in ${rust_bins[@]+"${rust_bins[@]}"}; do
        dsym="$dsym_dir/$(basename "$bin").dSYM/Contents/Resources/DWARF/$(basename "$bin")"
        bin_uuid="$(xcrun dwarfdump --uuid "$bin" | awk '$1 == "UUID:" && $3 == "(arm64)" {print toupper($2)}')"
        dsym_uuid="$(xcrun dwarfdump --uuid "$dsym" | awk '$1 == "UUID:" && $3 == "(arm64)" {print toupper($2)}')"
        { [ -n "$bin_uuid" ] && [ "$bin_uuid" = "$dsym_uuid" ]; } ||
            die "LC_UUID mismatch after strip/sign: $bin ($bin_uuid) vs $dsym ($dsym_uuid)"
    done
    # The virtual camera (#67): extension present, signed, and (Developer ID)
    # each bundle's profile matching its team, app id, expiry, certificate
    # and signed entitlements. Ad-hoc builds carry it without profiles.
    "$py" scripts/vcam-package.py verify-release "$engine" ${ad_hoc_flag:+"$ad_hoc_flag"} ||
        die 'the virtual camera extension or its provisioning profiles are missing or wrong (see above)'
}
verify_dmg() {
    run hdiutil verify "$dmg"
    run codesign --verify --strict --verbose=2 "$dmg"
}

if [ "$dry_run" = 0 ]; then
    if [ "$do_build" = 1 ]; then
        [ ! -e "$output" ] || die "output exists: $output; choose a new --output (existing artifacts are never overwritten)"
        if [ "$app_target" = isocast-rune ] || [ "$engine_target" = isocastd ] || [ "$cli_target" = isocast ]; then
            command -v cargo >/dev/null || die 'missing tool: cargo'
        fi
        for tool in xcrun ditto dsymutil; do
            command -v "$tool" >/dev/null || die "missing tool: $tool"
        done
        xcrun --find actool >/dev/null || die 'Xcode actool is required (no app is launched to render an icon)'
        for xtool in dsymutil strip dwarfdump otool; do
            xcrun --find "$xtool" >/dev/null || die "Xcode $xtool is required to archive .dSYM bundles and strip binaries"
        done
    else
        [ -d "$app" ] && [ -f "$app/Contents/Info.plist" ] && [ -d "$dsym_dir" ] ||
            die "--sign-only needs an unsigned --build-only output at $output (Isocast.app, dSYMs)"
        [ ! -e "$output/release.json" ] && [ ! -e "$dmg" ] ||
            die "output is already signed: $output (existing artifacts are never overwritten)"
    fi
    if [ "$do_sign" = 1 ]; then
        for tool in codesign security xcrun hdiutil shasum; do
            command -v "$tool" >/dev/null || die "missing tool: $tool"
        done
        for xtool in dwarfdump otool; do
            xcrun --find "$xtool" >/dev/null || die "Xcode $xtool is required to verify signed binaries"
        done
        run_clean scripts/dmg/make-dmg.sh --check >/dev/null || die 'pinned dmgbuild is required for the installer DMG (see scripts/dmg/requirements.txt)'
        if [ "$ad_hoc" = 0 ]; then
            security find-identity -v -p codesigning "$keychain" | grep -Fq "$identity" || die "missing signing identity: $identity"
        fi
    fi
fi
ad_hoc_flag=
if [ "$ad_hoc" = 1 ]; then ad_hoc_flag=--ad-hoc; fi
# The camera extension's profiles before signing (and before building in the
# combined local mode; --build-only runs without signing secrets) (#67).
if [ "$ad_hoc" = 0 ] && [ "$do_sign" = 1 ]; then
    if [ -f "$engine_profile" ] && [ -f "$camera_profile" ]; then
        if [ "$dry_run" = 1 ]; then
            "$py" scripts/vcam-package.py release-profiles "$engine_profile" "$camera_profile" ||
                die 'the virtual camera provisioning profiles are wrong (see above; docs/releasing.md)'
        else
            "$py" scripts/vcam-package.py release-profiles "$engine_profile" "$camera_profile" \
                --identity "$identity" --keychain "$keychain" ||
                die 'the virtual camera provisioning profiles are wrong (see above; docs/releasing.md)'
        fi
    elif [ "$dry_run" = 1 ]; then
        echo "release: dry run: skipping the virtual camera profile check (no $engine_profile or $camera_profile; a real build stops here)"
    else
        die "missing the virtual camera's Developer ID provisioning profiles: $engine_profile and $camera_profile (set ISOCAST_ENGINE_PROFILE/ISOCAST_CAMERA_PROFILE; docs/releasing.md)"
    fi
fi
# The update key before anything is built: a release without it can't ship.
bundle_id=dev.isocast.release
sparkle_key=
if [ -n "$update_test" ]; then
    bundle_id=dev.isocast.update-test
    feed_url="$update_test"
    sparkle_key="${ISOCAST_SPARKLE_PUBLIC_KEY:?--update-test needs ISOCAST_SPARKLE_PUBLIC_KEY (a throwaway test key)}"
elif [ "$ad_hoc" = 0 ]; then
    if ! sparkle_key="$(scripts/sparkle/sparkle.sh public-key 2>/dev/null)"; then
        [ "$dry_run" = 1 ] || { scripts/sparkle/sparkle.sh public-key >/dev/null || true; die 'no Sparkle public key; see docs/releasing.md'; }
        echo "release: dry run: skipping the Sparkle public key check (scripts/sparkle/public-ed-key.txt is still the placeholder; a real build stops here)"
        sparkle_key=DRY-RUN-PLACEHOLDER-KEY
    fi
fi
# The release notes (#106) before anything is built: docs/releases/VERSION.md,
# committed before tagging, is what the update window and GitHub show.
if [ "$ad_hoc" = 0 ] && [ -z "$update_test" ]; then
    if ! "$py" scripts/release-finalize.py --check-notes "$version"; then
        [ "$dry_run" = 1 ] || die "write docs/releases/$version.md first (docs/releasing.md, 'Cut a release')"
        echo "release: dry run: no release notes for $version yet (a real build stops here)"
    fi
fi
if [ -n "$sparkle_key" ]; then
    echo "release: Sparkle feed $feed_url"
    if [ "$dry_run" = 0 ] && [ "$do_build" = 1 ]; then run_clean scripts/sparkle/sparkle.sh path >/dev/null; fi
else
    echo "release: ad-hoc build without an updater (Sparkle needs Developer ID signing)"
fi
if [ "$do_build" = 1 ]; then
build_version="${ISOCAST_BUILD_VERSION:-$(date +%s)}"
[[ "$build_version" =~ ^[0-9]+$ ]] || die 'ISOCAST_BUILD_VERSION must be numeric'
run mkdir -p "$output/work" "$dsym_dir" "$app/Contents/MacOS" "$app/Contents/Resources" \
    "$engine/Contents/MacOS" "$engine/Contents/Resources" "$engine/Contents/Library/SystemExtensions"
# Pin the Apple-silicon baseline (M1: NEON, LSE atomics, FP16, dotprod),
# export only _main from the shipped executables so ld omits unexported Rust/C
# globals from LC_DYLD_EXPORTS_TRIE (strip -u -r does not shrink that trie),
# and pass -O2 to the cc linker driver so Apple's ld runs its identical-code
# deduplication pass (rustc invokes cc without -O*, skipping it; -O2 is a
# standard driver flag across Xcode versions and matches -Wl,-deduplicate).
# With --target set, Cargo keeps these flags off host build scripts and
# proc-macros, and the macOS build has no cdylib targets. The four default
# binaries (skipping the Linux-only isocast-vst2 stub) are isocast-rune with
# --no-default-features to drop rune/tooling (headless dev flags and loopback
# OTLP auto-enable), isocastd and isocast-vst3 with --profile dist (ThinLTO),
# and isocast with --profile dist-cli (panic = "abort", fat LTO, no daemon
# feature unification).
target_rustflags="-C target-cpu=apple-m1 -C link-arg=-O2 -C link-arg=-Wl,-exported_symbol,_main${CARGO_TARGET_AARCH64_APPLE_DARWIN_RUSTFLAGS:+ $CARGO_TARGET_AARCH64_APPLE_DARWIN_RUSTFLAGS}"
if [ "$app_target" = isocast-rune ]; then
    run_clean CARGO_TARGET_DIR="$target" MACOSX_DEPLOYMENT_TARGET=14.0 ISOCAST_BUILD_VERSION="$build_version" \
        CARGO_TARGET_AARCH64_APPLE_DARWIN_RUSTFLAGS="$target_rustflags" \
        nice -n 10 cargo build --locked --profile dist --target aarch64-apple-darwin \
        -p "$app_target" --bin "$app_target" --no-default-features
fi
if [ "$engine_target" = isocastd ]; then
    run_clean CARGO_TARGET_DIR="$target" MACOSX_DEPLOYMENT_TARGET=14.0 ISOCAST_BUILD_VERSION="$build_version" \
        CARGO_TARGET_AARCH64_APPLE_DARWIN_RUSTFLAGS="$target_rustflags" \
        nice -n 10 cargo build --locked --profile dist --target aarch64-apple-darwin \
        -p isocast-daemon --bin isocastd -p isocast-vst3 --bin isocast-vst3
fi
if [ "$cli_target" = isocast ]; then
    run_clean CARGO_TARGET_DIR="$target" MACOSX_DEPLOYMENT_TARGET=14.0 ISOCAST_BUILD_VERSION="$build_version" \
        CARGO_TARGET_AARCH64_APPLE_DARWIN_RUSTFLAGS="$target_rustflags" \
        nice -n 10 cargo build --locked --profile dist-cli --target aarch64-apple-darwin \
        -p isocast-cli --bin isocast
fi
binary_dir="$target/aarch64-apple-darwin/dist"
cli_binary_dir="$target/aarch64-apple-darwin/dist-cli"
# Archive each .dSYM that rustc's dsymutil produced (split-debuginfo = "packed"
# deletes .rcgu.o files afterwards, so re-running dsymutil would drop line
# tables). Cargo uplifts <bin>.dSYM as a symlink into deps/ with a hashed inner
# DWARF filename (rust-lang/cargo#13365), so copy the resolved bundle and rename
# the DWARF file to the shipped executable name, then strip the copy with
# Apple's strip before codesign (-u -r keeps undefined imports and dynamically
# referenced symbols, preserving LC_UUID, unwind tables and ObjC metadata).
stage_binary() {
    local src="$1" dest="$2" name dsym
    name="$(basename "$dest")"
    dsym="$dsym_dir/$name.dSYM"
    run cp "$src" "$dest"
    run "$py" -c 'import plistlib,re,shutil,subprocess,sys
from pathlib import Path
src,dest,dsym,name=Path(sys.argv[1]),Path(sys.argv[2]),Path(sys.argv[3]),sys.argv[4]
src_dsym=Path(f"{src}.dSYM")
if not src_dsym.is_dir():
    sys.exit(f"missing {src_dsym}; expected dsymutil output from split-debuginfo = packed")
shutil.copytree(src_dsym.resolve(strict=True),dsym,symlinks=False)
dwarf_dir=dsym/"Contents/Resources/DWARF"
if not dwarf_dir.is_dir():
    sys.exit(f"missing DWARF directory in {dsym}")
entries=[p for p in dwarf_dir.iterdir() if p.is_file()]
if len(entries)!=1:
    sys.exit(f"expected one DWARF file in {dwarf_dir}, found {[p.name for p in entries]}")
dwarf=dwarf_dir/name
if entries[0]!=dwarf:
    entries[0].rename(dwarf)
info=dsym/"Contents/Info.plist"
if info.is_file():
    p=plistlib.loads(info.read_bytes())
    p["CFBundleIdentifier"]="com.apple.xcode.dsym."+re.sub(r"[^A-Za-z0-9.-]+","-",name)
    info.write_bytes(plistlib.dumps(p))
load=subprocess.check_output(["xcrun","otool","-l",str(dwarf)],text=True)
m=re.search(r"^\s*sectname __debug_line\n\s*segname __DWARF\n\s*addr 0x[0-9a-fA-F]+\n\s*size 0x([0-9a-fA-F]+)",load,re.M)
if not m or int(m.group(1),16)==0:
    sys.exit(f"{dwarf} has no non-empty __DWARF.__debug_line section")
def uuid(path):
    out=subprocess.check_output(["xcrun","dwarfdump","--uuid",str(path)],text=True)
    found=re.findall(r"^UUID:\s+([0-9A-Fa-f-]+)\s+\(arm64\)\s",out,re.M)
    if len(found)!=1:
        sys.exit(f"expected one arm64 LC_UUID for {path}, got: {out.strip()}")
    return found[0].upper()
u_bin,u_dsym=uuid(dest),uuid(dwarf)
if u_bin!=u_dsym:
    sys.exit(f"LC_UUID mismatch before strip: {dest} ({u_bin}) vs {dwarf} ({u_dsym})")
print(f"archived {dsym} (UUID {u_dsym}, __debug_line {int(m.group(1),16)} bytes)")' \
        "$src" "$dest" "$dsym" "$name"
    run xcrun strip -u -r -no_code_signature_warning "$dest"
    if [ "$dry_run" = 0 ]; then
        printf 'release: stripped %s: %s -> %s bytes\n' \
            "$name" "$(wc -c <"$src" | tr -d '[:space:]')" "$(wc -c <"$dest" | tr -d '[:space:]')"
    fi
}
# Blood produces stripped binaries without Cargo dSYMs. Keep the installed
# names stable for the launcher, camera extension and update framework.
stage_target() {
    local name="$1" dest="$2" commit
    case "$name" in
        isocast) stage_binary "$cli_binary_dir/$name" "$dest" ;;
        isocast-rune|isocastd) stage_binary "$binary_dir/$name" "$dest" ;;
        isocast-ui-blood|isocastd-blood|isocast-ctl)
            local tracks=(--only "${name%-blood}")
            if [ "$name" = isocast-ctl ]; then tracks=(--only ctl); fi
            if [ "$name" = isocastd-blood ]; then tracks+=(--only isocast-browser --only isocast-vst3); fi
            if [ "$dry_run" = 1 ]; then
                commit=0000000000000000000000000000000000000000
            else
                commit="$(git rev-parse HEAD)"
            fi
            run_clean MACOSX_DEPLOYMENT_TARGET=14.4 BLOOD="$root/scripts/b" PYTHON="$py" \
                ISOCAST_BUILD_VERSION="$build_version" ISOCAST_BUILD_COMMIT="$commit" ISOCAST_RELEASE_BUILD=1 \
                "$root/blood/build-all.sh" "${tracks[@]}" --check --out "$output/work/blood"
            run mv "$output/work/blood/$name" "$dest"
            ;;
    esac
}
stage_target "$app_target" "$app/Contents/MacOS/$app_executable"
stage_target "$cli_target" "$app/Contents/MacOS/isocast"
if [ "$engine_target" = isocastd ]; then
    stage_binary "$binary_dir/isocast-vst3" "$app/Contents/MacOS/isocast-vst3"
fi
stage_target "$engine_target" "$engine/Contents/MacOS/$engine_executable"
if [ "$engine_target" = isocastd-blood ]; then
    if [ "${ISOCAST_RELEASE_PAYLOAD:-}" = blood ] && [ "$dry_run" != 1 ]; then
        "$engine/Contents/MacOS/$engine_executable" --build-identity | "$py" -c '
import json, sys
identity = json.load(sys.stdin)
if identity["version"] != sys.argv[2] or identity["commit"] != sys.argv[1] or identity["provenance"] != "release":
    sys.exit(f"Incorrect macOS build identity: {identity}")' "$(git rev-parse HEAD)" "$version"
    fi
    run mkdir -p "$engine/Contents/Helpers"
    run mv "$output/work/blood/isocast-browser" "$browser"
    run mv "$output/work/blood/isocast-vst3" "$app/Contents/MacOS/isocast-vst3"
fi
if [ "$blood_bundle" = 1 ]; then
    # build-all strips and ad-hoc signs its own outputs. Never run a compiler
    # in --sign-only, and never pass these through Cargo's dSYM staging.
    if [ "$dry_run" = 1 ]; then
        companion_commit=0000000000000000000000000000000000000000
    else
        companion_commit="$(git rev-parse HEAD)"
    fi
    run_clean MACOSX_DEPLOYMENT_TARGET=14.4 BLOOD="$root/scripts/b" PYTHON="$py" \
        ISOCAST_BUILD_VERSION="$build_version" ISOCAST_BUILD_COMMIT="$companion_commit" ISOCAST_RELEASE_BUILD=1 \
        "$root/blood/build-all.sh" --only log-relay --only projector --only mcp --only isocast-run \
        --check --out "$output/work/companions"
    for bin in "${companions[@]}"; do
        run mv "$output/work/companions/${bin##*/}" "$bin"
    done
fi
# The CMIO camera extension (camera-extension/), embedded in the engine helper
# that activates it (OSSystemExtensionRequest on the first Start).
run_clean MACOSX_DEPLOYMENT_TARGET=14.0 sh scripts/build-camera-extension.sh "$camera_work"
run ditto "$camera_work/$camera_id.systemextension" "$extension"
run "$py" -c 'import plistlib,sys
from pathlib import Path
app,engine,version,executable,build_version,bundle_id,feed,key,engine_executable,lsenv,ui,daemon,cli=sys.argv[1:]
# A 14.4-only engine also raises the outer minimum: older Macs must not
# be offered an app that cannot start its bundled engine.
engine_min="14.4" if daemon=="isocastd-blood" else "14.0"
app_min="14.4" if ui=="isocast-ui-blood" or cli=="isocast-ctl" else engine_min
usage={"NSCameraUsageDescription":"Isocast records cameras and capture cards into your scenes and recordings.",
       "NSMicrophoneUsageDescription":"Isocast records microphones and audio interfaces into your scenes and recordings.",
       "NSScreenCaptureUsageDescription":"Isocast captures the displays, windows and desktop audio you select for scenes and recordings.",
       # System Audio Recording (process taps, macOS 14.2+; #33): asked for
       # under the outer app, which macOS attributes the engine to.
       "NSAudioCaptureUsageDescription":"Isocast records the system or app audio you choose for your scenes and recordings.",
       # Without it macOS keeps the engine off the local network with no
       # prompt: a LAN RTMP server fails with "No route to host" (#57).
       "NSLocalNetworkUsageDescription":"Isocast streams to servers on your local network, such as an RTMP server on another computer.",
       # Remote engines advertise and browse this DNS-SD type (decision 11
       # of docs/remote-engines.md), declared as Local Network privacy asks.
       "NSBonjourServices":["_isocast._tcp"]}
for source,dest,identifier,name,binary in [
    ("crates/isocast-rune/Info.plist",app,bundle_id,"Isocast",executable),
    ("crates/isocast-daemon/Info.plist",engine,"dev.isocast.isocastd","Isocast Engine",engine_executable)]:
    p=plistlib.loads(Path(source).read_bytes())
    p.update(usage)
    p.update(CFBundleIdentifier=identifier,CFBundleName=name,CFBundleDisplayName=name,
             CFBundleExecutable=binary,CFBundleShortVersionString=version,CFBundleVersion=build_version,
             LSMinimumSystemVersion=app_min if dest==app else engine_min,LSArchitecturePriority=["arm64"])
    if dest==app and key:
        # Sparkle (src/update.rs): a daily check, asking before every install
        # (no silent install-on-quit), EdDSA-verified archive and feed.
        p.update(SUFeedURL=feed,SUPublicEDKey=key,SUEnableAutomaticChecks=True,
                 SUScheduledCheckInterval=86400,SUAllowsAutomaticUpdates=False,
                 SUAutomaticallyUpdate=False,SUVerifyUpdateBeforeExtraction=True,
                 SURequireSignedFeed=True)
    if dest==app and lsenv:
        p["LSEnvironment"]=dict(line.split("=",1) for line in lsenv.splitlines() if "=" in line)
    Path(dest,"Contents/Info.plist").write_bytes(plistlib.dumps(p))
# The camera extension shares the engine'"'"'s versions (sysextd replaces an
# activated extension when a newer build asks).
ext=Path(engine,"Contents/Library/SystemExtensions/dev.isocast.isocastd.camera.systemextension/Contents/Info.plist")
p=plistlib.loads(ext.read_bytes())
p.update(CFBundleShortVersionString=version,CFBundleVersion=build_version)
ext.write_bytes(plistlib.dumps(p))' "$app" "$engine" "$version" "$app_executable" "$build_version" "$bundle_id" "$feed_url" "$sparkle_key" \
    "$engine_executable" "${update_test:+${ISOCAST_UPDATE_TEST_ENV:-}}" "$app_target" "$engine_target" "$cli_target"
run xcrun actool "$root/assets/Isocast.icon" --compile "$app/Contents/Resources" \
    --platform macosx --minimum-deployment-target 14.0 --app-icon Isocast \
    --output-partial-info-plist "$output/work/icon.plist"
run ditto "$app/Contents/Resources" "$engine/Contents/Resources"
if [ "$app_target" = isocast-ui-blood ] || [ "$engine_target" = isocastd-blood ]; then
    run mkdir -p "$app/Contents/Resources/fonts"
    run cp assets/fonts/*.ttf assets/fonts/LICENSE-* "$app/Contents/Resources/fonts/"
fi
run cp docs/install.md "$app/Contents/Resources/INSTALL.md"
run cp LICENSE-MIT LICENSE-APACHE THIRD_PARTY_NOTICES "$app/Contents/Resources/"
if [ -n "$sparkle_key" ]; then
    run_clean scripts/sparkle/sparkle.sh embed "$app"
fi
else
    # --sign-only: reuse the exact build_version baked into the unsigned app
    # and verify its plist matches this checkout's version, target and bundle id.
    if [ "$dry_run" = 1 ] && [ ! -f "$app/Contents/Info.plist" ]; then
        build_version="${ISOCAST_BUILD_VERSION:-$(date +%s)}"
    else
        build_version="$("$py" -c 'import plistlib,re,sys
from pathlib import Path
p=plistlib.loads(Path(sys.argv[1]).read_bytes())
version,exe,bid=sys.argv[2],sys.argv[3],sys.argv[4]
got_v,got_e,got_b=p.get("CFBundleShortVersionString"),p.get("CFBundleExecutable"),p.get("CFBundleIdentifier")
if got_v!=version:
    sys.exit(f"unsigned app version {got_v!r} != {version!r}")
if got_e!=exe:
    sys.exit(f"unsigned app executable {got_e!r} != {exe!r}")
if got_b!=bid:
    sys.exit(f"unsigned app bundle id {got_b!r} != {bid!r}")
bv=str(p.get("CFBundleVersion",""))
if not re.fullmatch(r"[0-9]+",bv):
    sys.exit(f"unsigned app CFBundleVersion is not numeric: {bv!r}")
print(bv)' "$app/Contents/Info.plist" "$version" "$app_executable" "$bundle_id")"
    fi
fi

# The unsigned archive carries work/ across jobs. Check both the build's
# selection and the actual payload before signing anything.
run "$py" -c 'import re,subprocess,sys
from pathlib import Path
bundle,sign_only,output,ui,daemon,cli,browser=sys.argv[1:8]
app=Path(output)/"Isocast.app"
saved=Path(output)/"work/blood-bundle"
selection=bundle
if ui=="isocast-ui-blood" or daemon=="isocastd-blood":
    selection+=f" {ui} {daemon}"
if cli=="isocast-ctl":
    selection+=f" {cli}"
if sign_only=="1":
    if saved.is_symlink() or not saved.is_file() or saved.read_text().strip()!=selection:
        sys.exit("ISOCAST_BLOOD_BUNDLE, ISOCAST_APP_TARGET, ISOCAST_ENGINE_TARGET and ISOCAST_CLI_TARGET must match --build-only")

def regular(p):
    if any(q.is_symlink() for q in (p,*p.parents) if q.is_relative_to(app)):
        sys.exit(f"bundle path must not be a symlink: {p}")

def check_blood(p):
    regular(p)
    if not p.is_file() or not (p.stat().st_mode & 0o111):
        sys.exit(f"missing executable: {p}")
    def read(*args):
        return subprocess.check_output([*args,str(p)],text=True)
    if read("lipo","-archs").strip()!="arm64":
        sys.exit(f"expected an arm64 executable: {p}")
    if re.findall(r"^\s*minos\s+(\S+)",read("otool","-l"),re.M)!=["14.4"]:
        sys.exit(f"expected macOS 14.4 deployment target: {p}")
    if re.search(r"___(?:getdirentries64|ulock_)",read("nm","-u")):
        sys.exit(f"unexpected private import: {p}")

for name in sys.argv[8:]:
    p=Path(name)
    if bundle=="1":
        check_blood(p)
    else:
        regular(p)
        if p.exists():
            sys.exit(f"unexpected companion: {p}; check ISOCAST_BLOOD_BUNDLE")
if ui=="isocast-ui-blood":
    check_blood(app/"Contents/MacOS/isocast-ui")
if ui=="isocast-ui-blood" or daemon=="isocastd-blood":
    for src in Path("assets/fonts").glob("*.ttf"):
        dst=app/"Contents/Resources/fonts"/src.name
        regular(dst)
        if not dst.is_file() or dst.read_bytes()!=src.read_bytes():
            sys.exit(f"missing or changed bundled font: {dst}")
if cli=="isocast-ctl":
    check_blood(app/"Contents/MacOS/isocast")
regular(Path(browser))
if daemon=="isocastd-blood":
    check_blood(app/"Contents/Helpers/Isocast Engine.app/Contents/MacOS/Isocast Engine")
    check_blood(Path(browser))
    check_blood(app/"Contents/MacOS/isocast-vst3")
elif Path(browser).exists():
    sys.exit(f"unexpected browser helper: {browser}; check ISOCAST_ENGINE_TARGET")
if sign_only=="0":
    saved.write_text(selection+"\n")' "$blood_bundle" "$sign_only" "$output" "$app_target" "$engine_target" \
    "$cli_target" "$browser" "${companions[@]}"

# Check every shipped Mach-O: arm64 only, and no Homebrew/build-machine dylibs.
run "$py" -c 'import subprocess,sys
from pathlib import Path
for p in Path(sys.argv[1]).rglob("*"):
    if not p.is_file() or p.read_bytes()[:4] != b"\xcf\xfa\xed\xfe": continue
    assert subprocess.check_output(["lipo","-archs",str(p)],text=True).strip()=="arm64",p
    lines=subprocess.check_output(["otool","-L",str(p)],text=True).splitlines()[1:]
    own=subprocess.check_output(["otool","-D",str(p)],text=True).splitlines()[1:]
    for line in lines:
        dep=line.strip().split(" (",1)[0]
        assert dep in own or dep.startswith(("/System/Library/", "/usr/lib/")), (p,dep)
    print("verified arm64 and system-only dependencies:",p)' "$app"

if [ "$do_sign" = 0 ]; then
    echo "release: prepared unsigned artifacts: $output"
    echo "Next: scripts/release.sh --sign-only --output '$output'"
    exit 0
fi

sign() {
    # A first Developer ID use can ask Ryan to unlock/allow the key. Do not
    # hang a build indefinitely or attempt to answer that security prompt.
    run "$py" -c 'import subprocess,sys
try: subprocess.run(sys.argv[1:],check=True,timeout=90)
except subprocess.TimeoutExpired:
    sys.exit("codesign waited 90s: approve the login-keychain prompt, then retry the printed signing command. No password was read or stored.")' codesign "$@"
}
# Both combined and sign-only builds must validate the actual app before
# the first codesign invocation. Ad-hoc builds have no updater.
if [ "$dry_run" = 0 ] || [ -f "$app/Contents/Info.plist" ]; then
    "$py" -c 'import plistlib,runpy,sys
from pathlib import Path
check=runpy.run_path("scripts/release-finalize.py")["check_update_policy"]
try: check(plistlib.loads(Path(sys.argv[1]).read_bytes()),sys.argv[2],sys.argv[3])
except ValueError as error: sys.exit(f"release: {error}")' \
        "$app/Contents/Info.plist" "$feed_url" "$sparkle_key"
fi

if [ "$ad_hoc" = 1 ]; then
    sign_args=(--force --sign - --timestamp=none --options runtime)
else
    sign_args=(--force --sign "$identity" --keychain "$keychain" --timestamp --options runtime)
fi
# Inside out. The CLI gets hardened runtime with no entitlements: `isocast
# record` launches an isolated Isocast Engine.app with TCC responsibility
# disclaimed (no in-process engine, Wasmtime or capture devices), QuickJS-NG is
# an interpreter with no JIT, and remote client keys use the file-based login
# Keychain with no access group. The app gets camera and audio-input only: macOS
# attributes the bundled engine's device access to Isocast.app, and denies it
# silently (no prompt) if the app lacks them (0.0.2, GitHub #50).
# Sparkle's helpers as its docs sign them: hardened runtime, no entitlements,
# no --deep (the app's signature then seals the framework).
if [ -n "$sparkle_key" ]; then
    sparkle="$app/Contents/Frameworks/Sparkle.framework"
    sign "${sign_args[@]}" "$sparkle/Versions/B/Autoupdate"
    sign "${sign_args[@]}" "$sparkle/Versions/B/Updater.app"
    sign "${sign_args[@]}" "$sparkle"
fi
# Sign nested code before its containing bundle, including the engine sibling.
if [ "$engine_target" = isocastd-blood ]; then
    sign "${sign_args[@]}" "$browser"
fi
if [ "$blood_bundle" = 1 ]; then
    for bin in "${companions[@]}"; do
        sign "${sign_args[@]}" "$bin"
    done
fi
# The camera extension, then the engine that contains it. Developer ID: each
# gets its Developer ID profile and the id/team entitlements it grants;
# ad-hoc: no profiles and no restricted entitlements (never activatable).
# Neither templates nor generated signing inputs belong to the unsigned archive.
signing_inputs="$output/signing-inputs"
if [ "$dry_run" = 0 ]; then
    signing_inputs="$(mktemp -d "${TMPDIR:-/tmp}/isocast-entitlements.XXXXXXXX")"
    trap 'rm -rf "$signing_inputs"' EXIT
fi
run "$py" scripts/vcam-package.py release-entitlements "$root/camera-extension/Camera.entitlements" \
    "$signing_inputs/camera.entitlements" "$camera_id" ${ad_hoc_flag:+"$ad_hoc_flag"}
run "$py" scripts/vcam-package.py release-entitlements "$entitlements" \
    "$signing_inputs/engine.entitlements" dev.isocast.isocastd ${ad_hoc_flag:+"$ad_hoc_flag"}
if [ "$ad_hoc" = 0 ]; then
    run cp "$camera_profile" "$extension/Contents/embedded.provisionprofile"
    run cp "$engine_profile" "$engine/Contents/embedded.provisionprofile"
    # Browser-downloaded profiles can carry com.apple.quarantine; keep it off
    # the bundle copies without touching the source files.
    if [ "$dry_run" = 0 ]; then
        xattr -d com.apple.quarantine \
            "$extension/Contents/embedded.provisionprofile" \
            "$engine/Contents/embedded.provisionprofile" 2>/dev/null || true
    fi
fi
sign "${sign_args[@]}" --entitlements "$signing_inputs/camera.entitlements" "$extension"
sign "${sign_args[@]}" --entitlements "$signing_inputs/engine.entitlements" "$engine"
sign "${sign_args[@]}" "$app/Contents/MacOS/isocast"
sign "${sign_args[@]}" --entitlements "$vst3_entitlements" "$app/Contents/MacOS/isocast-vst3"
sign "${sign_args[@]}" --entitlements "$app_entitlements" "$app"
run codesign --verify --deep --strict --verbose=2 "$app"

verify_app
# Designed window (scripts/dmg/settings.py): the app beside an Applications link.
run_clean scripts/dmg/make-dmg.sh "$app" "Isocast $version" "$dmg"
if [ "$ad_hoc" = 1 ]; then
    sign --force --sign - --timestamp=none "$dmg"
else
    sign --force --sign "$identity" --keychain "$keychain" --timestamp "$dmg"
fi
verify_dmg
# This is the prepared-file hash; finalization writes a new one after stapling.
run bash -c 'cd "$1" && shasum -a 256 "$2" > "$2.sha256" && shasum -a 256 -c "$2.sha256"' \
    bash "$output" "$(basename "$dmg")"
mode=developer-id
if [ "$ad_hoc" = 1 ]; then mode=ad-hoc; fi
if [ -n "$update_test" ]; then mode=update-test; fi
run "$py" -c 'import hashlib,json,plistlib,subprocess,sys
from pathlib import Path
w=Path(sys.argv[1]); app=w/"Isocast.app"; target=sys.argv[4]
executable=plistlib.loads((app/"Contents/Info.plist").read_bytes())["CFBundleExecutable"]
engine="Contents/Helpers/Isocast Engine.app/Contents"
camera=f"{engine}/Library/SystemExtensions/dev.isocast.isocastd.camera.systemextension/Contents"
paths=[f"Contents/MacOS/{executable}","Contents/MacOS/isocast","Contents/MacOS/isocast-vst3","Contents/Info.plist",
       f"{engine}/MacOS/{sys.argv[9]}",f"{engine}/Info.plist",
       f"{camera}/MacOS/IsocastCamera",f"{camera}/Info.plist"]
if sys.argv[3]!="ad-hoc": paths+=[f"{engine}/embedded.provisionprofile",f"{camera}/embedded.provisionprofile"]
if sys.argv[11]=="isocastd-blood":
    paths.append(f"{engine}/Helpers/isocast-browser")
if sys.argv[10]=="1":
    paths.extend(str(Path(p).relative_to(app)) for p in sys.argv[13:])
if target=="isocast-ui-blood" or sys.argv[11]=="isocastd-blood":
    paths.extend(str(p.relative_to(app)) for p in sorted((app/"Contents/Resources/fonts").glob("*.ttf")))
hashes={p:hashlib.sha256((app/p).read_bytes()).hexdigest() for p in paths}
r=dict(schema=1,version=sys.argv[2],signing=sys.argv[3],app_target=target,
       build_version=sys.argv[5],source_commit=subprocess.check_output(["git","rev-parse","HEAD"],text=True).strip(),
       app_files=hashes,dmg_sha256=hashlib.sha256(Path(sys.argv[6]).read_bytes()).hexdigest())
if sys.argv[11]!="isocastd": r["engine_target"]=sys.argv[11]
if sys.argv[12]!="isocast": r["cli_target"]=sys.argv[12]
if sys.argv[7]: r["sparkle"]=dict(feed=sys.argv[7],public_key=sys.argv[8])
(w/"release.json").write_text(json.dumps(r,indent=2)+"\n")' \
    "$output" "$version" "$mode" "$app_target" "$build_version" "$dmg" "${sparkle_key:+$feed_url}" "$sparkle_key" \
    "$engine_executable" "$blood_bundle" "$engine_target" "$cli_target" "${companions[@]}"
if [ "$ad_hoc" = 0 ]; then
    run "$py" -c 'import subprocess,sys
for args in [["--type","execute",sys.argv[1]],["--type","open","--context","context:primary-signature",sys.argv[2]]]:
    p=subprocess.run(["spctl","--assess","--verbose=2",*args],capture_output=True,text=True,timeout=60)
    print(p.stdout+p.stderr,end="")
    if p.returncode and not (p.returncode==3 and "source=Unnotarized Developer ID" in p.stderr):
        sys.exit("Unexpected Gatekeeper assessment failure")
    print("Prepared Developer ID artifact; notarization is a separate step.")' "$app" "$dmg"
fi
echo "release: prepared $mode artifacts: $output"
echo "Next, after testing: scripts/release.sh --notarize --draft-release --output '$output'"
