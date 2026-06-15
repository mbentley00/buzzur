#!/usr/bin/env bash
# Build (and optionally bundle/sign) Buzzur on macOS.
#
# Buzzur cannot be cross-compiled from Windows — macOS needs Apple's SDK and
# frameworks (IOKit for HID, CoreAudio for sound), which only exist on a Mac.
# Run this ON a Mac. Prerequisites:
#   1. Xcode command line tools:   xcode-select --install
#   2. Rust:                        https://rustup.rs
#
# Result: target/release/buzzur (a runnable binary). With --bundle it also
# produces a double-clickable Buzzur.app via cargo-bundle.
set -euo pipefail
cd "$(dirname "$0")"

echo "==> Building a universal (Intel + Apple Silicon) release binary"
rustup target add x86_64-apple-darwin aarch64-apple-darwin
cargo build --release --target x86_64-apple-darwin
cargo build --release --target aarch64-apple-darwin
mkdir -p target/release
lipo -create -output target/release/buzzur \
    target/x86_64-apple-darwin/release/buzzur \
    target/aarch64-apple-darwin/release/buzzur
echo "==> Built: target/release/buzzur"
lipo -info target/release/buzzur

if [[ "${1:-}" == "--bundle" ]]; then
    echo "==> Bundling Buzzur.app"
    cargo install cargo-bundle >/dev/null 2>&1 || true
    cargo bundle --release
    echo "==> See target/release/bundle/osx/Buzzur.app"
    echo
    echo "To sign & notarize for distribution (needs an Apple Developer ID):"
    echo "  codesign --deep --force --options runtime \\"
    echo "      --sign \"Developer ID Application: Your Name (TEAMID)\" \\"
    echo "      target/release/bundle/osx/Buzzur.app"
    echo "  xcrun notarytool submit Buzzur.app.zip --apple-id ... --wait"
    echo "  xcrun stapler staple target/release/bundle/osx/Buzzur.app"
fi
