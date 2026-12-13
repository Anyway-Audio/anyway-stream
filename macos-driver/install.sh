#!/bin/sh
# This Source Code Form is subject to the terms of the Mozilla Public
# License, v. 2.0. If a copy of the MPL was not distributed with this
# file, You can obtain one at https://mozilla.org/MPL/2.0/.
# Installs build/Paradiso.driver into the system plug-in folder. Run as root:
#   sudo /full/path/to/macos-driver/install.sh
# Build first with build.sh; this script builds nothing.
#
# Before anything is touched, and before the root check (so each refusal
# can be tried without root), the bundle must be a folder, not a symbolic
# link, hold no symbolic link, have its binary Contents/MacOS/Paradiso as a
# regular file, pass codesign --verify and pass build.sh --check (no test
# hooks, exports only ParadisoCard_Create). The binary's SHA-256 is printed.
#
# Then, as root:
#  1. The installed driver, if there is one, is copied to
#     /Library/Audio/Plug-Ins/Paradiso.driver.previous (replacing the copy
#     an earlier install saved there). That folder is outside HAL, the only
#     folder Core Audio loads drivers from, and its name does not end in
#     .driver, so nothing loads it. It is first made whole under a temporary
#     name and only then takes the place of the earlier saved copy.
#  2. The new bundle is copied in as HAL/.Paradiso.driver.new, checked again
#     (no symbolic link, the same SHA-256, codesign --verify) and owned by
#     root.
#  3. The old driver is renamed HAL/.Paradiso.driver.old, the new one
#     renamed into its place (if that fails, the old one is renamed back),
#     and only then is the old one removed. Core Audio is restarted.
# A failure at any step leaves the old driver or the new one installed.
#
# The only paths this script removes or writes:
#   /Library/Audio/Plug-Ins/HAL                          (made if missing)
#   /Library/Audio/Plug-Ins/HAL/Paradiso.driver          (the driver)
#   /Library/Audio/Plug-Ins/HAL/.Paradiso.driver.new     (the new copy, in the making)
#   /Library/Audio/Plug-Ins/HAL/.Paradiso.driver.old     (the old driver, for a moment)
#   /Library/Audio/Plug-Ins/HAL/ParadisoSpike.driver     (the trial's plug-in, removed)
#   /Library/Audio/Plug-Ins/Paradiso.driver.previous     (the saved copy of the old driver)
#   /Library/Audio/Plug-Ins/.Paradiso.driver.previous.new (that copy, in the making)
# It refuses, and changes nothing, if any of them is a symbolic link, or if
# HAL/.Paradiso.driver.old exists (left by an install stopped part-way).
set -e
HERE="$(cd "$(/usr/bin/dirname "$0")" && pwd)"
SRC="$HERE/build/Paradiso.driver"
BIN="$SRC/Contents/MacOS/Paradiso"
PLUGINS=/Library/Audio/Plug-Ins
HAL=/Library/Audio/Plug-Ins/HAL
DRIVER=/Library/Audio/Plug-Ins/HAL/Paradiso.driver
NEW=/Library/Audio/Plug-Ins/HAL/.Paradiso.driver.new
OLD=/Library/Audio/Plug-Ins/HAL/.Paradiso.driver.old
SPIKE=/Library/Audio/Plug-Ins/HAL/ParadisoSpike.driver
SAVED=/Library/Audio/Plug-Ins/Paradiso.driver.previous
SAVING=/Library/Audio/Plug-Ins/.Paradiso.driver.previous.new
PUT_BACK="sudo /bin/sh -c '/bin/rm -rf $DRIVER && /bin/cp -R $SAVED $DRIVER && /usr/sbin/chown -R root:wheel $DRIVER && /usr/bin/killall coreaudiod'"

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
# Audio's driver helper. A find that fails (a folder it cannot read) has
# not looked everywhere: that refuses too, rather than pass on what it
# printed.
if ! LINKS="$(/usr/bin/find "$SRC" -type l)"; then
    echo "could not look through all of $SRC for symbolic links: refusing to install it" >&2
    exit 1
fi
if [ -n "$LINKS" ]; then
    echo "$SRC holds symbolic links: refusing to install it; run $HERE/build.sh" >&2
    echo "$LINKS" >&2
    exit 1
fi
# A bundle build.sh refused, or one assembled some other way, must not
# replace a working driver.
if [ ! -f "$BIN" ]; then
    echo "$BIN is missing or not a file: refusing to install $SRC; run $HERE/build.sh" >&2
    exit 1
fi
if ! /usr/bin/codesign --verify "$SRC"; then
    echo "$SRC does not pass codesign --verify: refusing to install it; run $HERE/build.sh" >&2
    exit 1
fi
if ! /bin/sh "$HERE/build.sh" --check "$BIN"; then
    echo "$BIN fails build.sh's check: refusing to install $SRC; run $HERE/build.sh" >&2
    exit 1
fi
if ! SUM="$(/usr/bin/shasum -a 256 "$BIN")"; then
    echo "could not take the SHA-256 of $BIN: refusing to install it" >&2
    exit 1
fi
SUM="${SUM%% *}"
echo "binary SHA-256: $SUM"

if [ "$(/usr/bin/id -u)" -ne 0 ]; then
    echo "install.sh must run as root: sudo $HERE/install.sh" >&2
    exit 1
fi
for P in "$PLUGINS" "$HAL" "$DRIVER" "$NEW" "$OLD" "$SPIKE" "$SAVED" "$SAVING"; do
    if [ -L "$P" ]; then
        echo "$P is a symbolic link: refusing to install; nothing changed" >&2
        exit 1
    fi
done
if [ -e "$OLD" ]; then
    echo "$OLD exists: an install was stopped part-way. Nothing changed." >&2
    if [ -e "$DRIVER" ]; then
        echo "$DRIVER is in place; once it works, remove the leftover: sudo /bin/rm -rf $OLD" >&2
    else
        echo "No driver is in place; to put the old one back: sudo /bin/mv $OLD $DRIVER" >&2
    fi
    exit 1
fi
echo "This restarts Core Audio: all sound on this Mac stops for a moment."
/bin/mkdir -p "$HAL"

# 1. Save the installed driver.
if [ -d "$DRIVER" ]; then
    /bin/rm -rf "$SAVING"
    /bin/cp -R "$DRIVER" "$SAVING"
    /usr/sbin/chown -R root:wheel "$SAVING"
    /bin/rm -rf "$SAVED"
    /bin/mv "$SAVING" "$SAVED"
    SAVED_NOW=yes
    echo "saved the installed driver as $SAVED"
else
    SAVED_NOW=no
    echo "no driver installed to save; $SAVED left as it was"
fi

# 2. Copy the new bundle in under a temporary name.
/bin/rm -rf "$NEW"
/bin/cp -R "$SRC" "$NEW"
# The bundle could have changed between the checks and the copy: the copy
# itself (and the top of it) must hold no symbolic link, its binary must be
# the one whose SHA-256 was printed, and it must pass codesign --verify.
# Anything else removes the copy (the links themselves, not what they
# point at) and stops.
if [ -L "$NEW" ] ||
    ! COPIED_LINKS="$(/usr/bin/find "$NEW" -type l)" ||
    [ -n "$COPIED_LINKS" ]; then
    /bin/rm -rf "$NEW"
    echo "the copy holds symbolic links, or could not be looked through: refusing to install; the old driver is untouched" >&2
    exit 1
fi
if [ ! -f "$NEW/Contents/MacOS/Paradiso" ] ||
    ! COPIED_SUM="$(/usr/bin/shasum -a 256 "$NEW/Contents/MacOS/Paradiso")" ||
    [ "${COPIED_SUM%% *}" != "$SUM" ] ||
    ! /usr/bin/codesign --verify "$NEW"; then
    /bin/rm -rf "$NEW"
    echo "the copy is not the bundle checked: refusing to install; the old driver is untouched" >&2
    exit 1
fi
/usr/sbin/chown -R root:wheel "$NEW"

# 3. Swap: the old driver steps aside, the new one takes its name.
if [ -e "$DRIVER" ]; then
    /bin/mv "$DRIVER" "$OLD"
fi
if ! /bin/mv "$NEW" "$DRIVER"; then
    if [ -e "$OLD" ]; then
        /bin/mv "$OLD" "$DRIVER"
    fi
    /bin/rm -rf "$NEW"
    echo "could not move the new driver into place: the old one is back; nothing installed" >&2
    exit 1
fi
/bin/rm -rf "$OLD" "$SPIKE"
/usr/bin/killall coreaudiod || true
echo "installed $DRIVER"
if [ "$SAVED_NOW" = yes ]; then
    echo "the driver it replaced is saved as $SAVED; to put that one back:"
    echo "  $PUT_BACK"
fi
