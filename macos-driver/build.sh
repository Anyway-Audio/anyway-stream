#!/bin/sh
# This Source Code Form is subject to the terms of the Mozilla Public
# License, v. 2.0. If a copy of the MPL was not distributed with this
# file, You can obtain one at https://mozilla.org/MPL/2.0/.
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
