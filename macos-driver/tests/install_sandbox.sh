#!/bin/sh
# SPDX-License-Identifier: AGPL-3.0-or-later
# Copyright (C) 2026 Chase Fiore
# Checks install.sh's logic against fake bundles in a sandbox folder, never
# against the system: install.sh runs only with its test seam,
#   install.sh --sandbox DIR
# which refuses root and any folder under /Library (see the top of
# install.sh). Run by hand, as yourself (not root), from anywhere:
#   sh macos-driver/tests/install_sandbox.sh [BASE]
# BASE (made if missing; by default a new folder from mktemp -d) gets one
# sandbox per case and the fixtures. It needs the command-line tools (clang,
# codesign, nm, strings) and builds nothing of the driver: the fake bundles
# hold a tiny dylib compiled here and are ad-hoc signed. Prints a PASS or FAIL
# line per check and exits 1 if any check failed.
CDPATH=
set -eu
# Folders made here are 755, as the installer wants them.
umask 022
TESTS="$(cd "$(/usr/bin/dirname "$0")" && pwd)"
D="$(cd "$TESTS/.." && pwd)"
INSTALL="$D/install.sh"
BUILD="$D/build.sh"
if [ "$(/usr/bin/id -u)" -eq 0 ]; then
    echo "run this as yourself, not as root" >&2
    exit 2
fi
if [ $# -ge 1 ]; then
    /bin/mkdir -p "$1"
    BASE="$(cd "$1" && pwd -P)"
else
    BASE="$(cd "$(/usr/bin/mktemp -d)" && pwd -P)"
fi
case "$BASE" in
    / | /Library | /Library/* | /System | /System/*)
        echo "$BASE is a system folder: refusing" >&2
        exit 2
        ;;
esac
echo "sandboxes in $BASE"
FAILS=0
pass() { echo "PASS: $1"; }
SHOWN=
fail() {
    echo "FAIL: $1"
    FAILS=$((FAILS + 1))
    # What install.sh printed, once per sandbox.
    if [ "${S:-}" != "$SHOWN" ] && [ -f "${S:-}/out" ]; then
        SHOWN="$S"
        /usr/bin/tail -n 8 "$S/out" | /usr/bin/sed 's/^/    | /'
    fi
}
# check DESCRIPTION COMMAND...: PASS if the command succeeds.
check() {
    WHAT="$1"
    shift
    if "$@"; then pass "$WHAT"; else fail "$WHAT"; fi
}

# Fixtures: dylibs (A, B, C are three different good builds) and bundles.
FIX="$BASE/fixtures"
/bin/rm -rf "$FIX"
/bin/mkdir -p "$FIX"
cc_lib() { # NAME SOURCE
    printf '%s\n' "$2" >"$FIX/$1.c"
    /usr/bin/clang -dynamiclib -o "$FIX/$1.dylib" "$FIX/$1.c"
}
cc_lib A 'int AnywayCard_Create(void) { return 1; }'
cc_lib B 'int AnywayCard_Create(void) { return 2; }'
cc_lib C 'int AnywayCard_Create(void) { return 3; }'
cc_lib hooks 'int AnywayCard_Create(void) { volatile const char *t = "a ticker panic for a test"; return t[0]; }'
cc_lib hooks2 'int AnywayCard_Create(void) { volatile const char *t = "spawn refused for a test"; return t[0]; }'
cc_lib exports 'int AnywayCard_Create(void) { return 0; } int AnywayCard_Other(void) { return 1; }'
cc_lib noexport '__attribute__((visibility("hidden"))) int AnywayCard_Create(void) { return 0; }'
mk_bundle() { # NAME DYLIB
    B="$FIX/$1.driver"
    /bin/mkdir -p "$B/Contents/MacOS"
    /bin/cp "$FIX/$2.dylib" "$B/Contents/MacOS/Anyway"
    /bin/cp "$D/Info.plist" "$B/Contents/Info.plist"
    /usr/bin/codesign --force --sign - "$B" 2>/dev/null
}
for N in A B C hooks hooks2 exports noexport; do
    mk_bundle "$N" "$N"
done
# C with a symbolic link inside, signed with it.
mk_bundle Clink C
/bin/mkdir -p "$FIX/Clink.driver/Contents/Resources"
/bin/ln -s /tmp "$FIX/Clink.driver/Contents/Resources/link"
/usr/bin/codesign --force --sign - "$FIX/Clink.driver" 2>/dev/null

# new_sandbox NAME [SAVED INSTALLED SOURCE]: a fresh sandbox; each of the
# three is a fixture name or - for none.
new_sandbox() {
    S="$BASE/$1"
    # A folder an earlier run left unreadable (mode 0002, say) is opened
    # up first, so that it can be removed.
    if [ -d "$S" ]; then /bin/chmod -R u+rwx "$S" 2>/dev/null || true; fi
    /bin/rm -rf "$S"
    /bin/mkdir -p "$S/build" "$S/Plug-Ins"
    P="$S/Plug-Ins"
    if [ "${2:--}" != - ]; then /bin/cp -R "$FIX/$2.driver" "$P/Anyway.driver.previous"; fi
    if [ "${3:--}" != - ]; then
        /bin/mkdir -p "$P/HAL"
        /bin/cp -R "$FIX/$3.driver" "$P/HAL/Anyway.driver"
    fi
    if [ "${4:--}" != - ]; then /bin/cp -R "$FIX/$4.driver" "$S/build/Anyway.driver"; fi
}
# run_install [ENV=VALUE...]: runs install.sh on the sandbox $S; RC is its
# exit code, $S/out what it printed.
run_install() {
    RC=0
    /usr/bin/env "$@" /bin/sh "$INSTALL" --sandbox "$S" >"$S/out" 2>&1 || RC=$?
}
# run_install_waiting POINT ACTION [ENV=VALUE...]: as run_install with
# ANYWAY_CARD_TEST_WAIT=POINT; when the script waits there, runs the shell
# function ACTION, then lets it go on.
run_install_waiting() {
    WPOINT="$1"
    ACTION="$2"
    shift 2
    RC=0
    # A job started with & ignores SIGINT, and a shell cannot trap a signal
    # ignored when it started: perl puts SIGINT back to its default first,
    # so that ANYWAY_CARD_TEST_STOP's Ctrl-C reaches install.sh's trap.
    /usr/bin/env ANYWAY_CARD_TEST_WAIT="$WPOINT" "$@" /usr/bin/perl -e '$SIG{INT} = "DEFAULT"; exec @ARGV or die' /bin/sh "$INSTALL" --sandbox "$S" >"$S/out" 2>&1 &
    PID=$!
    N=0
    while [ ! -e "$S/wait.$WPOINT" ] && [ $N -lt 300 ] && /bin/kill -0 "$PID" 2>/dev/null; do
        /bin/sleep 0.1
        N=$((N + 1))
    done
    if [ -e "$S/wait.$WPOINT" ]; then
        "$ACTION"
        /bin/rm -f "$S/wait.$WPOINT"
    else
        echo "  (install.sh never reached the point $WPOINT)" >>"$S/out"
    fi
    wait "$PID" || RC=$?
}
is() { /usr/bin/diff -r "$1" "$FIX/$2.driver" >/dev/null 2>&1; } # PATH FIXTURE: same tree
whole() { [ -f "$1/Contents/Info.plist" ] && [ -f "$1/Contents/MacOS/Anyway" ] && /usr/bin/codesign --verify "$1" 2>/dev/null; }
absent() { [ ! -e "$1" ] && [ ! -L "$1" ]; }
no_leftovers() {
    absent "$P/.Anyway.driver.new" && absent "$P/.Anyway.driver.old" &&
        absent "$P/.Anyway.driver.previous.new" && absent "$P/.Anyway.driver.previous.old"
}
failed() { [ "$RC" -ne 0 ]; }
ok() { [ "$RC" -eq 0 ]; }
said() { /usr/bin/grep -F -e "$1" "$S/out" >/dev/null; }

echo "== installs"
new_sandbox clean - - C
run_install
check "clean install into an empty sandbox: exit 0" ok
check "clean install: the driver is the new bundle" is "$P/HAL/Anyway.driver" C
check "clean install: no saved copy, no leftovers" sh -c '[ ! -e "$1" ]' - "$P/Anyway.driver.previous"
check "clean install: no leftovers" no_leftovers

new_sandbox over A B C
run_install
check "install over B (saved A): exit 0" ok
check "install over B: the driver is C" is "$P/HAL/Anyway.driver" C
check "install over B: B is the saved copy" is "$P/Anyway.driver.previous" B
check "install over B: no leftovers" no_leftovers

new_sandbox same A C C
run_install
check "repeat install of the same build: exit 0" ok
check "repeat install: the saved copy is still A" is "$P/Anyway.driver.previous" A

echo "== the first generation (Paradiso.driver, before the rename to Anyway Card)"
new_sandbox legacy - - C
/bin/mkdir -p "$P/HAL"
/bin/cp -R "$FIX/B.driver" "$P/HAL/Paradiso.driver"
/bin/cp -R "$FIX/A.driver" "$P/Paradiso.driver.previous"
run_install
check "legacy: exit 0" ok
check "legacy: the new driver is in place" is "$P/HAL/Anyway.driver" C
check "legacy: the first-generation driver is removed" absent "$P/HAL/Paradiso.driver"
check "legacy: no copy of it is saved under the new name" absent "$P/Anyway.driver.previous"
check "legacy: its own saved copy is left alone" is "$P/Paradiso.driver.previous" A
check "legacy: the run says it will remove it" said "first-generation driver"
check "legacy: no leftovers" no_leftovers

new_sandbox legacy_both - B C
/bin/cp -R "$FIX/A.driver" "$P/HAL/Paradiso.driver"
run_install
check "both generations: exit 0" ok
check "both generations: the new driver is C" is "$P/HAL/Anyway.driver" C
check "both generations: B is saved as before" is "$P/Anyway.driver.previous" B
check "both generations: the first-generation driver is gone" absent "$P/HAL/Paradiso.driver"

new_sandbox legacy_old - - C
/bin/mkdir -p "$P/HAL"
/bin/cp -R "$FIX/B.driver" "$P/.Paradiso.driver.old"
run_install
check "a stopped first-generation install: refused" failed
check "a stopped first-generation install: nothing installed" absent "$P/HAL/Anyway.driver"
check "a stopped first-generation install: it says so" said "was stopped part-way"

echo "== finding 1: a new bundle that fails its check leaves saved and installed as they were"
spoil_binary() { printf 'x' >>"$P/.Anyway.driver.new/Contents/MacOS/Anyway"; }
new_sandbox f1 A B C
run_install_waiting copied spoil_binary
check "f1: refused" failed
check "f1: installed is still B" is "$P/HAL/Anyway.driver" B
check "f1: saved is still A" is "$P/Anyway.driver.previous" A
check "f1: no leftovers" no_leftovers

echo "== finding 2: an interrupt in the save never loses the only whole saved copy"
for POINT in save-made save-aside save-placed; do
    new_sandbox "f2-$POINT" A B C
    run_install ANYWAY_CARD_TEST_STOP="$POINT"
    check "f2 $POINT: stopped" failed
    check "f2 $POINT: the saved copy is whole" whole "$P/Anyway.driver.previous"
    check "f2 $POINT: saved is still A" is "$P/Anyway.driver.previous" A
    check "f2 $POINT: installed is still B" is "$P/HAL/Anyway.driver" B
    check "f2 $POINT: no leftovers" no_leftovers
done
# An interrupt while the copy being replaced is removed: what is being
# removed is made half-deleted first (its Info.plist gone), then Ctrl-C.
half_delete() {
    if [ -d "$P/.Anyway.driver.previous.old" ]; then
        /bin/rm -f "$P/.Anyway.driver.previous.old/Contents/Info.plist"
    else
        /bin/rm -f "$P/Anyway.driver.previous/Contents/Info.plist"
    fi
}
new_sandbox f2-save-removing A B C
run_install_waiting save-removing half_delete ANYWAY_CARD_TEST_STOP=save-removing
check "f2 save-removing: stopped" failed
check "f2 save-removing: the saved copy is whole" whole "$P/Anyway.driver.previous"
check "f2 save-removing: saved is B, the driver C replaced" is "$P/Anyway.driver.previous" B
check "f2 save-removing: installed is C" is "$P/HAL/Anyway.driver" C
check "f2 save-removing: no leftovers" no_leftovers
new_sandbox f2-putback A - -
run_install ANYWAY_CARD_TEST_ONLY=check-saved
check "f2 put-back: accepts a whole saved copy" ok
/bin/rm "$P/Anyway.driver.previous/Contents/Info.plist"
run_install ANYWAY_CARD_TEST_ONLY=check-saved
check "f2 put-back: refuses a saved copy missing Info.plist" failed
new_sandbox f2-putback-sig A - -
/bin/rm -r "$P/Anyway.driver.previous/Contents/_CodeSignature"
run_install ANYWAY_CARD_TEST_ONLY=check-saved
check "f2 put-back: refuses a saved copy missing _CodeSignature" failed

new_sandbox f2-first-save - B C
run_install ANYWAY_CARD_TEST_STOP=save-placed
check "f2 first save, stopped once placed: no saved copy, as before" absent "$P/Anyway.driver.previous"
check "f2 first save, stopped once placed: installed is still B" is "$P/HAL/Anyway.driver" B
check "f2 first save, stopped once placed: no leftovers" no_leftovers
new_sandbox f2-left-aside A B C
/bin/mv "$P/Anyway.driver.previous" "$P/.Anyway.driver.previous.old"
run_install
check "f2 a leftover set-aside copy and no saved copy: refused" failed
check "f2 and it says how to put it back" said "sudo /bin/mv $P/.Anyway.driver.previous.old $P/Anyway.driver.previous"
check "f2 and nothing changed" is "$P/.Anyway.driver.previous.old" A
new_sandbox f2-left-both A B C
/bin/cp -R "$P/Anyway.driver.previous" "$P/.Anyway.driver.previous.old"
run_install
check "f2 a leftover set-aside copy beside a saved copy: refused" failed
check "f2 and it says how to remove the leftover" said "sudo /bin/rm -rf $P/.Anyway.driver.previous.old"

echo "== finding 3: an interrupt after the swap says the new driver is in place"
new_sandbox f3-between A B C
run_install ANYWAY_CARD_TEST_STOP=swap-aside
check "f3 stopped between the two renames: B is back in place" is "$P/HAL/Anyway.driver" B
check "f3 stopped between the two renames: saved is still A" is "$P/Anyway.driver.previous" A
check "f3 stopped between the two renames: says the old driver is back" said "the old driver is back in place"
check "f3 stopped between the two renames: no leftovers" no_leftovers
new_sandbox f3 A B C
run_install ANYWAY_CARD_TEST_STOP=swapped
check "f3: stopped" failed
check "f3: installed is C" is "$P/HAL/Anyway.driver" C
check "f3: says the new driver is in place" said "the new driver is in place"
check "f3: says to restart Core Audio" said "killall coreaudiod"
check "f3: does not say the old one is in place" sh -c '! /usr/bin/grep -F "the old one" "$1" >/dev/null' - "$S/out"
check "f3: no leftovers" no_leftovers

echo "== finding 4: the root-owned copy must be the whole tree that was checked"
spoil_plist() { printf '<!-- changed -->\n' >>"$P/.Anyway.driver.new/Contents/Info.plist"; }
add_unsealed() { printf 'x\n' >"$P/.Anyway.driver.new/Contents/.DS_Store"; }
add_link() {
    /bin/mkdir -p "$P/.Anyway.driver.new/Contents/Resources"
    /bin/ln -s /tmp "$P/.Anyway.driver.new/Contents/Resources/link"
}
for ACTION in spoil_plist add_unsealed add_link; do
    new_sandbox "f4-$ACTION" A B C
    run_install_waiting copied "$ACTION"
    check "f4 $ACTION in the copy: refused" failed
    check "f4 $ACTION in the copy: installed is still B" is "$P/HAL/Anyway.driver" B
    check "f4 $ACTION in the copy: saved is still A" is "$P/Anyway.driver.previous" A
done
new_sandbox f4-srclink A B Clink
run_install
check "f4 a symbolic link inside the bundle: refused" failed
check "f4 a symbolic link inside the bundle: installed is still B" is "$P/HAL/Anyway.driver" B

echo "== finding 5: the installer runs no other script, and its check is build.sh's"
LONE="$BASE/lone"
/bin/rm -rf "$LONE"
/bin/mkdir -p "$LONE"
/bin/cp "$INSTALL" "$LONE/install.sh"
new_sandbox f5-lone - - C
RC=0
/bin/sh "$LONE/install.sh" --sandbox "$S" >"$S/out" 2>&1 || RC=$?
check "f5: install.sh alone in a folder (no build.sh) installs a good bundle" ok
check "f5: and the driver is C" is "$P/HAL/Anyway.driver" C
shared() { /usr/bin/sed -n '/^# ---- shared check: begin/,/^# ---- shared check: end/p' "$1"; }
SHARED_BUILD="$(shared "$BUILD")"
SHARED_INSTALL="$(shared "$INSTALL")"
check "f5: build.sh has the shared check" [ -n "$SHARED_BUILD" ]
check "f5: install.sh has the same shared check, byte for byte" sh -c '[ -n "$1" ] && [ "$1" = "$2" ]' - "$SHARED_INSTALL" "$SHARED_BUILD"
for N in C hooks hooks2 exports noexport; do
    if /bin/sh "$BUILD" --check "$FIX/$N.driver/Contents/MacOS/Anyway" >/dev/null 2>&1; then V1=pass; else V1=refuse; fi
    new_sandbox "f5-$N" - - "$N"
    run_install
    if [ "$RC" -eq 0 ]; then V2=pass; else V2=refuse; fi
    check "f5 fixture $N: build.sh --check ($V1) and install.sh ($V2) agree" [ "$V1" = "$V2" ]
done

echo "== fix round 1"
# 1. The plug-in folder and HAL must be owned by the expected owner (root;
# in the sandbox, the user running the test) and not writable by group or
# other.
for LEVEL in Plug-Ins Plug-Ins/HAL; do
    for MODE in 775 757 0002 0007; do
        NAME="r1-$(echo "$LEVEL" | /usr/bin/tr / -)-$MODE"
        new_sandbox "$NAME" A B C
        /bin/chmod "$MODE" "$S/$LEVEL"
        run_install
        /bin/chmod 755 "$S/$LEVEL"
        check "r1 $LEVEL $MODE: refused" failed
        check "r1 $LEVEL $MODE: says other users can change it" said "other users can change"
        check "r1 $LEVEL $MODE: installed is still B" is "$P/HAL/Anyway.driver" B
        check "r1 $LEVEL $MODE: saved is still A" is "$P/Anyway.driver.previous" A
    done
done
for MODE in 755 0700; do
    new_sandbox "r1-accept-$MODE" A B C
    /bin/chmod "$MODE" "$P" "$P/HAL"
    run_install
    /bin/chmod 755 "$P" "$P/HAL"
    check "r1 both folders $MODE: installed" ok
    check "r1 both folders $MODE: the driver is C" is "$P/HAL/Anyway.driver" C
done
# 3. An interrupt with stdout and stderr closed still puts the saved copy back.
new_sandbox r3 A B C
run_install ANYWAY_CARD_TEST_STOP=save-placed ANYWAY_CARD_TEST_CLOSE_OUTPUT=yes
check "r3 stopped with output closed: saved is back as A" is "$P/Anyway.driver.previous" A
check "r3 stopped with output closed: installed is still B" is "$P/HAL/Anyway.driver" B
check "r3 stopped with output closed: no leftovers" no_leftovers
# 4. The bundle changing in build/ after it was hashed: the driver that was
# installed (C) is never lost, neither replaced unsaved nor left unsaved.
swap_source() {
    /bin/rm -rf "$S/build/Anyway.driver"
    /bin/cp -R "$FIX/B.driver" "$S/build/Anyway.driver"
}
new_sandbox r4 A C C
run_install_waiting source-hashed swap_source
check "r4 source changed after hashing: C is still installed or saved" sh -c '/usr/bin/diff -r "$1" "$3" >/dev/null 2>&1 || /usr/bin/diff -r "$2" "$3" >/dev/null 2>&1' - "$P/HAL/Anyway.driver" "$P/Anyway.driver.previous" "$FIX/C.driver"
# 5. After the swap, the interrupt says where the saved copy is and how to
# put it back.
new_sandbox r5 A B C
run_install ANYWAY_CARD_TEST_STOP=swapped
check "r5 stopped after the swap: names the saved copy" said "the saved copy is $P/Anyway.driver.previous"
check "r5 stopped after the swap: gives the put-back command" said "to put it back"
# 6. A saved copy that cannot be put back: the message gives the commands.
lock_plugins() { /bin/chmod 555 "$P"; }
new_sandbox r6 A B C
run_install_waiting save-placed lock_plugins ANYWAY_CARD_TEST_STOP=save-placed
/bin/chmod 755 "$P"
check "r6 could not put the saved copy back: gives the commands" said "sudo /bin/mv $P/Anyway.driver.previous $P/.Anyway.driver.previous.new && sudo /bin/mv $P/.Anyway.driver.previous.old $P/Anyway.driver.previous"

echo "== fix round 2"
# 2. A second Ctrl-C while the trap puts things back is ignored: stopped at
# save-placed, then interrupted again inside the trap (the point put-back).
new_sandbox r2-second A B C
run_install ANYWAY_CARD_TEST_STOP="save-placed put-back"
check "r2 a second Ctrl-C in the trap: saved is back as A" is "$P/Anyway.driver.previous" A
check "r2 a second Ctrl-C in the trap: installed is still B" is "$P/HAL/Anyway.driver" B
check "r2 a second Ctrl-C in the trap: no leftovers" no_leftovers

echo "== hardening"
# What a file can carry beyond its bytes: an ACL, an extended attribute, a
# setuid/setgid/sticky bit, group or other write. Prints what has any.
extras() { /usr/bin/find "$1" \( -acl -o -xattr -o -perm -4000 -o -perm -2000 -o -perm -1000 -o -perm -0020 -o -perm -0002 \) -print; }
no_extras() { [ -z "$(extras "$1")" ]; }
# Puts all three on the files of bundle $1 (an ordinary user can, on files
# of their own); the bundle still passes codesign --verify.
add_extras() {
    /bin/chmod +a "everyone allow write" "$1/Contents/Info.plist"
    /usr/bin/xattr -w com.example.test 1 "$1/Contents/MacOS/Anyway"
    /bin/chmod u+s "$1/Contents/MacOS/Anyway"
}
# h1: a source bundle with an extended attribute and a setuid bit is
# installed with neither, and still verifies. (One with an ACL is refused
# by the early checks: n1.)
new_sandbox h1-source A B C
/usr/bin/xattr -w com.example.test 1 "$S/build/Anyway.driver/Contents/MacOS/Anyway"
/bin/chmod u+s "$S/build/Anyway.driver/Contents/MacOS/Anyway"
check "h1 the source carries both (the test's own check)" sh -c '[ -n "$1" ]' - "$(extras "$S/build/Anyway.driver")"
run_install
check "h1 source with extras: installed" ok
check "h1 source with extras: the driver carries none of them" no_extras "$P/HAL/Anyway.driver"
check "h1 source with extras: the driver passes codesign --verify" whole "$P/HAL/Anyway.driver"
# h1: an installed driver with all three is saved with none of them.
new_sandbox h1-saved A B C
add_extras "$P/HAL/Anyway.driver"
run_install
check "h1 installed driver with extras: installed" ok
check "h1 installed driver with extras: the saved copy carries none of them" no_extras "$P/Anyway.driver.previous"
check "h1 installed driver with extras: the saved copy passes codesign --verify" whole "$P/Anyway.driver.previous"
# h1: one put on the root-owned copy after it was made (point copied) is
# refused by the check that follows.
inject_acl() { /bin/chmod +a "everyone allow write" "$P/.Anyway.driver.new/Contents/MacOS/Anyway"; }
inject_xattr() { /usr/bin/xattr -w com.example.test 1 "$P/.Anyway.driver.new/Contents/MacOS/Anyway"; }
inject_setuid() { /bin/chmod u+s "$P/.Anyway.driver.new/Contents/MacOS/Anyway"; }
inject_groupwrite() { /bin/chmod g+w "$P/.Anyway.driver.new/Contents/MacOS/Anyway"; }
# An extended attribute does not let another user change a file: one left
# on the copy is named in a note, and the install goes on.
new_sandbox h1-inject_xattr A B C
run_install_waiting copied inject_xattr
check "h1 inject_xattr on the copy: installed" ok
check "h1 inject_xattr on the copy: the driver is C" is "$P/HAL/Anyway.driver" C
check "h1 inject_xattr on the copy: a note names the file and the attribute" sh -c '/usr/bin/grep -E "^note: .*Contents/MacOS/Anyway.*com\.example\.test" "$1" >/dev/null' - "$S/out"
for ACTION in inject_acl inject_setuid inject_groupwrite; do
    new_sandbox "h1-$ACTION" A B C
    run_install_waiting copied "$ACTION"
    check "h1 $ACTION on the copy: refused" failed
    check "h1 $ACTION on the copy: installed is still B" is "$P/HAL/Anyway.driver" B
    check "h1 $ACTION on the copy: saved is still A" is "$P/Anyway.driver.previous" A
    check "h1 $ACTION on the copy: no leftovers" no_leftovers
done

# h2: how the early reads are run, given SUDO_UID, for a run as root
# (ANYWAY_CARD_TEST_ONLY=early-how; the seam cannot be root, so this is the
# choosing function only).
early_how() { # SUDO_UID-or-unset EXPECTED
    new_sandbox "h2-early-how-$1" - - -
    RC=0
    if [ "$1" = unset ]; then
        /usr/bin/env -u SUDO_UID ANYWAY_CARD_TEST_ONLY=early-how /bin/sh "$INSTALL" --sandbox "$S" >"$S/out" 2>&1 || RC=$?
    else
        /usr/bin/env SUDO_UID="$1" ANYWAY_CARD_TEST_ONLY=early-how /bin/sh "$INSTALL" --sandbox "$S" >"$S/out" 2>&1 || RC=$?
    fi
    if [ "$2" = refuse ]; then
        check "h2 SUDO_UID=$1: refused" failed
    else
        check "h2 SUDO_UID=$1: early reads run $2" sh -c '[ "$(/bin/cat "$1")" = "$2" ]' - "$S/out" "$2"
    fi
}
early_how unset "as root"
early_how "" "as root"
early_how 0 "as root"
early_how 501 "as uid 501"
early_how abc refuse
# h2: the early checks alone (what root runs as the invoking user).
if /usr/bin/grep -F -e '= "--early-checks" ]' "$INSTALL" >/dev/null; then
    RC=0
    OUT="$(/bin/sh "$INSTALL" --early-checks "$FIX/C.driver" 2>/dev/null)" || RC=$?
    check "h2 --early-checks on a good bundle: passes" ok
    check "h2 --early-checks prints the tree and binary SHA-256" sh -c 'printf "%s\n" "$1" | /usr/bin/grep -E "^[0-9a-f]{64} [0-9a-f]{64}$" >/dev/null' - "$OUT"
    RC=0
    /bin/sh "$INSTALL" --early-checks "$FIX/hooks.driver" >/dev/null 2>&1 || RC=$?
    check "h2 --early-checks on a test-hooks bundle: refused" failed
else
    # Not run: without the mode, install.sh would take it for a real run.
    fail "h2 install.sh has an --early-checks mode"
fi

# h3: a second signal at the very start of the trap (point finish-start,
# after it ignores signals) does not stop the putting back.
new_sandbox h3 A B C
run_install ANYWAY_CARD_TEST_STOP="save-placed finish-start"
check "h3 a second Ctrl-C at the start of the trap: saved is back as A" is "$P/Anyway.driver.previous" A
check "h3 a second Ctrl-C at the start of the trap: installed is still B" is "$P/HAL/Anyway.driver" B
check "h3 a second Ctrl-C at the start of the trap: no leftovers" no_leftovers

# h4: output piped to a reader that exits while the script waits at
# save-placed: the next write raises SIGPIPE, and the saved copy is put back.
# Run with /bin/sh (bash on macOS, which turns the broken pipe into a write
# error) and, when it is there, with /bin/dash (which macOS can be set to use
# as /bin/sh, and which dies of SIGPIPE).
for SH in /bin/sh /bin/dash; do
    [ -x "$SH" ] || continue
    NAME="h4$(echo "$SH" | /usr/bin/tr / -)"
    new_sandbox "$NAME" A B C
    /usr/bin/mkfifo "$S/pipe"
    /bin/cat <"$S/pipe" >"$S/out" &
    RPID=$!
    /usr/bin/env ANYWAY_CARD_TEST_WAIT=save-placed /usr/bin/perl -e '$SIG{INT} = "DEFAULT"; $SIG{PIPE} = "DEFAULT"; exec @ARGV or die' "$SH" "$INSTALL" --sandbox "$S" >"$S/pipe" 2>&1 &
    PID=$!
    N=0
    while [ ! -e "$S/wait.save-placed" ] && [ $N -lt 300 ]; do
        /bin/sleep 0.1
        N=$((N + 1))
    done
    /bin/kill "$RPID" 2>/dev/null || true
    wait "$RPID" 2>/dev/null || true
    /bin/rm -f "$S/wait.save-placed"
    RC=0
    wait "$PID" || RC=$?
    check "h4 $SH reader gone: stopped" failed
    check "h4 $SH reader gone: saved is back as A" is "$P/Anyway.driver.previous" A
    check "h4 $SH reader gone: installed is still B" is "$P/HAL/Anyway.driver" B
    check "h4 $SH reader gone: no leftovers" no_leftovers
done

# h5: a driver that differs from the new one only in Info.plist is saved.
new_sandbox h5-plist A C C
printf '<!-- changed -->\n' >>"$P/HAL/Anyway.driver/Contents/Info.plist"
/bin/cp -R "$P/HAL/Anyway.driver" "$BASE/h5-expected.driver"
run_install
check "h5 installed differs only in Info.plist: installed" ok
check "h5 installed differs only in Info.plist: it is the saved copy" /usr/bin/diff -r "$P/Anyway.driver.previous" "$BASE/h5-expected.driver"
/bin/rm -rf "$BASE/h5-expected.driver"
# h5: the put-back command (chown and killall stubbed) never leaves neither
# driver: a saved copy that cannot be copied (an unreadable file codesign
# does not look at) leaves the installed driver in place.
new_sandbox h5-putback-fail A B -
printf 'x\n' >"$P/Anyway.driver.previous/Contents/.DS_Store"
/bin/chmod 000 "$P/Anyway.driver.previous/Contents/.DS_Store"
run_install ANYWAY_CARD_TEST_ONLY=put-back
/bin/chmod 644 "$P/Anyway.driver.previous/Contents/.DS_Store"
check "h5 put-back that cannot copy: fails" failed
check "h5 put-back that cannot copy: the installed driver B is still in place" is "$P/HAL/Anyway.driver" B
new_sandbox h5-putback A B -
run_install ANYWAY_CARD_TEST_ONLY=put-back
check "h5 put-back: succeeds" ok
check "h5 put-back: the driver is A" is "$P/HAL/Anyway.driver" A
check "h5 put-back: no leftovers" sh -c '[ ! -e "$1/.Anyway.driver.putback" ] && [ ! -e "$1/.Anyway.driver.old" ]' - "$P"
check "h5 put-back: check-saved still accepts a whole copy" sh -c 'ANYWAY_CARD_TEST_ONLY=check-saved /bin/sh "$1" --sandbox "$2" >/dev/null 2>&1' - "$INSTALL" "$S"

echo "== hardening, fix round 1"
# 1. An access list on the plug-in folder or on HAL refuses, however its
# mode bits read.
for LEVEL in Plug-Ins Plug-Ins/HAL; do
    NAME="k1-acl-$(echo "$LEVEL" | /usr/bin/tr / -)"
    new_sandbox "$NAME" A B C
    /bin/chmod +a "everyone allow add_file,add_subdirectory,delete_child" "$S/$LEVEL"
    run_install
    /bin/chmod -N "$S/$LEVEL"
    check "k1 an ACL on $LEVEL: refused" failed
    check "k1 an ACL on $LEVEL: says it will not install into a folder with an access list" said "access list"
    check "k1 an ACL on $LEVEL: says how to look at it" said "ls -led $S/$LEVEL"
    check "k1 an ACL on $LEVEL: installed is still B" is "$P/HAL/Anyway.driver" B
done
# 2. The verify step refuses files of another owner than the expected one
# (the seam cannot make a file of another owner, so the expected owner is
# set instead: root, against the test user's own files).
new_sandbox k2 - - -
RC=0
/usr/bin/env ANYWAY_CARD_TEST_ONLY=tree-clean ANYWAY_CARD_TEST_DIR="$FIX/C.driver" ANYWAY_CARD_TEST_EXPECT_UID=0 /bin/sh "$INSTALL" --sandbox "$S" >"$S/out" 2>&1 || RC=$?
check "k2 files not owned by the expected owner: refused" failed
RC=0
/usr/bin/env ANYWAY_CARD_TEST_ONLY=tree-clean ANYWAY_CARD_TEST_DIR="$FIX/C.driver" ANYWAY_CARD_TEST_EXPECT_UID="$(/usr/bin/id -u)" /bin/sh "$INSTALL" --sandbox "$S" >"$S/out" 2>&1 || RC=$?
check "k2 files owned by the expected owner: accepted" ok
PB_LINE="$(/usr/bin/grep -E '^PUT_BACK_BODY=' "$INSTALL" || true)"
check "k2 the put-back command checks its copy for ACLs and owner" sh -c 'case "$1" in *"-acl"*"! -user"*) exit 0 ;; esac; exit 1' - "$PB_LINE"
# 3. The put-back command says what it found when it refuses or fails.
new_sandbox k3-twice A B -
run_install ANYWAY_CARD_TEST_ONLY=put-back
check "k3 put-back once: succeeds" ok
run_install ANYWAY_CARD_TEST_ONLY=put-back
check "k3 put-back twice: succeeds" ok
check "k3 put-back twice: the driver is A" is "$P/HAL/Anyway.driver" A
new_sandbox k3-between A B -
/bin/mv "$P/HAL/Anyway.driver" "$P/.Anyway.driver.old"
/bin/cp -R "$P/Anyway.driver.previous" "$P/.Anyway.driver.putback"
run_install ANYWAY_CARD_TEST_ONLY=put-back
check "k3 stopped between its renames, run again: refused" failed
check "k3 stopped between its renames, run again: gives the command that puts the old one back" said "sudo /bin/mv $P/.Anyway.driver.old $P/HAL/Anyway.driver"
new_sandbox k3-old-and-driver A B -
/bin/cp -R "$P/HAL/Anyway.driver" "$P/.Anyway.driver.old"
run_install ANYWAY_CARD_TEST_ONLY=put-back
check "k3 .old beside a driver: refused" failed
check "k3 .old beside a driver: says how to remove the leftover" said "sudo /bin/rm -rf $P/.Anyway.driver.old"
check "k3 .old beside a driver: the driver is still B" is "$P/HAL/Anyway.driver" B
new_sandbox k3-rm-fails A B -
/bin/chmod 555 "$P/HAL/Anyway.driver/Contents"
run_install ANYWAY_CARD_TEST_ONLY=put-back
/bin/chmod -R u+rwx "$P/.Anyway.driver.old" 2>/dev/null || true
check "k3 the set-aside driver cannot be removed: the driver is A" is "$P/HAL/Anyway.driver" A
check "k3 the set-aside driver cannot be removed: says so and how" said "sudo /bin/rm -rf $P/.Anyway.driver.old"
new_sandbox k3-not-whole A B -
/bin/rm "$P/Anyway.driver.previous/Contents/Info.plist"
run_install ANYWAY_CARD_TEST_ONLY=put-back
check "k3 a saved copy that is not whole: refused" failed
check "k3 a saved copy that is not whole: says so" said "is not a whole bundle"
check "k3 a saved copy that is not whole: the driver is still B" is "$P/HAL/Anyway.driver" B
# 4. The early checks' output must be exactly the one line.
new_sandbox k4 - - -
GOOD="$(/usr/bin/printf '%064d %064d' 0 0 | /usr/bin/tr 0 a)"
RC=0
/usr/bin/env ANYWAY_CARD_TEST_ONLY=early-output ANYWAY_CARD_TEST_EARLY_OUTPUT="$GOOD" /bin/sh "$INSTALL" --sandbox "$S" >"$S/out" 2>&1 || RC=$?
check "k4 the one line: accepted" ok
RC=0
/usr/bin/env ANYWAY_CARD_TEST_ONLY=early-output ANYWAY_CARD_TEST_EARLY_OUTPUT="something else
$GOOD" /bin/sh "$INSTALL" --sandbox "$S" >"$S/out" 2>&1 || RC=$?
check "k4 another line beside it: refused" failed
check "k4 another line beside it: says the early checks printed something unexpected" said "printed something unexpected"
# 5. Static: the exit handler and every signal trap begin by ignoring the
# signals.
FIRST="$(/usr/bin/sed -n '/^finish() {$/{n;p;q;}' "$INSTALL" | /usr/bin/sed 's/^ *//')"
check "k5 finish begins by ignoring INT, TERM, HUP and PIPE" [ "$FIRST" = "trap '' INT TERM HUP PIPE" ]
SIGTRAPS="$(/usr/bin/grep -E "^trap '[^']+' (INT|TERM|HUP|PIPE)\$" "$INSTALL" || true)"
check "k5 there are signal traps for INT, TERM, HUP and PIPE" sh -c '[ "$(printf "%s\n" "$1" | /usr/bin/wc -l | /usr/bin/tr -d " ")" -eq 4 ]' - "$SIGTRAPS"
check "k5 every signal trap begins by ignoring the signals" sh -c '! printf "%s\n" "$1" | /usr/bin/grep -v "^trap .trap \"\" INT TERM HUP PIPE; exit [0-9]*. [A-Z]*\$" >/dev/null' - "$SIGTRAPS"

echo "== m: the put-back file, the put-back command's signals, the checkout's owner"
PBF=Anyway.driver.put-back.sh
# 1. An install that leaves a saved copy writes the put-back command to a
# file beside it and prints the short command that runs it.
new_sandbox m1 - B C
run_install
check "m1 install over B: exit 0" ok
check "m1 the put-back file is written" [ -f "$P/$PBF" ]
check "m1 the put-back file has mode 644" sh -c '[ "$(/usr/bin/stat -f %Lp "$1")" = 644 ]' - "$P/$PBF"
check "m1 prints the short command" said "  sudo /bin/sh $P/$PBF"
check "m1 does not print the long command" sh -c '! /usr/bin/grep -F -e "/bin/sh -c" "$1" >/dev/null' - "$S/out"
check "m1 no staging file is left" absent "$P/.$PBF.new"
RC=0
/bin/sh "$P/$PBF" >"$S/out" 2>&1 || RC=$?
check "m1 running the file: succeeds" ok
check "m1 running the file: the driver is B again" is "$P/HAL/Anyway.driver" B
check "m1 running the file: no leftovers" sh -c '[ ! -e "$1/.Anyway.driver.putback" ] && [ ! -e "$1/.Anyway.driver.old" ]' - "$P"
# 2. No saved copy: no file, no command.
new_sandbox m2 - - C
run_install
check "m2 clean install: exit 0" ok
check "m2 clean install: no put-back file" absent "$P/$PBF"
check "m2 clean install: no put-back command printed" sh -c '! /usr/bin/grep -F -e "put it back" "$1" >/dev/null' - "$S/out"
# 3. A symbolic link where the file goes: refused, nothing changed.
new_sandbox m3 A B C
/bin/ln -s /tmp/elsewhere "$P/$PBF"
run_install
check "m3 a symbolic link at the put-back file: refused" failed
check "m3 a symbolic link at the put-back file: says so" said "$P/$PBF is a symbolic link"
check "m3 a symbolic link at the put-back file: installed is still B" is "$P/HAL/Anyway.driver" B
check "m3 a symbolic link at the put-back file: saved is still A" is "$P/Anyway.driver.previous" A
new_sandbox m3-staging A B C
/bin/ln -s /tmp/elsewhere "$P/.$PBF.new"
run_install
check "m3 a symbolic link at the file's staging name: refused" failed
check "m3 a symbolic link at the file's staging name: installed is still B" is "$P/HAL/Anyway.driver" B
# 4. A file an earlier install left is replaced whole.
new_sandbox m4 - B C
printf 'echo stale\n' >"$P/$PBF"
run_install
check "m4 a stale put-back file: exit 0" ok
check "m4 a stale put-back file: replaced by the command" sh -c '/usr/bin/grep -F -e "put-back refused" "$1" >/dev/null && ! /usr/bin/grep -F -e "echo stale" "$1" >/dev/null' - "$P/$PBF"
# 5. A folder where the file goes: the long command is printed instead.
new_sandbox m5 - B C
/bin/mkdir "$P/$PBF"
run_install
check "m5 a folder at the put-back file: the install still succeeds" ok
check "m5 a folder at the put-back file: prints the long command" said "sudo /bin/sh -c '"
check "m5 a folder at the put-back file: the folder is left alone" [ -d "$P/$PBF" ]
check "m5 a folder at the put-back file: no staging file is left" absent "$P/.$PBF.new"
# 6. Stopped after the swap: the trap writes the file and gives the short
# command.
new_sandbox m6 A B C
run_install ANYWAY_CARD_TEST_STOP=swapped
check "m6 stopped after the swap: gives the short command" said "  sudo /bin/sh $P/$PBF"
check "m6 stopped after the swap: the file is there" [ -f "$P/$PBF" ]
# 7. Static: the put-back command ignores the signals before its two
# renames, so none can stop it between them.
check "m7 the put-back command ignores INT, TERM, HUP and PIPE before its renames" sh -c '/usr/bin/grep -F -e "trap \\\"\\\" INT TERM HUP PIPE; if [ -e \$DRIVER ] && ! /bin/mv \$DRIVER \$OLD" "$1" >/dev/null' - "$INSTALL"
# 8. A run as root through sudo installs only from a checkout owned by the
# user who ran sudo, or by root (ANYWAY_CARD_TEST_ONLY=owner-ok; the seam
# cannot be root, so this is the judging function only).
owner_ok() { # OWNER-UID SUDO-UID EXPECTED
    new_sandbox "m8-owner-$1-$2" - - -
    run_install ANYWAY_CARD_TEST_ONLY=owner-ok ANYWAY_CARD_TEST_OWNERS="$1 $2"
    if [ "$3" = refuse ]; then
        check "m8 checkout owned by uid $1, sudo by uid $2: refused" failed
        check "m8 checkout owned by uid $1, sudo by uid $2: says who owns it" said "is owned by uid $1, not by the user who ran sudo (uid $2) or by root"
    else
        check "m8 checkout owned by uid $1, sudo by uid $2: accepted" ok
    fi
}
owner_ok 501 501 accept
owner_ok 0 501 accept
owner_ok 502 501 refuse
owner_ok 501 502 refuse
owner_ok x 501 refuse

# The same judgement on real folders (ANYWAY_CARD_TEST_ONLY=checkout-ok on
# ANYWAY_CARD_TEST_DIR, the user who ran sudo being ANYWAY_CARD_TEST_EXPECT_UID):
# owner, group and other write, and access list.
ME="$(/usr/bin/id -u)"
checkout_ok() { # DIR SUDO-UID
    run_install ANYWAY_CARD_TEST_ONLY=checkout-ok ANYWAY_CARD_TEST_DIR="$1" ANYWAY_CARD_TEST_EXPECT_UID="$2"
}
new_sandbox m9 - - -
/bin/mkdir "$S/co"
checkout_ok "$S/co" "$ME"
check "m9 a folder of the user who ran sudo, mode 755: accepted" ok
checkout_ok "$S/co" $((ME + 1))
check "m9 a folder of another user: refused" failed
check "m9 a folder of another user: says who owns it" said "is owned by uid $ME, not by the user who ran sudo (uid $((ME + 1))) or by root"
/bin/chmod 775 "$S/co"
checkout_ok "$S/co" "$ME"
check "m9 a folder its group can write: refused" failed
check "m9 a folder its group can write: says so" said "can be written by its group or by everyone"
/bin/chmod 757 "$S/co"
checkout_ok "$S/co" "$ME"
check "m9 a folder everyone can write: refused" failed
/bin/chmod 755 "$S/co"
/bin/chmod +a "everyone allow add_file,delete_child" "$S/co"
checkout_ok "$S/co" "$ME"
check "m9 a folder with an access list: refused" failed
check "m9 a folder with an access list: says so" said "has an access list"
/bin/chmod -N "$S/co"
checkout_ok "$S/co" "$ME"
check "m9 the access list removed: accepted" ok
checkout_ok "$S/missing" "$ME"
check "m9 a path that is not there: refused" failed
check "m9 a path that is not there: says it could not be read" said "could not read the owner and mode of $S/missing"
# The script's own folder is the real one, not a symbolic link to it.
/bin/ln -s "$D" "$S/linked"
RC=0
/usr/bin/env ANYWAY_CARD_TEST_ONLY=here /bin/sh "$S/linked/install.sh" --sandbox "$S" >"$S/out" 2>&1 || RC=$?
check "m9 run through a symbolic link: the script's folder is the real one" sh -c '[ "$(/bin/cat "$1")" = "$(cd "$2" && pwd -P)" ]' - "$S/out" "$D"
# The file m1 wrote holds the trap before the renames (the real body).
check "m7 the written put-back file ignores the signals before its renames" sh -c '/usr/bin/grep -F -e "trap \"\" INT TERM HUP PIPE; if [ -e " "$1" >/dev/null' - "$BASE/m1/Plug-Ins/$PBF"
check "m7 the written put-back file's last message cannot fail it" sh -c '/usr/bin/tail -n 1 "$1" | /usr/bin/grep -e "\" || true\$" >/dev/null' - "$BASE/m1/Plug-Ins/$PBF"

echo "== n: the whole checkout check, the bundle's insides, a stale put-back file"
# 1. Something inside the bundle that group or other can write, or with an
# access list: the early checks refuse it.
new_sandbox n1 - B C
/bin/chmod 664 "$S/build/Anyway.driver/Contents/Info.plist"
run_install
check "n1 a group-writable file inside the bundle: refused" failed
check "n1 a group-writable file inside the bundle: says what and where" said "group or other write"
check "n1 a group-writable file inside the bundle: names the file" said "Contents/Info.plist"
check "n1 a group-writable file inside the bundle: installed is still B" is "$P/HAL/Anyway.driver" B
new_sandbox n1-acl - B C
/bin/chmod +a "everyone allow write" "$S/build/Anyway.driver/Contents/MacOS/Anyway"
run_install
check "n1 an access list inside the bundle: refused" failed
check "n1 an access list inside the bundle: installed is still B" is "$P/HAL/Anyway.driver" B
# 2. The whole check as the installer runs it through sudo
# (ANYWAY_CARD_TEST_ONLY=checkout-checks, the user who ran sudo being
# ANYWAY_CARD_TEST_EXPECT_UID), on the sandbox's own build folder and bundle.
checkout_checks() { run_install ANYWAY_CARD_TEST_ONLY=checkout-checks ANYWAY_CARD_TEST_EXPECT_UID="$1"; }
new_sandbox n2 - - C
checkout_checks "$ME"
check "n2 an ordinary checkout: accepted" ok
checkout_checks $((ME + 1))
check "n2 sudo by another user: refused" failed
/bin/chmod 775 "$S/build"
checkout_checks "$ME"
check "n2 a group-writable build folder: refused" failed
check "n2 a group-writable build folder: says so" said "$S/build can be written by its group or by everyone"
/bin/chmod 755 "$S/build"
/bin/chmod 777 "$S"
checkout_checks "$ME"
check "n2 a folder above the bundle that everyone can write: refused" failed
check "n2 a folder above the bundle that everyone can write: says so" said "$S, a folder above"
/bin/chmod 1777 "$S"
checkout_checks "$ME"
check "n2 the same folder with the sticky bit: accepted" ok
/bin/chmod 755 "$S"
/bin/mv "$S/build" "$S/real-build"
/bin/ln -s "$S/real-build" "$S/build"
checkout_checks "$ME"
check "n2 a symbolic link at the build folder: refused" failed
check "n2 a symbolic link at the build folder: says so" said "$S/build is a symbolic link"
# A folder above the checkout must itself be the sudo user's or root's
# (ANYWAY_CARD_TEST_ONLY=parent-ok on ANYWAY_CARD_TEST_DIR): its owner could swap
# what is below it whatever its mode.
new_sandbox n2-parent - - C
run_install ANYWAY_CARD_TEST_ONLY=parent-ok ANYWAY_CARD_TEST_DIR="$S" ANYWAY_CARD_TEST_EXPECT_UID="$ME"
check "n2 a folder above owned by the sudo user: accepted" ok
run_install ANYWAY_CARD_TEST_ONLY=parent-ok ANYWAY_CARD_TEST_DIR="$S" ANYWAY_CARD_TEST_EXPECT_UID=$((ME + 1))
check "n2 a folder above owned by another user: refused" failed
check "n2 a folder above owned by another user: says who owns it" said "$S, a folder above the checkout, is owned by uid $ME, not by the user who ran sudo (uid $((ME + 1))) or by root"
run_install ANYWAY_CARD_TEST_ONLY=parent-ok ANYWAY_CARD_TEST_DIR=/ ANYWAY_CARD_TEST_EXPECT_UID="$ME"
check "n2 a folder above owned by root: accepted" ok
# 3. The script itself reached through a symbolic link.
new_sandbox n3 - - C
/bin/ln -s "$INSTALL" "$S/linked-install.sh"
RC=0
/usr/bin/env ANYWAY_CARD_TEST_ONLY=checkout-checks ANYWAY_CARD_TEST_EXPECT_UID="$ME" /bin/sh "$S/linked-install.sh" --sandbox "$S" >"$S/out" 2>&1 || RC=$?
check "n3 install.sh run through a symbolic link to it: refused" failed
check "n3 install.sh run through a symbolic link to it: says so" said "linked-install.sh is a symbolic link"
# 4. An install that ends with no saved copy removes a put-back file left
# from before: it would have nothing to put back.
new_sandbox n4 - - C
printf 'echo stale\n' >"$P/$PBF"
run_install
check "n4 no saved copy at the end: exit 0" ok
check "n4 no saved copy at the end: the old put-back file is removed" absent "$P/$PBF"
# 5. Static: a root shell with no SUDO_UID runs the same check, against the
# owner of the script's folder.
check "n5 a root shell runs the checkout check too" sh -c '/usr/bin/grep -A6 -e "^    \"as root\")\$" "$1" | /usr/bin/grep -e "checkout_checks \"\$HERE_UID\"" >/dev/null' - "$INSTALL"

echo
if [ "$FAILS" -ne 0 ]; then
    echo "$FAILS check(s) FAILED"
    exit 1
fi
echo "all checks passed"
