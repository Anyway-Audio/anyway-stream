#!/bin/sh
# SPDX-License-Identifier: AGPL-3.0-or-later
# Copyright (C) 2026 Chase Fiore
# Installs build/Anyway.driver into the system plug-in folder. Run as root:
#   sudo /full/path/to/macos-driver/install.sh
# Build first with build.sh; this script builds nothing and runs no other
# script. Its check of the binary is the same text as build.sh's (between
# the "shared check" lines below), so it gives build.sh --check's verdict.
#
# What no script can close: this script lives in a folder the user can
# write, and root runs whatever is there. Run it only from a checkout you
# trust, on a Mac whose user accounts you trust.
#
# Before anything is touched, and before the root check (so each refusal
# can be tried without root), the bundle must be a folder, not a symbolic
# link, hold nothing but folders and regular files (so no symbolic link),
# have its binary Contents/MacOS/Anyway as a regular file, pass codesign
# --verify and pass the check of the binary (no test hooks, exports only
# AnywayCard_Create). The binary's SHA-256 is printed, and the SHA-256 of
# the whole bundle (every folder's path, every file's path and contents)
# is kept. When the script runs as root through sudo, these reads are made
# as the user who ran sudo (SUDO_UID, through /usr/bin/sudo -u, running
# this script with --early-checks), so root reads nothing in the user's
# folder before step 1 but this script itself (install.sh is read from
# there by whoever runs it), and it refuses unless this script, its folder,
# the build folder and the bundle are owned by that user or by root, are
# not writable by group or other, have no access list and are not symbolic
# links, and every folder above them is that user's or root's and cannot
# be written by group or other (unless sticky): otherwise another user could change or swap them between those
# checks and root's copy (checkout_checks; the early checks look through
# the inside of the bundle the same way). When it runs as root with
# no SUDO_UID (a root shell), they are made as root, and the same check is
# made against the owner of this script's folder. Either way root reads the bundle once in
# step 1, to copy it (cp -RX copies a symbolic link or a special file as
# such, without following or reading it), and what counts is the checks of
# that copy.
#
# Then, as root:
#  0. It says what it will do with the saved copy (below), reminds you to
#     stop anyway card and audio programs, and waits 10 s: Ctrl-C then
#     stops it with nothing changed.
#  1. The new bundle is copied to /Library/Audio/Plug-Ins/.Anyway.driver.new
#     (outside HAL, on the same disk) with cp -RX (no extended attribute),
#     owned by root, cleared of ACLs (chmod -N), of setuid, setgid and
#     sticky bits, of group and other write and, as far as it can, of
#     extended attributes, and only then checked again on those root-owned
#     bytes: the SHA-256 of the whole copy is the one taken of the bundle
#     checked (no file added, removed or changed, nothing but folders and
#     regular files), nothing in it has an ACL, a special mode bit, group
#     or other write or another owner than root, and codesign --verify and
#     the check of the binary pass. An extended attribute still there (macOS adds some of its own,
#     which root cannot always remove) does not let another user change the
#     file: it is named in a note and the install goes on. A refusal here
#     leaves the installed driver and the saved copy as they were.
#  2. The installed driver, if there is one and it is not this same build
#     (the same SHA-256 of the whole bundle), is copied, cleared and
#     checked the same way, to
#     /Library/Audio/Plug-Ins/Anyway.driver.previous, replacing the copy
#     an earlier install saved there. That folder is outside HAL, the only
#     folder Core Audio loads drivers from, and its name does not end in
#     .driver. The copy is first made whole under a temporary name; then
#     the earlier saved copy is renamed aside, the new one renamed in, and
#     the one set aside is removed only once the new driver is in place: no
#     saved copy is removed where it stands.
#  3. The old driver is renamed to /Library/Audio/Plug-Ins/.Anyway.driver.old,
#     the new one renamed into HAL in its place, and only then are the old
#     one and the saved copy set aside removed. Core Audio is restarted.
# If the script fails or is interrupted (INT, TERM, HUP, or PIPE when its
# output goes to a reader that has gone) from step 1 on, a trap, which
# first ignores those signals so that a second one cannot stop it,
# says which stage it had reached and acts on it. Before the new driver is
# in place, it removes the half-made copies, renames the old driver back if
# it had been moved, and puts the saved copy back as it was: a failed
# install leaves the installed driver and the saved copy as they were. Once
# the new driver is in place, it removes what is left over and says that
# the new driver is installed but Core Audio was not restarted, with the
# command to run. So a failure leaves the old driver or the new one
# installed, unless the script is killed with SIGKILL (which nothing can
# catch) between the two renames of step 3, or the renaming back fails: the
# old driver is then whole as .Anyway.driver.old, and the next run
# refuses and prints the command that puts it back. Likewise SIGKILL
# between the two renames of step 2 leaves the earlier saved copy whole as
# .Anyway.driver.previous.old, and the next run refuses and says what to
# run.
#
# The only paths this script removes or writes:
#   /Library/Audio/Plug-Ins/HAL                           (made if missing)
#   /Library/Audio/Plug-Ins/HAL/Anyway.driver           (the driver)
#   /Library/Audio/Plug-Ins/HAL/ParadisoSpike.driver      (the trial's plug-in, removed)
#   /Library/Audio/Plug-Ins/HAL/Paradiso.driver           (the first generation of the driver, before
#                                                          the rename to Anyway Card; removed once the
#                                                          new driver is in place, with its staging
#                                                          names .Paradiso.driver.new in HAL and in
#                                                          Plug-Ins; a leftover .Paradiso.driver.old
#                                                          makes this script refuse)
#   /Library/Audio/Plug-Ins/HAL/.Anyway.driver.new      (an earlier script's staging name, removed)
#   /Library/Audio/Plug-Ins/.Anyway.driver.new          (the new copy, while it is checked)
#   /Library/Audio/Plug-Ins/.Anyway.driver.old          (the old driver, for a moment)
#   /Library/Audio/Plug-Ins/Anyway.driver.previous      (the saved copy of the old driver)
#   /Library/Audio/Plug-Ins/.Anyway.driver.previous.new (that copy, in the making)
#   /Library/Audio/Plug-Ins/.Anyway.driver.previous.old (the copy it replaces, for a moment)
#   /Library/Audio/Plug-Ins/Anyway.driver.put-back.sh   (the put-back command, as a file)
#   /Library/Audio/Plug-Ins/.Anyway.driver.put-back.sh.new (that file, in the making)
# (the file is written whenever a saved copy is there at the end, and
# removed when none is; the
# command printed is then: sudo /bin/sh that-file; if it cannot be written
# the whole command is printed as one line instead)
# and the put-back command writes
#   /Library/Audio/Plug-Ins/.Anyway.driver.putback      (the saved copy, copied and cleaned there,
#                                                          then renamed into HAL; the driver it
#                                                          replaces is renamed to .Anyway.driver.old
#                                                          first and removed last)
# It refuses, and changes nothing, if any of them, or /Library/Audio/Plug-Ins,
# is a symbolic link, if /Library/Audio/Plug-Ins or its HAL folder is not
# owned by root, is writable by group or other, or has an access list
# (another user could then swap the checked copy before it is renamed in),
# or if a
# .Anyway.driver.old exists (in Plug-Ins, or in HAL from an earlier
# version of this script) or a .Anyway.driver.previous.old: an install
# stopped part-way.
#
# Test seam, for macos-driver/tests/install_sandbox.sh only:
#   install.sh --sandbox DIR
# DIR must be an existing folder, not a symbolic link, not /, and not under
# /Library, /System or /Applications, and the script must not run as root;
# otherwise it refuses before doing anything. Then DIR/Plug-Ins stands in for
# /Library/Audio/Plug-Ins and DIR/build/Anyway.driver for the bundle, there
# is no 10 s pause, the two folders' owner must be the user running it
# instead of root (their mode is checked as for root), and the three steps
# that need root are skipped: the root
# check, chown root:wheel (of the saved copy and of the new copy) and the
# restart of Core Audio (killall coreaudiod). Only with --sandbox are these
# read: ANYWAY_CARD_TEST_WAIT=NAME (at the point NAME the script makes
# DIR/wait.NAME and waits until it is removed), ANYWAY_CARD_TEST_STOP=NAME
# (a list of names, split by spaces: at each point named the script
# interrupts itself as Ctrl-C would, put-back being a point inside the
# trap; with
# ANYWAY_CARD_TEST_CLOSE_OUTPUT=yes it first closes its stdout and stderr) and
# ANYWAY_CARD_TEST_ONLY=early-how (print how the early checks would be run as
# root, given SUDO_UID), ANYWAY_CARD_TEST_ONLY=check-saved (run only the
# put-back command's test of the saved copy and exit with its verdict) or
# ANYWAY_CARD_TEST_ONLY=put-back (run the put-back command, its chown and
# killall replaced by ':'), ANYWAY_CARD_TEST_ONLY=tree-clean (run the copy's
# verify on ANYWAY_CARD_TEST_DIR, the owner expected being
# ANYWAY_CARD_TEST_EXPECT_UID) or ANYWAY_CARD_TEST_ONLY=early-output (judge
# ANYWAY_CARD_TEST_EARLY_OUTPUT as the early checks' output) or
# ANYWAY_CARD_TEST_ONLY=owner-ok (judge ANYWAY_CARD_TEST_OWNERS, "OWNER-UID
# SUDO-UID", as the owner of the checkout and the user who ran sudo),
# ANYWAY_CARD_TEST_ONLY=checkout-ok (judge ANYWAY_CARD_TEST_DIR as a part of the
# checkout, the user who ran sudo being ANYWAY_CARD_TEST_EXPECT_UID),
# ANYWAY_CARD_TEST_ONLY=checkout-checks (run the whole check of the checkout,
# the same way), ANYWAY_CARD_TEST_ONLY=parent-ok (judge ANYWAY_CARD_TEST_DIR as a
# folder above the checkout, the same way) or ANYWAY_CARD_TEST_ONLY=here (print this script's folder).
# Without --sandbox none of this changes anything.
#
# install.sh --early-checks BUNDLE runs only the early checks of BUNDLE and
# prints its SHA-256s; it refuses to run as root. It is how a run as root
# through sudo makes those reads as the user who ran sudo.
CDPATH=
set -e
HERE="$(cd "$(/usr/bin/dirname "$0")" && pwd -P)"
SANDBOX=
STOP_AT=
WAIT_AT=
TEST_ONLY=
CLOSE_AT_STOP=
EARLY_ONLY=
SELF="$HERE/$(/usr/bin/basename "$0")"
if [ "${1:-}" = "--early-checks" ]; then
    # Run by this script, as root, through sudo as the invoking user: the
    # early checks of the bundle $2 alone (see early_checks).
    if [ $# -ne 2 ]; then
        echo "usage: $0 --early-checks BUNDLE" >&2
        exit 2
    fi
    if [ "$(/usr/bin/id -u)" -eq 0 ]; then
        echo "--early-checks is run as the user who ran sudo, not as root: refusing" >&2
        exit 2
    fi
    EARLY_ONLY=$2
fi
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
    STOP_AT="${ANYWAY_CARD_TEST_STOP:-}"
    WAIT_AT="${ANYWAY_CARD_TEST_WAIT:-}"
    TEST_ONLY="${ANYWAY_CARD_TEST_ONLY:-}"
    CLOSE_AT_STOP="${ANYWAY_CARD_TEST_CLOSE_OUTPUT:-}"
    TEST_DIR="${ANYWAY_CARD_TEST_DIR:-}"
    TEST_EXPECT_UID="${ANYWAY_CARD_TEST_EXPECT_UID:-}"
    TEST_EARLY_OUTPUT="${ANYWAY_CARD_TEST_EARLY_OUTPUT:-}"
    TEST_OWNERS="${ANYWAY_CARD_TEST_OWNERS:-}"
    SRC="$SANDBOX/build/Anyway.driver"
    PLUGINS="$SANDBOX/Plug-Ins"
    PAUSE=0
    OWNER_UID="$(/usr/bin/id -u)"
    OWNER_NAME="$(/usr/bin/id -un)"
else
    SRC="$HERE/build/Anyway.driver"
    PLUGINS=/Library/Audio/Plug-Ins
    PAUSE=10
    OWNER_UID=0
    OWNER_NAME=root
fi
BIN="$SRC/Contents/MacOS/Anyway"
HAL="$PLUGINS/HAL"
DRIVER="$HAL/Anyway.driver"
SPIKE="$HAL/ParadisoSpike.driver"
# The first generation of the driver, from before the rename to Anyway Card:
# the bundle was Paradiso.driver. Installing the new bundle beside it would
# show two sound cards, so it is removed once the new driver is in place
# (its saved copy and put-back file, which this script never removes, are left
# as they are). Its staging names are the old script's.
LEGACY="$HAL/Paradiso.driver"
LEGACY_HAL_NEW="$HAL/.Paradiso.driver.new"
LEGACY_HAL_OLD="$HAL/.Paradiso.driver.old"
LEGACY_OLD="$PLUGINS/.Paradiso.driver.old"
LEGACY_NEW="$PLUGINS/.Paradiso.driver.new"
HAL_NEW="$HAL/.Anyway.driver.new"
HAL_OLD="$HAL/.Anyway.driver.old"
NEW="$PLUGINS/.Anyway.driver.new"
OLD="$PLUGINS/.Anyway.driver.old"
SAVED="$PLUGINS/Anyway.driver.previous"
SAVING="$PLUGINS/.Anyway.driver.previous.new"
SAVED_OLD="$PLUGINS/.Anyway.driver.previous.old"
PUTBACK="$PLUGINS/.Anyway.driver.putback"
PUTBACK_SH="$PLUGINS/Anyway.driver.put-back.sh"
PUTBACK_SH_NEW="$PLUGINS/.Anyway.driver.put-back.sh.new"
# The put-back command's test that the saved copy is a whole bundle.
SAVED_OK="[ -d $SAVED ] && [ ! -L $SAVED ] && [ -f $SAVED/Contents/Info.plist ] && [ -f $SAVED/Contents/MacOS/Anyway ] && [ -f $SAVED/Contents/_CodeSignature/CodeResources ] && /usr/bin/codesign --verify $SAVED"
# Its owning and restarting steps; the test seam stubs both with ':' to run
# the command in a sandbox (ANYWAY_CARD_TEST_ONLY=put-back).
if [ -n "$SANDBOX" ]; then
    PB_OWN=:
    PB_RESTART=:
    PB_UID="$OWNER_UID"
    PB_OWNER_NAME="$OWNER_NAME"
else
    PB_OWN="/usr/sbin/chown -R root:wheel"
    PB_RESTART="/usr/bin/killall coreaudiod"
    PB_UID=0
    PB_OWNER_NAME=root
fi
# The saved copy is copied beside HAL under a temporary name, cleaned and
# checked first (no ACL, special mode bit, group or other write, or other
# owner); only then is the installed driver renamed aside and the copy
# renamed in, so a failure never leaves neither. From just before those two
# renames the command ignores INT, TERM, HUP and PIPE, so that no Ctrl-C or
# lost terminal can stop it between them (and its last message, which a
# reader that has gone would then fail, cannot make a put-back that worked
# exit non-zero). Every refusal and failure says
# what it found and what to run.
PUT_BACK_BODY="if ! { $SAVED_OK; }; then echo \"put-back refused: $SAVED is not a whole bundle (it needs Contents/Info.plist, Contents/MacOS/Anyway and Contents/_CodeSignature/CodeResources, and must pass codesign --verify); nothing changed\" >&2; exit 1; fi; if [ -e $OLD ] || [ -L $OLD ]; then if [ -e $DRIVER ]; then echo \"put-back refused: $OLD is there (left by an install or a put-back that stopped part-way) beside the driver in place; once that driver works, remove the leftover with sudo /bin/rm -rf $OLD and run this again; nothing changed\" >&2; else echo \"put-back refused: no driver is in place and $OLD is there (left by an install or a put-back that stopped between its renames); to put that one back: sudo /bin/mv $OLD $DRIVER && sudo /usr/bin/killall coreaudiod; or remove it with sudo /bin/rm -rf $OLD and run this again\" >&2; fi; exit 1; fi; if ! { /bin/rm -rf $PUTBACK && /bin/cp -RX $SAVED $PUTBACK && $PB_OWN $PUTBACK && /bin/chmod -R -N $PUTBACK && /bin/chmod -R go-w,a-st $PUTBACK; }; then echo \"put-back failed: could not copy $SAVED to $PUTBACK and clean it; the installed driver is untouched; run this again, or remove the half-made copy with sudo /bin/rm -rf $PUTBACK\" >&2; exit 1; fi; PB_BAD=\"\$(/usr/bin/find $PUTBACK \( -acl -o -perm -4000 -o -perm -2000 -o -perm -1000 -o -perm -0020 -o -perm -0002 -o ! -user $PB_UID \) -print)\" || PB_BAD=unreadable; if [ -n \"\$PB_BAD\" ]; then echo \"put-back refused: the copy $PUTBACK still has an ACL, a special mode bit, group or other write or another owner than $PB_OWNER_NAME (\$PB_BAD); the installed driver is untouched\" >&2; exit 1; fi; trap \"\" INT TERM HUP PIPE; if [ -e $DRIVER ] && ! /bin/mv $DRIVER $OLD; then echo \"put-back failed: could not rename $DRIVER aside; it is untouched\" >&2; exit 1; fi; if ! /bin/mv $PUTBACK $DRIVER; then if [ -e $OLD ] && /bin/mv $OLD $DRIVER; then echo \"put-back failed: could not rename $PUTBACK into place; the driver it was to replace is back in place\" >&2; else echo \"put-back failed: could not rename $PUTBACK into place, and no driver is in place; the driver it was to replace, if there was one, is $OLD: put it back with sudo /bin/mv $OLD $DRIVER\" >&2; fi; exit 1; fi; /bin/rm -rf $OLD || echo \"put-back: the saved copy is in place as $DRIVER, but $OLD (the driver it replaced) could not be removed; remove it with sudo /bin/rm -rf $OLD\" >&2; $PB_RESTART || echo \"put-back: the saved copy is in place as $DRIVER, but Core Audio was not restarted; run sudo /usr/bin/killall coreaudiod\" >&2; echo \"put-back: $SAVED is in place as $DRIVER\" || true"
PUT_BACK="sudo /bin/sh -c '$PUT_BACK_BODY'"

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
    case " $STOP_AT " in
        *" $1 "*)
            if [ "$CLOSE_AT_STOP" = yes ]; then
                exec >&- 2>&-
            fi
            kill -INT $$
            ;;
    esac
}

# Refuses unless folder $1 is owned by $OWNER_UID (root; the test seam's
# user in a sandbox) and not writable by group or other: in a folder other
# users can change, one of them could swap the checked root-owned copy for
# another between the check and the rename into place. stat -f is the form
# macOS's /usr/bin/stat takes (this script runs only on macOS).
safe_folder() {
    if ! INFO="$(/usr/bin/stat -f '%u %Su %Lp' "$1")"; then
        echo "could not read the owner and mode of $1: refusing to install" >&2
        exit 1
    fi
    F_UID="${INFO%% *}"
    F_MODE="${INFO##* }"
    F_USER="${INFO#* }"
    F_USER="${F_USER% *}"
    # %Lp is octal with no leading zeros (mode 0002 reads as 2), so the
    # group and other write bits are tested as a number, not as digits.
    case "$F_MODE" in
        '' | *[!0-7]*)
            echo "could not read the mode of $1: refusing to install" >&2
            exit 1
            ;;
    esac
    F_MODE="$(printf '%04o' "$((0$F_MODE))")"
    if [ "$F_UID" != "$OWNER_UID" ] || [ $((0$F_MODE & 022)) -ne 0 ]; then
        echo "$1 is owned by $F_USER with mode $F_MODE: the installer will not install into a folder other users can change (it must be owned by $OWNER_NAME and not writable by group or other); refusing to install" >&2
        exit 1
    fi
    # An access list can let other users add or remove what is in the
    # folder whatever its mode bits say. find -maxdepth 0 -acl (macOS's
    # find) tests the folder itself.
    if ! F_ACL="$(/usr/bin/find "$1" -maxdepth 0 -acl -print)"; then
        echo "could not read the access list of $1: refusing to install" >&2
        exit 1
    fi
    if [ -n "$F_ACL" ]; then
        echo "$1 has an access list (ACL; see it with: ls -led $1): the installer will not install into a folder with an access list, which can let other users change what is in it; refusing to install" >&2
        exit 1
    fi
}

# Clears what a copy can carry beyond its bytes, on the tree at $1: ACLs
# (chmod -N), setuid, setgid and sticky bits, and group and other write;
# and, as far as it can, extended attributes (the copies are made with
# cp -RX, which carries none, but macOS can add some of its own, and may
# not let even root remove them: that is not an error, see xattr_note).
scrub() {
    /bin/chmod -R -N "$1"
    /bin/chmod -R go-w,a-st "$1"
    /usr/bin/xattr -rc "$1" 2>/dev/null || true
}

# Fails, and says what on stderr, if anything in the tree at $1 has an ACL,
# a setuid, setgid or sticky bit, group or other write, or another owner
# than $OWNER_UID (root; the test seam's user in a sandbox): any of these
# would let another user change the installed files. macOS's find has
# -acl, which tests it directly, so nothing is read from ls's output.
tree_clean() {
    if ! BAD="$(/usr/bin/find "$1" \( -acl -o -perm -4000 -o -perm -2000 -o -perm -1000 -o -perm -0020 -o -perm -0002 -o ! -user "$OWNER_UID" \) -print)"; then
        echo "could not look through $1" >&2
        return 1
    fi
    if [ -n "$BAD" ]; then
        echo "these still have an ACL, a special mode bit, group or other write, or another owner than $OWNER_NAME:" >&2
        printf '%s\n' "$BAD" >&2
        return 1
    fi
}

# Names, in one line of output, the extended attributes still on the tree
# at $1 ($2 says which copy), if any. They do not let another user change a
# file, so they are a note and never a refusal; nothing here can fail.
xattr_note() {
    WITH="$(/usr/bin/find "$1" -xattr -print 2>/dev/null)" || WITH=
    [ -n "$WITH" ] || return 0
    LINE=
    NL='
'
    OLD_IFS=$IFS
    set -f
    IFS=$NL
    for F in $WITH; do
        NAMES="$(/usr/bin/xattr "$F" 2>/dev/null | /usr/bin/tr '\n' ' ')" || NAMES=
        LINE="$LINE $F: ${NAMES:-(names not readable)};"
    done
    IFS=$OLD_IFS
    set +f
    echo "note: extended attributes left on $2 (they do not let another user change it, so the install goes on):$LINE" || true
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

# Writes the put-back command to $PUTBACK_SH, a file beside the saved copy
# (made whole under a temporary name, owned by root, mode 644, then renamed
# in: the folder is root's and no other user can write in it, see
# safe_folder), and sets HOW_BACK to the command to print: the short one
# that runs that file, or, if the file could not be written (or a folder
# is in its place), the whole command as one line. Nothing here can fail
# the install.
write_put_back() {
    HOW_BACK=$PUT_BACK
    if [ -d "$PUTBACK_SH" ] || [ -L "$PUTBACK_SH" ] || [ -L "$PUTBACK_SH_NEW" ]; then
        return 0
    fi
    /bin/rm -rf "$PUTBACK_SH_NEW" 2>/dev/null || return 0
    if (
        umask 022
        printf '%s\n' '#!/bin/sh' \
            '# Written by the installer of the Anyway Card (install.sh).' \
            '# Puts the saved copy of the driver that install replaced back in place' \
            '# and restarts Core Audio. Run as root: sudo /bin/sh THIS-FILE' \
            "$PUT_BACK_BODY" >"$PUTBACK_SH_NEW"
    ) 2>/dev/null &&
        own_root "$PUTBACK_SH_NEW" 2>/dev/null &&
        /bin/chmod -N "$PUTBACK_SH_NEW" 2>/dev/null &&
        /bin/chmod 644 "$PUTBACK_SH_NEW" 2>/dev/null &&
        /bin/mv -f "$PUTBACK_SH_NEW" "$PUTBACK_SH" 2>/dev/null; then
        HOW_BACK="sudo /bin/sh $PUTBACK_SH"
    else
        /bin/rm -rf "$PUTBACK_SH_NEW" 2>/dev/null || true
    fi
}

# Succeeds if a run as root through sudo by uid $2 may install from $3, a
# folder owned by uid $1: only when that owner is the user who ran sudo, or
# root. Another owner could change the bundle, or this script, between the
# checks made as the user and root's copy. Says why on stderr and fails
# otherwise (also when the owner could not be read as a number).
owner_ok() {
    case "$1" in
        '' | *[!0-9]*) ;;
        *)
            if [ "$1" -eq 0 ] || [ "$1" -eq "$2" ]; then
                return 0
            fi
            ;;
    esac
    echo "$3 is owned by uid $1, not by the user who ran sudo (uid $2) or by root: its owner could change what gets installed; refusing to install; nothing changed" >&2
    return 1
}

# Succeeds if a run as root through sudo by uid $2 may trust $1, a folder
# or file of the checkout: owned by that user or by root (owner_ok), not
# writable by its group or by everyone, and with no access list. Otherwise
# another user could change this script or the bundle between the checks
# made as the user and root's copy. Says why on stderr and fails. These are
# the owner, mode and access list as the system reports them: on a volume
# mounted to ignore ownership they say little. The folders above are
# parent_ok's.
checkout_ok() {
    if ! C_INFO="$(/usr/bin/stat -f '%u %Lp' "$1" 2>/dev/null)"; then
        echo "could not read the owner and mode of $1: refusing to install; nothing changed" >&2
        return 1
    fi
    C_MODE="${C_INFO##* }"
    owner_ok "${C_INFO%% *}" "$2" "$1" || return 1
    case "$C_MODE" in
        '' | *[!0-7]*)
            echo "could not read the owner and mode of $1: refusing to install; nothing changed" >&2
            return 1
            ;;
    esac
    if [ $((0$C_MODE & 022)) -ne 0 ]; then
        echo "$1 can be written by its group or by everyone (mode $C_MODE): another user could change what gets installed; take that away (chmod go-w) and run this again; refusing to install; nothing changed" >&2
        return 1
    fi
    if ! C_ACL="$(/usr/bin/find "$1" -maxdepth 0 -acl -print 2>/dev/null)"; then
        echo "could not read the access list of $1: refusing to install; nothing changed" >&2
        return 1
    fi
    if [ -n "$C_ACL" ]; then
        echo "$1 has an access list, which can let another user change what gets installed; look at it with ls -led $1, remove it (chmod -N) and run this again; refusing to install; nothing changed" >&2
        return 1
    fi
}

# Succeeds if $1, a folder above the checkout, cannot be used by another
# user to swap what is below it, $2 being the uid of the user who ran sudo:
# owned by that user or by root (a folder's owner can rename what is in it
# whatever its mode, and in a sticky folder too), and not writable by group
# or other, or sticky (in a sticky folder only an entry's owner, and the
# folder's, can rename or remove it).
# Access lists are not looked at here: macOS puts one on the folders of a
# home folder.
parent_ok() {
    if ! P_INFO="$(/usr/bin/stat -f '%u %p' "$1" 2>/dev/null)"; then
        echo "could not read the owner and mode of $1, a folder above the checkout: refusing to install; nothing changed" >&2
        return 1
    fi
    P_UID="${P_INFO%% *}"
    P_MODE="${P_INFO##* }"
    case "$P_UID" in
        '' | *[!0-9]*) P_UID=unreadable ;;
    esac
    case "$2" in
        '' | *[!0-9]*) P_UID=unreadable ;;
    esac
    if [ "$P_UID" = unreadable ] || { [ "$P_UID" -ne 0 ] && [ "$P_UID" -ne "$2" ]; }; then
        echo "$1, a folder above the checkout, is owned by uid $P_UID, not by the user who ran sudo (uid $2) or by root: its owner could swap what gets installed; refusing to install; nothing changed" >&2
        return 1
    fi
    case "$P_MODE" in
        '' | *[!0-7]*)
            echo "could not read the mode of $1, a folder above the checkout: refusing to install; nothing changed" >&2
            return 1
            ;;
    esac
    if [ $((0$P_MODE & 022)) -ne 0 ] && [ $((0$P_MODE & 01000)) -eq 0 ]; then
        echo "$1, a folder above the checkout, can be written by its group or by everyone and is not sticky: another user could swap what gets installed; refusing to install; nothing changed" >&2
        return 1
    fi
}

# The whole check of the checkout for a run as root, $1 being the uid of
# the user who ran sudo (or, in a root shell, the owner of this script's
# folder): this script is not a symbolic link, nor are the build folder
# and the bundle; this script, its folder, the build folder and the bundle
# pass checkout_ok; and every folder above them, up to /, passes
# parent_ok. (What is inside the bundle is looked through by the early
# checks. With no bundle built, they say so.)
checkout_checks() {
    BUILD_DIR="$(/usr/bin/dirname "$SRC")"
    for F in "$SELF" "$BUILD_DIR" "$SRC"; do
        if [ -L "$F" ]; then
            echo "$F is a symbolic link: refusing to install; nothing changed" >&2
            return 1
        fi
    done
    for F in "$HERE" "$SELF" "$BUILD_DIR" "$SRC"; do
        if [ "$F" = "$HERE" ] || [ "$F" = "$SELF" ] || [ -e "$F" ]; then
            checkout_ok "$F" "$1" || return 1
        fi
    done
    for F in "$HERE" "$BUILD_DIR"; do
        if [ ! -e "$F" ]; then
            continue
        fi
        while [ "$F" != / ]; do
            F="$(/usr/bin/dirname "$F")"
            parent_ok "$F" "$1" || return 1
        done
    done
}

if [ "$TEST_ONLY" = parent-ok ]; then
    if parent_ok "$TEST_DIR" "$TEST_EXPECT_UID"; then
        exit 0
    fi
    exit 1
fi
if [ "$TEST_ONLY" = checkout-checks ]; then
    if checkout_checks "$TEST_EXPECT_UID"; then
        exit 0
    fi
    exit 1
fi
if [ "$TEST_ONLY" = here ]; then
    echo "$HERE"
    exit 0
fi
if [ "$TEST_ONLY" = checkout-ok ]; then
    if checkout_ok "$TEST_DIR" "$TEST_EXPECT_UID"; then
        exit 0
    fi
    exit 1
fi
if [ "$TEST_ONLY" = owner-ok ]; then
    if owner_ok "${TEST_OWNERS%% *}" "${TEST_OWNERS##* }" "$HERE"; then
        exit 0
    fi
    exit 1
fi
if [ "$TEST_ONLY" = check-saved ]; then
    if /bin/sh -c "$SAVED_OK"; then
        exit 0
    fi
    exit 1
fi
if [ "$TEST_ONLY" = tree-clean ]; then
    OWNER_UID="${TEST_EXPECT_UID:-$OWNER_UID}"
    if tree_clean "$TEST_DIR"; then
        exit 0
    fi
    exit 1
fi
if [ "$TEST_ONLY" = put-back ]; then
    if /bin/sh -c "$PUT_BACK_BODY"; then
        exit 0
    fi
    exit 1
fi

# The SHA-256 of binary $1, or nothing when it cannot be read.
sha() {
    /usr/bin/shasum -a 256 "$1" 2>/dev/null | /usr/bin/awk '{ print $1 }'
}

# The SHA-256 of the whole tree at folder $1: every folder's path, and
# every regular file's path and contents, in a stable order (paths relative
# to $1), then a space and the SHA-256 of its Contents/MacOS/Anyway (- if
# there is none), both from the one reading of each file. Prints nothing, and fails, if the tree holds anything that is not
# a folder or a regular file (a symbolic link, say) or a name with a line
# break, or cannot be read whole.
tree_sum() (
    cd "$1" || exit 1
    NL='
'
    ODD="$(/usr/bin/find . \( ! -type f ! -type d \) -o -name "*$NL*")" || exit 1
    [ -z "$ODD" ] || exit 1
    DIRS="$(/usr/bin/find . -type d | LC_ALL=C /usr/bin/sort)" || exit 1
    FILES="$(/usr/bin/find . -type f | LC_ALL=C /usr/bin/sort)" || exit 1
    LISTING=
    set -f
    IFS=$NL
    for F in $DIRS; do
        LISTING="$LISTING
folder $F"
    done
    BIN_SUM=-
    for F in $FILES; do
        S="$(/usr/bin/shasum -a 256 <"$F" | /usr/bin/awk '{ print $1 }')" || exit 1
        [ "${#S}" -eq 64 ] || exit 1
        LISTING="$LISTING
file $S $F"
        if [ "$F" = ./Contents/MacOS/Anyway ]; then
            BIN_SUM=$S
        fi
    done
    TREE="$(printf '%s\n' "$LISTING" | /usr/bin/shasum -a 256 | /usr/bin/awk '{ print $1 }')" || exit 1
    [ "${#TREE}" -eq 64 ] || exit 1
    printf '%s %s\n' "$TREE" "$BIN_SUM"
)

# ---- shared check: begin ----
# This text, from the begin line to the end line, is the same in build.sh
# and install.sh, so that build.sh --check and the installer give the same
# verdict without root running build.sh; tests/install_sandbox.sh fails if
# the two copies differ.
# Text that is in the plug-in only with its test-hooks feature: the panic a
# test can ask of the ticker and a test's refused spawn (plugin/src/ticker.rs).
HOOK_TEXT_1="a ticker panic for a test"
HOOK_TEXT_2="refused for a test"

# Succeeds if binary $1 carries no test-hook text and exports only
# AnywayCard_Create; otherwise says why on stderr and fails.
check() {
    if ! TEXT="$(/usr/bin/strings -a "$1")"; then
        echo "could not read the text in $1" >&2
        return 1
    fi
    if printf '%s\n' "$TEXT" | /usr/bin/grep -F -e "$HOOK_TEXT_1" -e "$HOOK_TEXT_2" >/dev/null; then
        echo "$1 carries the plug-in's test hooks (built with its test-hooks feature)" >&2
        return 1
    fi
    if ! EXPORTS="$(/usr/bin/nm -gU "$1")"; then
        echo "could not read the symbols of $1" >&2
        return 1
    fi
    NAMES="$(printf '%s\n' "$EXPORTS" | /usr/bin/awk '{ print $NF }')"
    if [ "$NAMES" != "_AnywayCard_Create" ]; then
        echo "$1 exports more or other than AnywayCard_Create:" >&2
        printf '%s\n' "$NAMES" >&2
        return 1
    fi
}
# ---- shared check: end ----

# The checks of the bundle at $1 that need no root, for a clear answer
# before anything is touched (what counts is the same checks on the
# root-owned copy in step 1). Says why on stderr and exits 1 on a refusal;
# otherwise prints the whole tree's SHA-256 and the binary's (tree_sum).
# When this script runs as root through sudo, these reads are made as the
# user who ran sudo (see early_how); with no such user, as root.
early_checks() {
    SRC=$1
    BIN="$SRC/Contents/MacOS/Anyway"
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
    # Anything in the bundle that another user can write (group or other
    # write, an access list, or an owner other than the bundle's own or
    # root) could be swapped between these checks and root's copy.
    SRC_UID="$(/usr/bin/stat -f '%u' "$SRC" 2>/dev/null)" || SRC_UID=
    case "$SRC_UID" in
        '' | *[!0-9]*)
            echo "could not read the owner of $SRC: refusing to install it" >&2
            exit 1
            ;;
    esac
    if ! LOOSE="$(/usr/bin/find "$SRC" \( -acl -o -perm -0020 -o -perm -0002 -o ! \( -user "$SRC_UID" -o -user 0 \) \) -print)"; then
        echo "could not look through all of $SRC for what other users can write: refusing to install it" >&2
        exit 1
    fi
    if [ -n "$LOOSE" ]; then
        echo "$SRC holds files or folders with an access list, group or other write, or another owner than the bundle's: another user could change what gets installed; refusing to install it; run $HERE/build.sh" >&2
        echo "$LOOSE" >&2
        exit 1
    fi
    # A bundle build.sh refused, or one assembled some other way, must not
    # replace a working driver. (These checks on the source are for a clear
    # answer without root; what counts is the same checks on the root-owned
    # copy in step 1.)
    if [ ! -f "$BIN" ]; then
        echo "$BIN is missing or not a file: refusing to install $SRC; run $HERE/build.sh" >&2
        exit 1
    fi
    if ! /usr/bin/codesign --verify "$SRC"; then
        echo "$SRC does not pass codesign --verify: refusing to install it; run $HERE/build.sh" >&2
        exit 1
    fi
    if ! check "$BIN"; then
        echo "$BIN fails the check of the binary (the same as build.sh --check): refusing to install $SRC; run $HERE/build.sh" >&2
        exit 1
    fi
    echo "$BIN: no test hooks, exports only AnywayCard_Create" >&2
    # The binary's SHA-256 (printed, and what decides "the same build") comes
    # from the same reading as the whole tree's, which step 1 compares with the
    # root-owned copy: both describe the bytes that get installed.
    TREE_SUM="$(tree_sum "$SRC")" || TREE_SUM=
    if [ -z "$TREE_SUM" ]; then
        echo "$SRC holds something that is not a folder or a regular file, or a name with a line break, or could not be read whole: refusing to install it; run $HERE/build.sh" >&2
        exit 1
    fi
    if [ "${TREE_SUM#* }" = - ]; then
        echo "could not take the SHA-256 of $BIN: refusing to install it" >&2
        exit 1
    fi
    printf '%s\n' "$TREE_SUM"
}

# How the early checks are run, for a run whose uid is $1 and whose
# SUDO_UID is $2: "as this user" when not root; "as uid N" when root
# through sudo by user N, so that root reads nothing in the user's folder
# before its own copy; "as root" when root with no such user (a root shell,
# or sudo from root). Fails on a SUDO_UID that is not a number.
early_how() {
    if [ "$1" -ne 0 ]; then
        echo "as this user"
        return 0
    fi
    case "$2" in
        '')
            echo "as root"
            return 0
            ;;
        *[!0-9]*)
            echo "SUDO_UID is set but is not a number ($2): refusing to install; nothing changed" >&2
            return 1
            ;;
    esac
    N="$(printf '%s\n' "$2" | /usr/bin/sed 's/^0*//')"
    if [ -z "$N" ]; then
        echo "as root"
    else
        echo "as uid $N"
    fi
}

# Succeeds if $1, what the early checks printed, is exactly their one line
# (the SHA-256s); otherwise says so on stderr and fails.
early_output_ok() {
    case "$1" in
        *'
'*) ;;
        *)
            if printf '%s\n' "$1" | /usr/bin/grep -E '^[0-9a-f]{64} [0-9a-f]{64}$' >/dev/null; then
                return 0
            fi
            ;;
    esac
    echo "the early checks printed something unexpected (not exactly one line with the SHA-256s)" >&2
    return 1
}
if [ "$TEST_ONLY" = early-output ]; then
    if early_output_ok "$TEST_EARLY_OUTPUT"; then
        exit 0
    fi
    exit 1
fi
if [ "$TEST_ONLY" = early-how ]; then
    early_how 0 "${SUDO_UID:-}"
    exit $?
fi
if [ -n "$EARLY_ONLY" ]; then
    early_checks "$EARLY_ONLY"
    exit 0
fi

HOW="$(early_how "$(/usr/bin/id -u)" "${SUDO_UID:-}")" || exit 1
case "$HOW" in
    "as uid "*)
        DROP_UID="${HOW#as uid }"
        # This script, its folder, the build folder and the bundle are
        # that user's or root's, and no one else can write to them or
        # swap them.
        checkout_checks "$DROP_UID" || exit 1
        echo "checking $SRC as the user who ran sudo (uid $DROP_UID)"
        # sudo resets the environment; every path here is absolute.
        if ! TREE_SUM="$(/usr/bin/sudo -n -u "#$DROP_UID" -- /bin/sh "$SELF" --early-checks "$SRC")"; then
            echo "the checks of $SRC, run as uid $DROP_UID, refused it or could not be run: refusing to install; nothing changed" >&2
            exit 1
        fi
        ;;
    "as root")
        # A root shell, with no user to compare with: the same check,
        # against the owner of this script's folder.
        HERE_UID="$(/usr/bin/stat -f '%u' "$HERE" 2>/dev/null)" || HERE_UID=
        checkout_checks "$HERE_UID" || exit 1
        TREE_SUM="$(early_checks "$SRC")" || exit 1
        ;;
    *)
        TREE_SUM="$(early_checks "$SRC")" || exit 1
        ;;
esac
if ! early_output_ok "$TREE_SUM"; then
    echo "the checks of $SRC: refusing to install; nothing changed" >&2
    exit 1
fi
SUM="${TREE_SUM#* }"
point source-hashed
echo "binary SHA-256: $SUM"

if [ -z "$SANDBOX" ] && [ "$(/usr/bin/id -u)" -ne 0 ]; then
    echo "install.sh must run as root: sudo $HERE/install.sh" >&2
    exit 1
fi
for P in "$PLUGINS" "$HAL" "$DRIVER" "$SPIKE" "$LEGACY" "$LEGACY_HAL_NEW" "$LEGACY_HAL_OLD" "$LEGACY_OLD" "$LEGACY_NEW" "$HAL_NEW" "$HAL_OLD" "$NEW" "$OLD" "$SAVED" "$SAVING" "$SAVED_OLD" "$PUTBACK" "$PUTBACK_SH" "$PUTBACK_SH_NEW"; do
    if [ -L "$P" ]; then
        echo "$P is a symbolic link: refusing to install; nothing changed" >&2
        exit 1
    fi
done
for P in "$PLUGINS" "$HAL"; do
    if [ -e "$P" ]; then
        safe_folder "$P"
    fi
done
for P in "$LEGACY_OLD" "$LEGACY_HAL_OLD"; do
    if [ -e "$P" ]; then
        echo "$P exists: an install of the first generation of the driver (Paradiso.driver) was stopped part-way. Nothing changed." >&2
        if [ -e "$LEGACY" ]; then
            echo "$LEGACY is in place; once it works, or if you do not need it, remove the leftover: sudo /bin/rm -rf $P" >&2
        else
            echo "No first-generation driver is in place; to put that one back: sudo /bin/mv $P $LEGACY, or remove the leftover with sudo /bin/rm -rf $P and run this again" >&2
        fi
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
if [ -e "$SAVED_OLD" ]; then
    echo "$SAVED_OLD exists: an install was stopped part-way while it replaced the saved copy. Nothing changed." >&2
    if [ -e "$SAVED" ]; then
        echo "$SAVED is the newer saved copy and $SAVED_OLD the one it replaced; move elsewhere whichever you want to keep, then remove the leftover: sudo /bin/rm -rf $SAVED_OLD" >&2
    else
        echo "No saved copy is in place; to put it back: sudo /bin/mv $SAVED_OLD $SAVED" >&2
    fi
    exit 1
fi

# 0. Say what will happen, and give a moment to stop.
SAVE=no
# How far the run has gone, for the trap below.
#   STAGE: staging (step 1), saving (step 2), swapping (step 3, until the
#   new driver is renamed in), installed (the new driver is in place),
#   restarting (Core Audio is being restarted).
#   SAVE_STAGE: none, making (the copy being made), made (it is whole),
#   setting-aside (the earlier saved copy is being renamed aside), placing
#   (the new copy is being renamed in).
STAGE=staging
SAVE_STAGE=none
if [ -d "$DRIVER" ]; then
    INSTALLED_SUM="$(sha "$DRIVER/Contents/MacOS/Anyway")"
    # The same build only if the whole bundle is the same, not the binary
    # alone: a driver that differs in Info.plist is saved.
    INSTALLED_TREE="$(tree_sum "$DRIVER")" || INSTALLED_TREE=
    if [ -n "$INSTALLED_TREE" ] && [ "$INSTALLED_TREE" = "$TREE_SUM" ]; then
        echo "The installed driver is this same build (the same SHA-256 of the whole bundle): it is not saved; $SAVED is left as it is."
    else
        SAVE=yes
        echo "The installed driver (binary SHA-256 ${INSTALLED_SUM:-unreadable}) will be saved as $SAVED."
        if [ -d "$SAVED" ]; then
            SAVED_SUM="$(sha "$SAVED/Contents/MacOS/Anyway")"
            SAVED_DATE="$(/usr/bin/stat -f '%Sm' "$SAVED" 2>/dev/null || true)"
            echo "That REPLACES the copy saved there now: binary SHA-256 ${SAVED_SUM:-unreadable}, saved ${SAVED_DATE:-at an unknown time}."
            echo "To keep it, stop now (Ctrl-C) and copy it elsewhere first."
        fi
    fi
else
    echo "No driver is installed: nothing to save; $SAVED is left as it is."
fi
if [ -e "$LEGACY" ]; then
    echo "The first-generation driver $LEGACY (before the rename to Anyway Card) is installed. It is removed once the new driver is in place, so that Core Audio does not show two sound cards; it is not saved. Programs that chose the card by its device identifier keep working (the identifier is kept for one release); a bridge or card tool of the first generation can no longer attach."
fi
LEGACY_SAVED="$PLUGINS/Paradiso.driver.previous"
LEGACY_PUTBACK="$PLUGINS/Paradiso.driver.put-back.sh"
if [ -e "$LEGACY_SAVED" ] || [ -e "$LEGACY_PUTBACK" ]; then
    echo "The first generation's saved copy or put-back file is here ($LEGACY_SAVED, $LEGACY_PUTBACK) and is left in place. Do NOT run that put-back file: it would install Paradiso.driver beside Anyway.driver, two cards with the same device identifier. To remove them: sudo /bin/rm -rf $LEGACY_SAVED $LEGACY_PUTBACK"
fi
echo "Stop anyway card and the bench, and quit programs using the Anyway Card, before going on."
echo "This restarts Core Audio: all sound on this Mac stops for a moment."
echo "Going on in $PAUSE s; Ctrl-C now stops this with nothing changed."
/bin/sleep "$PAUSE"

# From here on a failure or an interruption is handled by finish, which
# acts on the stage reached.

# The trap's messages are kept and printed once its work is done, and a
# print that fails (the terminal gone) is ignored: no message can stop the
# putting back.
NOTES=
note() {
    NOTES="$NOTES$1
"
}
say_notes() {
    printf '%s' "$NOTES" >&2 || true
    NOTES=
}

# Before the new driver is in place: the installed driver and the saved
# copy go back to what they were, and the half-made copies are removed.
stopped_before_install() {
    /bin/rm -rf "$NEW" || true
    if [ -e "$DRIVER" ]; then
        note "stopped before the new driver was put in place: the installed driver is untouched"
    elif [ -e "$OLD" ]; then
        if /bin/mv "$OLD" "$DRIVER"; then
            note "stopped part-way: the old driver is back in place as $DRIVER"
        else
            note "stopped part-way, and could not put the old driver back: it is $OLD; run: sudo /bin/mv $OLD $DRIVER && sudo /usr/bin/killall coreaudiod"
        fi
    else
        note "stopped before the new driver was put in place: no driver was installed, and none is"
    fi
    point put-back
    # A rename that a signal came during has been made when this runs (the
    # trap waits for it), but the stage was not yet updated: whether it was
    # made is read from what is on disk. .Anyway.driver.previous.old
    # cannot be left from before (that refuses above), and the new copy
    # existed, whole, until it was renamed in.
    case "$SAVE_STAGE" in
        making | made)
            /bin/rm -rf "$SAVING" || true
            note "the saved copy is as it was"
            ;;
        setting-aside | placing)
            if [ "$SAVE_STAGE" = placing ] && [ ! -e "$SAVING" ] &&
                ! /bin/mv "$SAVED" "$SAVING"; then
                note "could not put the saved copy back as it was: $SAVED is a copy of the installed driver, and the copy saved before it is $SAVED_OLD; to put that one back, run: sudo /bin/mv $SAVED $SAVING && sudo /bin/mv $SAVED_OLD $SAVED && sudo /bin/rm -rf $SAVING"
            elif [ -e "$SAVED_OLD" ] && ! /bin/mv "$SAVED_OLD" "$SAVED"; then
                note "could not put the saved copy back: it is $SAVED_OLD; run: sudo /bin/mv $SAVED_OLD $SAVED && sudo /bin/rm -rf $SAVING"
            else
                /bin/rm -rf "$SAVING" || true
                note "the saved copy is as it was"
            fi
            ;;
    esac
}

# Once the new driver is in place: what is left over is removed, and the
# person is told to restart Core Audio and how to go back.
stopped_after_install() {
    if /bin/rm -rf "$OLD" "$SAVED_OLD" "$SPIKE" "$LEGACY" "$LEGACY_HAL_NEW" "$LEGACY_NEW"; then
        LEFT=
    else
        LEFT="and remove what is left over: sudo /bin/rm -rf $OLD $SAVED_OLD $SPIKE $LEGACY $LEGACY_HAL_NEW $LEGACY_NEW"
    fi
    if [ "$STAGE" = restarting ]; then
        WHAT="Core Audio may not have been restarted"
    else
        WHAT="Core Audio was not restarted"
    fi
    note "stopped after the new driver was put in place: the new driver is in place as $DRIVER, but $WHAT, so the driver it replaced may still be loaded. Run: sudo /usr/bin/killall coreaudiod (if that does nothing: sudo /usr/bin/killall -9 coreaudiod)"
    if [ -n "$LEFT" ]; then
        note "$LEFT"
    fi
    if [ -d "$SAVED" ]; then
        write_put_back
        note "the saved copy is $SAVED (binary SHA-256 $(sha "$SAVED/Contents/MacOS/Anyway" || true)); to put it back:"
        note "  $HOW_BACK"
    fi
}

# The exit status comes in as $1 (the EXIT trap passes $?), so that
# ignoring the signals can be the first thing done: neither a second Ctrl-C
# nor a lost terminal or reader may stop the putting back.
finish() {
    trap '' INT TERM HUP PIPE
    RC=$1
    trap - EXIT
    point finish-start
    if [ "$RC" -ne 0 ]; then
        # As above: a signal during the rename of the new copy into HAL
        # runs this once the rename is made. In step 3 nothing removes the
        # new copy, so it is gone only if it was renamed in.
        if [ "$STAGE" = swapping ] && [ ! -e "$NEW" ] && [ -e "$DRIVER" ]; then
            STAGE=installed
        fi
        case "$STAGE" in
            installed | restarting) stopped_after_install ;;
            *) stopped_before_install ;;
        esac
        say_notes
    fi
    exit "$RC"
}
# Each signal's own trap ignores the signals before it exits, so the EXIT
# trap starts with them ignored. PIPE (output to a reader that has gone)
# goes the same way, rather than end the script between two renames.
trap 'finish "$?"' EXIT
trap 'trap "" INT TERM HUP PIPE; exit 130' INT
trap 'trap "" INT TERM HUP PIPE; exit 143' TERM
trap 'trap "" INT TERM HUP PIPE; exit 129' HUP
trap 'trap "" INT TERM HUP PIPE; exit 141' PIPE

/bin/mkdir -p "$HAL"
safe_folder "$PLUGINS"
safe_folder "$HAL"
/bin/rm -rf "$HAL_NEW"

# 1. Copy the new bundle in under a temporary name, out of any user's
# reach, and check those bytes: the whole tree is the one checked, so they
# are the ones that get installed.
/bin/rm -rf "$NEW"
/bin/cp -RX "$SRC" "$NEW"
if [ -L "$NEW" ] ||
    ! COPIED_LINKS="$(/usr/bin/find "$NEW" -type l)" ||
    [ -n "$COPIED_LINKS" ]; then
    # Removes the links themselves, not what they point at.
    /bin/rm -rf "$NEW"
    echo "the copy holds symbolic links, or could not be looked through: refusing to install; the installed driver and the saved copy are untouched" >&2
    exit 1
fi
own_root "$NEW"
scrub "$NEW"
point copied
if [ "$(tree_sum "$NEW")" != "$TREE_SUM" ] ||
    [ ! -f "$NEW/Contents/MacOS/Anyway" ] ||
    ! tree_clean "$NEW" ||
    ! /usr/bin/codesign --verify "$NEW" ||
    ! check "$NEW/Contents/MacOS/Anyway"; then
    /bin/rm -rf "$NEW"
    echo "the copy is not the bundle checked: refusing to install; the installed driver and the saved copy are untouched" >&2
    exit 1
fi
xattr_note "$NEW" "the new copy, $NEW"

# 2. Save the installed driver: made whole under a temporary name, then
# renamed in; the earlier saved copy is set aside, and removed in step 3.
if [ "$SAVE" = yes ]; then
    STAGE=saving
    SAVE_STAGE=making
    /bin/rm -rf "$SAVING"
    /bin/cp -RX "$DRIVER" "$SAVING"
    own_root "$SAVING"
    scrub "$SAVING"
    if ! tree_clean "$SAVING"; then
        echo "the saved copy could not be cleaned of ACLs, special mode bits or group or other write: refusing to install; the installed driver and the saved copy are untouched" >&2
        exit 1
    fi
    xattr_note "$SAVING" "the saved copy, $SAVING"
    SAVE_STAGE=made
    point save-made
    if [ -e "$SAVED" ]; then
        SAVE_STAGE=setting-aside
        /bin/mv "$SAVED" "$SAVED_OLD"
    fi
    point save-aside
    SAVE_STAGE=placing
    /bin/mv "$SAVING" "$SAVED"
    point save-placed
    echo "saved the installed driver as $SAVED"
fi

# 3. Swap: the old driver steps aside, the new one takes its name.
STAGE=swapping
if [ -e "$DRIVER" ]; then
    /bin/mv "$DRIVER" "$OLD"
fi
point swap-aside
if ! /bin/mv "$NEW" "$DRIVER"; then
    echo "could not move the new driver into place" >&2
    exit 1
fi
STAGE=installed
echo "installed $DRIVER"
point swapped
if ! /bin/rm -rf "$OLD" "$SPIKE"; then
    echo "WARNING: the new driver is installed, but $OLD or $SPIKE could not be removed; remove them: sudo /bin/rm -rf $OLD $SPIKE" >&2
fi
point legacy-removing
if ! /bin/rm -rf "$LEGACY" "$LEGACY_HAL_NEW" "$LEGACY_NEW"; then
    echo "WARNING: the new driver is installed, but the first-generation driver $LEGACY could not be removed, so Core Audio may show two sound cards; remove it: sudo /bin/rm -rf $LEGACY $LEGACY_HAL_NEW $LEGACY_NEW" >&2
fi
point save-removing
if ! /bin/rm -rf "$SAVED_OLD"; then
    echo "WARNING: the new driver is installed, but $SAVED_OLD (the copy saved before) could not be removed; remove it: sudo /bin/rm -rf $SAVED_OLD" >&2
fi
STAGE=restarting
if ! restart_core_audio; then
    echo "WARNING: Core Audio was not restarted (killall coreaudiod failed): the new driver is installed but the old one may still be loaded. Run: sudo /usr/bin/killall coreaudiod (if that does nothing: sudo /usr/bin/killall -9 coreaudiod)" >&2
fi
trap - EXIT INT TERM HUP PIPE
if [ -d "$SAVED" ]; then
    write_put_back
    echo "the saved copy is $SAVED (binary SHA-256 $(sha "$SAVED/Contents/MacOS/Anyway")); to put it back:"
    echo "  $HOW_BACK"
elif [ -f "$PUTBACK_SH" ] && [ ! -L "$PUTBACK_SH" ]; then
    # No saved copy: a put-back file left from before has nothing to put
    # back.
    /bin/rm -f "$PUTBACK_SH" || echo "WARNING: there is no saved copy, but $PUTBACK_SH (the command that put one back) could not be removed; remove it: sudo /bin/rm -f $PUTBACK_SH" >&2
fi
