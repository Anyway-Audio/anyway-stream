#!/bin/sh
# This Source Code Form is subject to the terms of the Mozilla Public
# License, v. 2.0. If a copy of the MPL was not distributed with this
# file, You can obtain one at https://mozilla.org/MPL/2.0/.
# Installs build/Paradiso.driver into the system plug-in folder. Run as root:
#   sudo /full/path/to/macos-driver/install.sh
# Build first with build.sh; this script builds nothing.
set -e
if [ "$(id -u)" -ne 0 ]; then
    echo "install.sh must run as root: sudo $0" >&2
    exit 1
fi
HERE="$(cd "$(dirname "$0")" && pwd)"
SRC="$HERE/build/Paradiso.driver"
DEST=/Library/Audio/Plug-Ins/HAL
if [ ! -d "$SRC" ]; then
    echo "$SRC does not exist: run $HERE/build.sh first" >&2
    exit 1
fi
echo "This restarts Core Audio: all sound on this Mac stops for a moment."
rm -rf "$DEST/ParadisoSpike.driver" "$DEST/Paradiso.driver"
mkdir -p "$DEST"
cp -R "$SRC" "$DEST/Paradiso.driver"
chown -R root:wheel "$DEST/Paradiso.driver"
killall coreaudiod || true
echo "installed $DEST/Paradiso.driver"
