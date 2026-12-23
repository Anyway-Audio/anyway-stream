#!/bin/sh
# SPDX-License-Identifier: AGPL-3.0-or-later
# Copyright (C) 2026 Chase Fiore
# Removes the Anyway Card plug-in (and any copy install.sh left
# half made). Run as root:
#   sudo /full/path/to/macos-driver/uninstall.sh
# It needs no build, and Core Audio's restart brings the Mac's other sound
# back without the card.
#
# The only paths this script removes:
#   /Library/Audio/Plug-Ins/HAL/Anyway.driver
#   /Library/Audio/Plug-Ins/HAL/.Anyway.driver.new      (staging names of earlier
#   /Library/Audio/Plug-Ins/HAL/.Anyway.driver.old       versions of install.sh)
#   /Library/Audio/Plug-Ins/.Anyway.driver.new          (install.sh's staging names)
#   /Library/Audio/Plug-Ins/.Anyway.driver.old
#   /Library/Audio/Plug-Ins/.Anyway.driver.previous.new
#   /Library/Audio/Plug-Ins/.Anyway.driver.putback      (the put-back command's staging name)
#   /Library/Audio/Plug-Ins/.Anyway.driver.put-back.sh.new (the put-back file, in the making)
# It removes the first generation of the driver too (before the rename to
# Anyway Card, the bundle was Paradiso.driver), with the same staging names:
#   /Library/Audio/Plug-Ins/HAL/Paradiso.driver
#   /Library/Audio/Plug-Ins/HAL/.Paradiso.driver.new
#   /Library/Audio/Plug-Ins/HAL/.Paradiso.driver.old
#   /Library/Audio/Plug-Ins/.Paradiso.driver.new
#   /Library/Audio/Plug-Ins/.Paradiso.driver.old
# and leaves that generation's saved copy and put-back file
# (/Library/Audio/Plug-Ins/Paradiso.driver.previous, .put-back.sh), and says so.
# It leaves /Library/Audio/Plug-Ins/Anyway.driver.previous, the copy of
# the driver install.sh replaced, where it is, and says so (with
# /Library/Audio/Plug-Ins/Anyway.driver.put-back.sh, the command that
# puts it back, if install.sh wrote it: left too, also when the saved copy
# is gone, and it says so); likewise
# /Library/Audio/Plug-Ins/.Anyway.driver.previous.old, a saved copy an
# install stopped part-way can leave (it can be the only whole one), and
# says what to do with it. It refuses, and
# changes nothing, if /Library/Audio/Plug-Ins or its HAL folder is a
# symbolic link.
#
# After Core Audio's restart it removes the shared memory the plug-in
# left (about 17 MB, which would otherwise stay until the Mac restarts),
# with this folder's `anyway-card forget-memory` if it was built
# (target/release/anyway-card); without a build it says so. Root never runs
# that build: it is used only if it and every folder above it are owned by
# root or by the user who ran sudo, not writable by group or other, with no
# access list and no symbolic link (as install.sh checks the checkout);
# then it is copied into a new folder of root's, checked against the
# original, and the copy is run as _coreaudiod, the user the memory belongs
# to, which needs no more.
CDPATH=
set -e
HERE="$(cd "$(/usr/bin/dirname "$0")" && pwd)"
SAVED=/Library/Audio/Plug-Ins/Anyway.driver.previous
SAVED_OLD=/Library/Audio/Plug-Ins/.Anyway.driver.previous.old
PUTBACK_SH=/Library/Audio/Plug-Ins/Anyway.driver.put-back.sh
if [ "$(/usr/bin/id -u)" -ne 0 ]; then
    echo "uninstall.sh must run as root: sudo $HERE/uninstall.sh" >&2
    exit 1
fi
for P in /Library/Audio/Plug-Ins /Library/Audio/Plug-Ins/HAL; do
    if [ -L "$P" ]; then
        echo "$P is a symbolic link: refusing to uninstall; nothing changed" >&2
        exit 1
    fi
done
echo "This restarts Core Audio: all sound on this Mac stops for a moment."
# rm -rf removes a symbolic link itself, never what it points at.
/bin/rm -rf /Library/Audio/Plug-Ins/HAL/Anyway.driver /Library/Audio/Plug-Ins/HAL/.Anyway.driver.new /Library/Audio/Plug-Ins/HAL/.Anyway.driver.old /Library/Audio/Plug-Ins/.Anyway.driver.new /Library/Audio/Plug-Ins/.Anyway.driver.old /Library/Audio/Plug-Ins/.Anyway.driver.previous.new /Library/Audio/Plug-Ins/.Anyway.driver.putback /Library/Audio/Plug-Ins/.Anyway.driver.put-back.sh.new
echo "removed /Library/Audio/Plug-Ins/HAL/Anyway.driver"
LEGACY_HAL=/Library/Audio/Plug-Ins/HAL/Paradiso.driver
if [ -e "$LEGACY_HAL" ] || [ -L "$LEGACY_HAL" ]; then
    echo "removed $LEGACY_HAL (the first generation of the driver)"
fi
/bin/rm -rf "$LEGACY_HAL" /Library/Audio/Plug-Ins/HAL/.Paradiso.driver.new /Library/Audio/Plug-Ins/HAL/.Paradiso.driver.old /Library/Audio/Plug-Ins/.Paradiso.driver.new /Library/Audio/Plug-Ins/.Paradiso.driver.old
if ! /usr/bin/killall coreaudiod; then
    echo "WARNING: Core Audio was not restarted (killall coreaudiod failed): the driver is removed but may still be loaded. Run: sudo /usr/bin/killall coreaudiod (if that does nothing: sudo /usr/bin/killall -9 coreaudiod)" >&2
fi
# Succeeds if $1 can be changed only by root or by the user who ran sudo
# (uid $2), by install.sh's rules: not a symbolic link, owned by one of
# them, and not writable by group or other; with $3 "checkout" also with no
# access list (install.sh's checkout_ok), with $3 "parent" a folder above
# the checkout, which may be sticky instead and whose access list is not
# looked at (install.sh's parent_ok: macOS puts one on a home folder's
# folders). Says why on stderr otherwise.
forget_path_ok() {
    if [ -L "$1" ]; then
        echo "$1 is a symbolic link" >&2
        return 1
    fi
    if ! F_INFO="$(/usr/bin/stat -f '%u %p' "$1")"; then
        echo "could not read the owner and mode of $1" >&2
        return 1
    fi
    F_UID="${F_INFO%% *}"
    F_MODE="${F_INFO##* }"
    case "$F_UID$F_MODE" in
        '' | *[!0-9]*)
            echo "could not read the owner and mode of $1" >&2
            return 1
            ;;
    esac
    if [ "$F_UID" != 0 ] && [ "$F_UID" != "$2" ]; then
        echo "$1 is owned by uid $F_UID, not by root or the user who ran sudo" >&2
        return 1
    fi
    if [ $((0$F_MODE & 022)) -ne 0 ]; then
        if [ "$3" != parent ] || [ $((0$F_MODE & 01000)) -eq 0 ]; then
            echo "$1 can be written by its group or by everyone" >&2
            return 1
        fi
    fi
    if [ "$3" = checkout ]; then
        if ! F_ACL="$(/usr/bin/find "$1" -maxdepth 0 -acl -print)"; then
            echo "could not read the access list of $1" >&2
            return 1
        fi
        if [ -n "$F_ACL" ]; then
            echo "$1 has an access list" >&2
            return 1
        fi
    fi
}

# Removes the shared memory the plug-in left (see the notes at the top).
forget_memory() {
    F_DIR="$(cd "$HERE/target/release" 2>/dev/null && pwd -P)" || F_DIR=
    if [ -z "$F_DIR" ] || [ ! -f "$F_DIR/anyway-card" ] || [ -L "$F_DIR/anyway-card" ]; then
        echo "the card's shared memory (about 17 MB) stays until the Mac restarts: no built anyway-card here to remove it"
        return 0
    fi
    F_WHO="${SUDO_UID:-0}"
    F_TOP="$(cd "$HERE" && pwd -P)"
    F_OK=yes
    for F_P in "$F_DIR/anyway-card" "$F_DIR" "$(/usr/bin/dirname "$F_DIR")" "$F_TOP"; do
        forget_path_ok "$F_P" "$F_WHO" checkout || F_OK=no
    done
    F_P="$F_TOP"
    while [ "$F_OK" = yes ] && [ "$F_P" != / ]; do
        F_P="$(/usr/bin/dirname "$F_P")"
        forget_path_ok "$F_P" "$F_WHO" parent || F_OK=no
    done
    if [ "$F_OK" != yes ]; then
        echo "WARNING: not running $F_DIR/anyway-card (see above); the card's shared memory stays until the Mac restarts" >&2
        return 0
    fi
    if ! F_TMP="$(/usr/bin/mktemp -d /private/var/tmp/anyway-card-forget.XXXXXX)"; then
        echo "WARNING: could not make a folder for the copy; the card's shared memory stays until the Mac restarts" >&2
        return 0
    fi
    F_RUN="$F_TMP/anyway-card"
    if /bin/cp -X "$F_DIR/anyway-card" "$F_RUN" && /usr/sbin/chown root:wheel "$F_TMP" "$F_RUN" && /bin/chmod -N "$F_TMP" "$F_RUN" && /bin/chmod 0555 "$F_RUN" && /usr/bin/cmp -s "$F_DIR/anyway-card" "$F_RUN" && /bin/chmod 0711 "$F_TMP"; then
        /usr/bin/sudo -u _coreaudiod "$F_RUN" forget-memory || echo "WARNING: the card's shared memory was not removed; it goes when the Mac restarts" >&2
    else
        echo "WARNING: could not copy and check anyway-card; the card's shared memory stays until the Mac restarts" >&2
    fi
    /bin/rm -rf "$F_TMP"
}
forget_memory
if [ -e "$SAVED" ] || [ -L "$SAVED" ]; then
    if [ -f "$PUTBACK_SH" ] && [ ! -L "$PUTBACK_SH" ]; then
        echo "left $SAVED (the driver install.sh replaced) in place; to install it again: sudo /bin/sh $PUTBACK_SH; to remove it and that file: sudo /bin/rm -rf $SAVED $PUTBACK_SH"
    else
        echo "left $SAVED (the driver install.sh replaced) in place; remove it with: sudo /bin/rm -rf $SAVED"
    fi
fi
if [ ! -e "$SAVED" ] && [ ! -L "$SAVED" ] && { [ -e "$PUTBACK_SH" ] || [ -L "$PUTBACK_SH" ]; }; then
    echo "left $PUTBACK_SH (the command that put the saved copy back) in place, though no saved copy is there for it; remove it with: sudo /bin/rm -f $PUTBACK_SH"
fi
if [ -e "$SAVED_OLD" ] || [ -L "$SAVED_OLD" ]; then
    echo "left $SAVED_OLD in place: a saved copy that an install stopped part-way left behind (install.sh refuses while it is there)"
    if [ -e "$SAVED" ]; then
        echo "  $SAVED is the newer saved copy; copy elsewhere whichever you want to keep, then remove the leftover: sudo /bin/rm -rf $SAVED_OLD"
    else
        echo "  no saved copy is in place, so this is it; put it back: sudo /bin/mv $SAVED_OLD $SAVED"
    fi
fi
LEGACY_SAVED=/Library/Audio/Plug-Ins/Paradiso.driver.previous
LEGACY_PUTBACK=/Library/Audio/Plug-Ins/Paradiso.driver.put-back.sh
for P in "$LEGACY_SAVED" "$LEGACY_PUTBACK"; do
    if [ -e "$P" ] || [ -L "$P" ]; then
        echo "left $P in place (the first generation's saved copy or put-back file); remove it with: sudo /bin/rm -rf $P"
    fi
done
