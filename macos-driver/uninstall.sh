#!/bin/sh
# This Source Code Form is subject to the terms of the Mozilla Public
# License, v. 2.0. If a copy of the MPL was not distributed with this
# file, You can obtain one at https://mozilla.org/MPL/2.0/.
# Removes the Paradiso sound card plug-in (and any copy install.sh left
# half made). Run as root:
#   sudo /full/path/to/macos-driver/uninstall.sh
set -e
HERE="$(cd "$(/usr/bin/dirname "$0")" && pwd)"
if [ "$(/usr/bin/id -u)" -ne 0 ]; then
    echo "uninstall.sh must run as root: sudo $HERE/uninstall.sh" >&2
    exit 1
fi
echo "This restarts Core Audio: all sound on this Mac stops for a moment."
/bin/rm -rf /Library/Audio/Plug-Ins/HAL/Paradiso.driver /Library/Audio/Plug-Ins/HAL/.Paradiso.driver.new
/usr/bin/killall coreaudiod || true
echo "removed /Library/Audio/Plug-Ins/HAL/Paradiso.driver"
