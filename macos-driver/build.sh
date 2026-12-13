#!/bin/sh
# Builds the card plug-in and assembles build/Paradiso.driver (ad-hoc signed).
set -e
cd "$(dirname "$0")"
cargo build --release -p paradiso-card-plugin
B=build/Paradiso.driver
rm -rf build
mkdir -p "$B/Contents/MacOS"
cp Info.plist "$B/Contents/Info.plist"
cp target/release/libparadiso_card_plugin.dylib "$B/Contents/MacOS/Paradiso"
codesign --force --sign - "$B"
codesign --verify --verbose "$B"
echo "built $PWD/$B"
