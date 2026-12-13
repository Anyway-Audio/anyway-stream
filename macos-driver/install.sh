#!/bin/sh
# This Source Code Form is subject to the terms of the Mozilla Public
# License, v. 2.0. If a copy of the MPL was not distributed with this
# file, You can obtain one at https://mozilla.org/MPL/2.0/.
# Installs build/Paradiso.driver into the system plug-in folder. Run as root:
#   sudo /full/path/to/macos-driver/install.sh
# Build first with build.sh; this script builds nothing.
#
# The new bundle is copied in under a temporary name first; only once that
# copy is whole and owned by root does the old driver go and the new one
# take its name. A failed copy leaves the old driver in place.
set -e
HERE="$(cd "$(/usr/bin/dirname "$0")" && pwd)"
SRC="$HERE/build/Paradiso.driver"
if [ -L "$SRC" ]; then
    echo "$SRC is a symbolic link: refusing to install it; run $HERE/build.sh" >&2
    exit 1
fi
if [ ! -d "$SRC" ]; then
    echo "$SRC does not exist: run $HERE/build.sh first" >&2
    exit 1
fi
# cp -R copies a symbolic link inside the bundle as a link: one pointing
# into a folder a user can write would load that user's code into Core
# Audio's driver helper. Checked before the root check, so it can be tried
# without root. A find that fails (a folder it cannot read) has not looked
# everywhere: that refuses too, rather than pass on what it printed.
if ! LINKS="$(/usr/bin/find "$SRC" -type l)"; then
    echo "could not look through all of $SRC for symbolic links: refusing to install it" >&2
    exit 1
fi
if [ -n "$LINKS" ]; then
    echo "$SRC holds symbolic links: refusing to install it; run $HERE/build.sh" >&2
    echo "$LINKS" >&2
    exit 1
fi
if [ "$(/usr/bin/id -u)" -ne 0 ]; then
    echo "install.sh must run as root: sudo $HERE/install.sh" >&2
    exit 1
fi
echo "This restarts Core Audio: all sound on this Mac stops for a moment."
/bin/mkdir -p /Library/Audio/Plug-Ins/HAL
/bin/rm -rf /Library/Audio/Plug-Ins/HAL/.Paradiso.driver.new
/bin/cp -R "$SRC" /Library/Audio/Plug-Ins/HAL/.Paradiso.driver.new
# The bundle could have changed between the check and the copy: the copy
# itself (and the top of it) must hold no symbolic link either, and a find
# that fails on it refuses as one that finds a link does.
if [ -L /Library/Audio/Plug-Ins/HAL/.Paradiso.driver.new ] ||
    ! COPIED_LINKS="$(/usr/bin/find /Library/Audio/Plug-Ins/HAL/.Paradiso.driver.new -type l)" ||
    [ -n "$COPIED_LINKS" ]; then
    # Removes the links themselves, not what they point at.
    /bin/rm -rf /Library/Audio/Plug-Ins/HAL/.Paradiso.driver.new
    echo "the copy holds symbolic links, or could not be looked through: refusing to install; nothing else changed" >&2
    exit 1
fi
/usr/sbin/chown -R root:wheel /Library/Audio/Plug-Ins/HAL/.Paradiso.driver.new
/bin/rm -rf /Library/Audio/Plug-Ins/HAL/ParadisoSpike.driver /Library/Audio/Plug-Ins/HAL/Paradiso.driver
/bin/mv /Library/Audio/Plug-Ins/HAL/.Paradiso.driver.new /Library/Audio/Plug-Ins/HAL/Paradiso.driver
/usr/bin/killall coreaudiod || true
echo "installed /Library/Audio/Plug-Ins/HAL/Paradiso.driver"
