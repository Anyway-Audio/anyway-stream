#!/bin/sh
# This Source Code Form is subject to the terms of the Mozilla Public
# License, v. 2.0. If a copy of the MPL was not distributed with this
# file, You can obtain one at https://mozilla.org/MPL/2.0/.
# Builds the card plug-in and assembles build/Paradiso.driver (ad-hoc signed).
#   build.sh               build, check and sign the bundle
#   build.sh --check FILE  only check FILE the way the bundle's binary is checked
#
# The plug-in is built into target/bundle, a target directory nothing else
# uses, so no other build (a test build, which turns on the plug-in's
# test-hooks feature) can replace the library between the build and the
# copy. The bundle is then refused, and the whole of build/Paradiso.driver
# removed, if its binary carries the test hooks' text or exports anything
# but ParadisoCard_Create, so no half-made bundle is left for install.sh.
CDPATH=
set -e
START_DIR=$PWD
cd "$(/usr/bin/dirname "$0")"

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
# ParadisoCard_Create; otherwise says why on stderr and fails.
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
    if [ "$NAMES" != "_ParadisoCard_Create" ]; then
        echo "$1 exports more or other than ParadisoCard_Create:" >&2
        printf '%s\n' "$NAMES" >&2
        return 1
    fi
}
# ---- shared check: end ----

if [ "$1" = "--check" ]; then
    if [ $# -ne 2 ]; then
        echo "usage: $0 --check FILE" >&2
        exit 2
    fi
    # A relative FILE is relative to where the caller stood, not to this script.
    case "$2" in
        /*) F=$2 ;;
        *) F=$START_DIR/$2 ;;
    esac
    check "$F"
    echo "$2: no test hooks, exports only ParadisoCard_Create"
    exit 0
fi

T=target/bundle
CARGO_TARGET_DIR="$T" cargo build --release -p paradiso-card-plugin
B=build/Paradiso.driver
rm -rf build
mkdir -p "$B/Contents/MacOS"
cp Info.plist "$B/Contents/Info.plist"
cp "$T/release/libparadiso_card_plugin.dylib" "$B/Contents/MacOS/Paradiso"
if ! check "$B/Contents/MacOS/Paradiso"; then
    rm -rf "$B"
    echo "refusing the bundle: $B is removed; build.sh builds it without test hooks" >&2
    exit 1
fi
/usr/bin/codesign --force --sign - "$B"
/usr/bin/codesign --verify --verbose "$B"
/usr/bin/shasum -a 256 "$B/Contents/MacOS/Paradiso"
echo "built $PWD/$B"
