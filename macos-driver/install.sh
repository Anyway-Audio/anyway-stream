#!/bin/sh
# Installs build/Paradiso.driver into the system plug-in folder. Run as root:
#   sudo /full/path/to/macos-driver/install.sh
# Build first with build.sh; this script builds nothing.
#
# The new bundle is copied in under a temporary name first; only once that
# copy is whole and owned by root does the old driver go and the new one
# take its name. A failed copy leaves the old driver in place.
set -e
HERE="$(cd "$(/usr/bin/dirname "$0")" && pwd)"
if [ "$(/usr/bin/id -u)" -ne 0 ]; then
    echo "install.sh must run as root: sudo $HERE/install.sh" >&2
    exit 1
fi
SRC="$HERE/build/Paradiso.driver"
if [ -L "$SRC" ]; then
    echo "$SRC is a symbolic link: refusing to install it; run $HERE/build.sh" >&2
    exit 1
fi
if [ ! -d "$SRC" ]; then
    echo "$SRC does not exist: run $HERE/build.sh first" >&2
    exit 1
fi
echo "This restarts Core Audio: all sound on this Mac stops for a moment."
/bin/mkdir -p /Library/Audio/Plug-Ins/HAL
/bin/rm -rf /Library/Audio/Plug-Ins/HAL/.Paradiso.driver.new
/bin/cp -R "$SRC" /Library/Audio/Plug-Ins/HAL/.Paradiso.driver.new
if [ -L /Library/Audio/Plug-Ins/HAL/.Paradiso.driver.new ]; then
    # Removes the link itself, not what it points at.
    /bin/rm -f /Library/Audio/Plug-Ins/HAL/.Paradiso.driver.new
    echo "the copy came out as a symbolic link: refusing to install; nothing else changed" >&2
    exit 1
fi
/usr/sbin/chown -R root:wheel /Library/Audio/Plug-Ins/HAL/.Paradiso.driver.new
/bin/rm -rf /Library/Audio/Plug-Ins/HAL/ParadisoSpike.driver /Library/Audio/Plug-Ins/HAL/Paradiso.driver
/bin/mv /Library/Audio/Plug-Ins/HAL/.Paradiso.driver.new /Library/Audio/Plug-Ins/HAL/Paradiso.driver
/usr/bin/killall coreaudiod || true
echo "installed /Library/Audio/Plug-Ins/HAL/Paradiso.driver"
