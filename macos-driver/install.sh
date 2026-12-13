#!/bin/sh
# This Source Code Form is subject to the terms of the Mozilla Public
# License, v. 2.0. If a copy of the MPL was not distributed with this
# file, You can obtain one at https://mozilla.org/MPL/2.0/.
# Installs build/Paradiso.driver into the system plug-in folder. Run as root:
#   sudo /full/path/to/macos-driver/install.sh
# Build first with build.sh; this script builds nothing.
#
# What no script can close: this script and build.sh live in a folder the
# user can write, and root runs whatever is there. Run it only from a
# checkout you trust, on a Mac whose user accounts you trust.
#
# Before anything is touched, and before the root check (so each refusal
# can be tried without root), the bundle must be a folder, not a symbolic
# link, hold no symbolic link, have its binary Contents/MacOS/Paradiso as a
# regular file, pass codesign --verify and pass build.sh --check (no test
# hooks, exports only ParadisoCard_Create). The binary's SHA-256 is printed.
#
# Then, as root:
#  0. It says what it will do with the saved copy (below), reminds you to
#     stop paradiso card and audio programs, and waits 10 s: Ctrl-C then
#     stops it with nothing changed.
#  1. The installed driver, if there is one and it is not this same build
#     (same SHA-256), is copied to
#     /Library/Audio/Plug-Ins/Paradiso.driver.previous, replacing the copy
#     an earlier install saved there. That folder is outside HAL, the only
#     folder Core Audio loads drivers from, and its name does not end in
#     .driver. It is first made whole under a temporary name.
#  2. The new bundle is copied to /Library/Audio/Plug-Ins/.Paradiso.driver.new
#     (outside HAL, on the same disk), owned by root and made unwritable by
#     others, and only then checked again on those root-owned bytes: no
#     symbolic link, the same SHA-256, codesign --verify and build.sh --check.
#  3. The old driver is renamed to /Library/Audio/Plug-Ins/.Paradiso.driver.old,
#     the new one renamed into HAL in its place, and only then is the old one
#     removed. Core Audio is restarted.
# If the script fails or is interrupted (INT, TERM) from step 1 on and the
# new driver is not in place, a trap renames the old one back, and
# removes half-made copies. So a failure leaves the old driver or the new one
# installed, unless the script is killed with SIGKILL (which nothing can
# catch) between the two renames of step 3, or the renaming back fails: the
# old driver is then whole as .Paradiso.driver.old, and the next run
# refuses and prints the command that puts it back.
#
# The only paths this script removes or writes:
#   /Library/Audio/Plug-Ins/HAL                           (made if missing)
#   /Library/Audio/Plug-Ins/HAL/Paradiso.driver           (the driver)
#   /Library/Audio/Plug-Ins/HAL/ParadisoSpike.driver      (the trial's plug-in, removed)
#   /Library/Audio/Plug-Ins/HAL/.Paradiso.driver.new      (an earlier script's staging name, removed)
#   /Library/Audio/Plug-Ins/.Paradiso.driver.new          (the new copy, while it is checked)
#   /Library/Audio/Plug-Ins/.Paradiso.driver.old          (the old driver, for a moment)
#   /Library/Audio/Plug-Ins/Paradiso.driver.previous      (the saved copy of the old driver)
#   /Library/Audio/Plug-Ins/.Paradiso.driver.previous.new (that copy, in the making)
# It refuses, and changes nothing, if any of them, or /Library/Audio/Plug-Ins,
# is a symbolic link, or if a .Paradiso.driver.old exists (in Plug-Ins, or
# in HAL from an earlier version of this script): an install stopped
# part-way.
#
# Test seam, for macos-driver/tests/install_sandbox.sh only:
#   install.sh --sandbox DIR
# DIR must be an existing folder, not a symbolic link, not /, and not under
# /Library, /System or /Applications, and the script must not run as root;
# otherwise it refuses before doing anything. Then DIR/Plug-Ins stands in for
# /Library/Audio/Plug-Ins and DIR/build/Paradiso.driver for the bundle, there
# is no 10 s pause, and the three steps that need root are skipped: the root
# check, chown root:wheel (of the saved copy and of the new copy) and the
# restart of Core Audio (killall coreaudiod). Only with --sandbox are these
# read: PARADISO_TEST_WAIT=NAME (at the point NAME the script makes
# DIR/wait.NAME and waits until it is removed), PARADISO_TEST_STOP=NAME (at
# the point NAME the script interrupts itself as Ctrl-C would) and
# PARADISO_TEST_ONLY=check-saved (run only the put-back command's test of the
# saved copy and exit with its verdict). Without --sandbox none of this
# changes anything.
CDPATH=
set -e
HERE="$(cd "$(/usr/bin/dirname "$0")" && pwd)"
SANDBOX=
STOP_AT=
WAIT_AT=
TEST_ONLY=
if [ "${1:-}" = "--sandbox" ]; then
    if [ $# -ne 2 ] || [ ! -d "$2" ] || [ -L "$2" ]; then
        echo "usage: $0 --sandbox DIR (an existing folder; for tests only)" >&2
        exit 2
    fi
    SANDBOX="$(cd "$2" && pwd -P)"
    case "$SANDBOX" in
        / | /Library | /Library/* | /System | /System/* | /Applications | /Applications/*)
            echo "--sandbox $2 is a system folder: refusing; nothing changed" >&2
            exit 2
            ;;
    esac
    if [ "$(/usr/bin/id -u)" -eq 0 ]; then
        echo "--sandbox is for tests and does not run as root: refusing; nothing changed" >&2
        exit 2
    fi
    STOP_AT="${PARADISO_TEST_STOP:-}"
    WAIT_AT="${PARADISO_TEST_WAIT:-}"
    TEST_ONLY="${PARADISO_TEST_ONLY:-}"
    SRC="$SANDBOX/build/Paradiso.driver"
    PLUGINS="$SANDBOX/Plug-Ins"
    PAUSE=0
else
    SRC="$HERE/build/Paradiso.driver"
    PLUGINS=/Library/Audio/Plug-Ins
    PAUSE=10
fi
BIN="$SRC/Contents/MacOS/Paradiso"
HAL="$PLUGINS/HAL"
DRIVER="$HAL/Paradiso.driver"
SPIKE="$HAL/ParadisoSpike.driver"
HAL_NEW="$HAL/.Paradiso.driver.new"
HAL_OLD="$HAL/.Paradiso.driver.old"
NEW="$PLUGINS/.Paradiso.driver.new"
OLD="$PLUGINS/.Paradiso.driver.old"
SAVED="$PLUGINS/Paradiso.driver.previous"
SAVING="$PLUGINS/.Paradiso.driver.previous.new"
SAVED_OK="[ -d $SAVED ] && [ ! -L $SAVED ] && [ -f $SAVED/Contents/MacOS/Paradiso ]"
PUT_BACK="sudo /bin/sh -c '$SAVED_OK && /bin/rm -rf $DRIVER && /bin/cp -R $SAVED $DRIVER && /usr/sbin/chown -R root:wheel $DRIVER && /usr/bin/killall coreaudiod'"

# A named point of the run, for the test seam only (see the top); without
# --sandbox it does nothing.
point() {
    [ -n "$SANDBOX" ] || return 0
    if [ "$WAIT_AT" = "$1" ]; then
        : >"$SANDBOX/wait.$1"
        while [ -e "$SANDBOX/wait.$1" ]; do
            /bin/sleep 0.1
        done
    fi
    if [ "$STOP_AT" = "$1" ]; then
        kill -INT $$
    fi
}

# Owns $1 by root (skipped by the test seam).
own_root() {
    if [ -z "$SANDBOX" ]; then
        /usr/sbin/chown -R root:wheel "$1"
    fi
}

# Restarts Core Audio (skipped by the test seam).
restart_core_audio() {
    if [ -n "$SANDBOX" ]; then
        echo "sandbox: Core Audio is not restarted"
        return 0
    fi
    /usr/bin/killall coreaudiod
}

if [ "$TEST_ONLY" = check-saved ]; then
    if /bin/sh -c "$SAVED_OK"; then
        exit 0
    fi
    exit 1
fi

# The SHA-256 of binary $1, or nothing when it cannot be read.
sha() {
    /usr/bin/shasum -a 256 "$1" 2>/dev/null | /usr/bin/awk '{ print $1 }'
}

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
# replace a working driver. (These checks on the source are for a clear
# answer without root; what counts is the same checks on the root-owned
# copy in step 2.)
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
SUM="$(sha "$BIN")"
if [ -z "$SUM" ]; then
    echo "could not take the SHA-256 of $BIN: refusing to install it" >&2
    exit 1
fi
echo "binary SHA-256: $SUM"

if [ -z "$SANDBOX" ] && [ "$(/usr/bin/id -u)" -ne 0 ]; then
    echo "install.sh must run as root: sudo $HERE/install.sh" >&2
    exit 1
fi
for P in "$PLUGINS" "$HAL" "$DRIVER" "$SPIKE" "$HAL_NEW" "$HAL_OLD" "$NEW" "$OLD" "$SAVED" "$SAVING"; do
    if [ -L "$P" ]; then
        echo "$P is a symbolic link: refusing to install; nothing changed" >&2
        exit 1
    fi
done
for P in "$OLD" "$HAL_OLD"; do
    if [ -e "$P" ]; then
        echo "$P exists: an install was stopped part-way. Nothing changed." >&2
        if [ -e "$DRIVER" ]; then
            echo "$DRIVER is in place; once it works, remove the leftover: sudo /bin/rm -rf $P" >&2
        else
            echo "No driver is in place; to put the old one back: sudo /bin/mv $P $DRIVER && sudo /usr/bin/killall coreaudiod" >&2
        fi
        exit 1
    fi
done

# 0. Say what will happen, and give a moment to stop.
SAVE=no
SAVING_WHOLE=no
SWAPPING=no
if [ -d "$DRIVER" ]; then
    INSTALLED_SUM="$(sha "$DRIVER/Contents/MacOS/Paradiso")"
    if [ -n "$INSTALLED_SUM" ] && [ "$INSTALLED_SUM" = "$SUM" ]; then
        echo "The installed driver is this same build (same SHA-256): it is not saved; $SAVED is left as it is."
    else
        SAVE=yes
        echo "The installed driver (binary SHA-256 ${INSTALLED_SUM:-unreadable}) will be saved as $SAVED."
        if [ -d "$SAVED" ]; then
            SAVED_SUM="$(sha "$SAVED/Contents/MacOS/Paradiso")"
            SAVED_DATE="$(/usr/bin/stat -f '%Sm' "$SAVED" 2>/dev/null || true)"
            echo "That REPLACES the copy saved there now: binary SHA-256 ${SAVED_SUM:-unreadable}, saved ${SAVED_DATE:-at an unknown time}."
            echo "To keep it, stop now (Ctrl-C) and copy it elsewhere first."
        fi
    fi
else
    echo "No driver is installed: nothing to save; $SAVED is left as it is."
fi
echo "Stop paradiso card and the bench, and quit programs using the Paradiso card, before going on."
echo "This restarts Core Audio: all sound on this Mac stops for a moment."
echo "Going on in $PAUSE s; Ctrl-C now stops this with nothing changed."
/bin/sleep "$PAUSE"

# From here on a failure or an interruption puts the old driver back if the
# new one is not in place, and removes the half-made copies.
finish() {
    RC=$?
    trap - EXIT INT TERM
    if [ "$RC" -ne 0 ]; then
        /bin/rm -rf "$NEW" || true
        # A whole saved copy that had not yet taken the place of the one
        # removed before it is kept; a half-made one is removed.
        if [ "$SAVING_WHOLE" = yes ] && [ ! -e "$SAVED" ] && [ -d "$SAVING" ]; then
            /bin/mv "$SAVING" "$SAVED" || echo "the saved copy is left as $SAVING" >&2
        else
            /bin/rm -rf "$SAVING" || true
        fi
        if [ "$SWAPPING" = no ] && [ -e "$DRIVER" ]; then
            echo "stopped before the swap: the installed driver is untouched" >&2
        elif [ ! -e "$DRIVER" ] && [ -e "$OLD" ]; then
            if /bin/mv "$OLD" "$DRIVER"; then
                echo "stopped part-way: the old driver is back in place as $DRIVER" >&2
            else
                echo "stopped part-way, and could not put the old driver back: it is $OLD; run: sudo /bin/mv $OLD $DRIVER && sudo /usr/bin/killall coreaudiod" >&2
            fi
        elif [ -e "$DRIVER" ]; then
            echo "stopped part-way: a driver is in place as $DRIVER (the old one, as the new one was not moved in)" >&2
        fi
    fi
    exit "$RC"
}
trap finish EXIT
trap 'exit 130' INT
trap 'exit 143' TERM

/bin/mkdir -p "$HAL"
/bin/rm -rf "$HAL_NEW"

# 1. Save the installed driver.
if [ "$SAVE" = yes ]; then
    /bin/rm -rf "$SAVING"
    /bin/cp -R "$DRIVER" "$SAVING"
    own_root "$SAVING"
    /bin/chmod -R go-w "$SAVING"
    SAVING_WHOLE=yes
    point save-made
    point save-removing
    /bin/rm -rf "$SAVED"
    /bin/mv "$SAVING" "$SAVED"
    echo "saved the installed driver as $SAVED"
fi

# 2. Copy the new bundle in under a temporary name, out of any user's
# reach, and check those bytes: they are the ones that get installed.
/bin/rm -rf "$NEW"
/bin/cp -R "$SRC" "$NEW"
if [ -L "$NEW" ] ||
    ! COPIED_LINKS="$(/usr/bin/find "$NEW" -type l)" ||
    [ -n "$COPIED_LINKS" ]; then
    # Removes the links themselves, not what they point at.
    /bin/rm -rf "$NEW"
    echo "the copy holds symbolic links, or could not be looked through: refusing to install; the old driver is untouched" >&2
    exit 1
fi
own_root "$NEW"
/bin/chmod -R go-w "$NEW"
point copied
if [ ! -f "$NEW/Contents/MacOS/Paradiso" ] ||
    [ "$(sha "$NEW/Contents/MacOS/Paradiso")" != "$SUM" ] ||
    ! /usr/bin/codesign --verify "$NEW" ||
    ! /bin/sh "$HERE/build.sh" --check "$NEW/Contents/MacOS/Paradiso"; then
    /bin/rm -rf "$NEW"
    echo "the copy is not the bundle checked: refusing to install; the old driver is untouched" >&2
    exit 1
fi

# 3. Swap: the old driver steps aside, the new one takes its name.
SWAPPING=yes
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
point swapped
trap - EXIT INT TERM
echo "installed $DRIVER"
if ! /bin/rm -rf "$OLD" "$SPIKE"; then
    echo "WARNING: the new driver is installed, but $OLD or $SPIKE could not be removed; remove them: sudo /bin/rm -rf $OLD $SPIKE" >&2
fi
if ! restart_core_audio; then
    echo "WARNING: Core Audio was not restarted (killall coreaudiod failed): the new driver is installed but the old one may still be loaded. Run: sudo /usr/bin/killall coreaudiod (if that does nothing: sudo /usr/bin/killall -9 coreaudiod)" >&2
fi
if [ -d "$SAVED" ]; then
    echo "the saved copy is $SAVED (binary SHA-256 $(sha "$SAVED/Contents/MacOS/Paradiso")); to put it back:"
    echo "  $PUT_BACK"
fi
