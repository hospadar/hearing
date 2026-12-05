#!/usr/bin/env bash
# Builds the Rust core for iOS, packages it as HearingCore.xcframework and
# generates the Xcode project. Safe to re-run: every output is rebuilt or replaced.
#
# Usage: scripts/build-ios.sh
set -euo pipefail

# Resolve paths relative to the repo root so the script works from any directory.
ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
IOS_DIR="$ROOT/apps/ios"
HEADERS="$ROOT/crates/hearing-ffi/include"
XCFRAMEWORK="$IOS_DIR/Frameworks/HearingCore.xcframework"
LIB_NAME="libhearing_ffi.a"
DEVICE_TARGET="aarch64-apple-ios"
SIM_TARGET="aarch64-apple-ios-sim"

# Match the app's deployment target so the linker does not warn that the Rust
# objects were built for a newer iOS than the app.
export IPHONEOS_DEPLOYMENT_TARGET=17.0

die() {
    echo "error: $*" >&2
    exit 1
}

# --- Check every prerequisite up front, so a missing tool fails in seconds rather
# --- than after a long cargo build.

# cargo and rustup build the Rust static library.
command -v cargo >/dev/null 2>&1 || die "cargo not found. Install Rust from https://rustup.rs"
command -v rustup >/dev/null 2>&1 || die "rustup not found. Install Rust from https://rustup.rs"

# Both iOS targets must be installed in the active toolchain.
installed_targets="$(rustup target list --installed)"
for target in "$DEVICE_TARGET" "$SIM_TARGET"; do
    if ! grep -qx "$target" <<<"$installed_targets"; then
        die "Rust target '$target' is not installed. Run: rustup target add $DEVICE_TARGET $SIM_TARGET"
    fi
done

# xcodebuild (full Xcode, not just the Command Line Tools) creates the xcframework
# and provides the iOS SDK that cargo links against.
if ! xcodebuild -version >/dev/null 2>&1; then
    die "xcodebuild is not usable. Install Xcode from the App Store, then run:
  sudo xcode-select -s /Applications/Xcode.app/Contents/Developer
(The Command Line Tools alone cannot build for iOS.)"
fi

# `xcodebuild -version` succeeds even when the Xcode license has not been accepted,
# but every real build step then fails (exit 69) - previously only after the long
# cargo builds. Ask xcodebuild directly; exit 0 means the license is accepted.
if ! license_out="$(xcodebuild -license check 2>&1)"; then
    die "the Xcode license has not been accepted for $(xcode-select -p 2>/dev/null || echo 'the selected Xcode').
  xcodebuild says: ${license_out}
An administrator must run once:  sudo xcodebuild -license accept
(Without admin rights this cannot be fixed locally; use the GitHub Actions build instead.)"
fi

# cargo links the Rust objects against the iOS SDKs and xcodebuild packages them,
# so both the device and the simulator SDK must be present in the selected Xcode.
for sdk in iphoneos iphonesimulator; do
    if ! sdk_out="$(xcrun --sdk "$sdk" --show-sdk-path 2>&1)" || [[ ! -d "$sdk_out" ]]; then
        die "the '$sdk' SDK is not available in the selected Xcode ($(xcode-select -p 2>/dev/null || echo '?')).
  xcrun says: ${sdk_out}
Install the iOS platform in Xcode > Settings > Components (or: xcodebuild -downloadPlatform iOS),
or select a full Xcode with: sudo xcode-select -s /Applications/Xcode.app/Contents/Developer"
    fi
done

# xcodegen turns apps/ios/project.yml into Hearing.xcodeproj.
command -v xcodegen >/dev/null 2>&1 || die "xcodegen not found. Install it with: brew install xcodegen"

# The C header is the contract with the Rust core; without it nothing can link.
[[ -f "$HEADERS/hearing.h" ]] || die "missing $HEADERS/hearing.h"

# --- Build the static library for a physical iPhone and for the arm64 simulator,
# --- in release mode (debug Rust is far too slow for the audio thread).
for target in "$DEVICE_TARGET" "$SIM_TARGET"; do
    echo "==> cargo build --release -p hearing-ffi --target $target"
    cargo build --manifest-path "$ROOT/Cargo.toml" --release -p hearing-ffi --target "$target"
    lib="$ROOT/target/$target/release/$LIB_NAME"
    [[ -f "$lib" ]] || die "cargo finished but $lib was not produced (is crate-type = [\"staticlib\"] set in crates/hearing-ffi/Cargo.toml?)"
done

# --- Package both slices plus the header into one xcframework. xcodebuild refuses
# --- to overwrite an existing one, so remove the old copy first.
echo "==> xcodebuild -create-xcframework -> $XCFRAMEWORK"
rm -rf "$XCFRAMEWORK"
mkdir -p "$(dirname "$XCFRAMEWORK")"
xcodebuild -create-xcframework \
    -library "$ROOT/target/$DEVICE_TARGET/release/$LIB_NAME" -headers "$HEADERS" \
    -library "$ROOT/target/$SIM_TARGET/release/$LIB_NAME" -headers "$HEADERS" \
    -output "$XCFRAMEWORK"

# --- Generate Hearing.xcodeproj (and Info.plist) from project.yml.
echo "==> xcodegen generate"
(cd "$IOS_DIR" && xcodegen generate --spec project.yml)

echo
echo "Done. Open $IOS_DIR/Hearing.xcodeproj, set your signing team, and run on an iPhone."
