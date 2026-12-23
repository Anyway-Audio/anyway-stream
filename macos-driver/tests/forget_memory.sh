#!/bin/sh
# SPDX-License-Identifier: AGPL-3.0-or-later
# Copyright (C) 2026 Chase Fiore
# Runs uninstall.sh's forget-memory code (the inline python) against fake
# objects of this user's, under names of this test's own: no root, and
# nothing of an installed card is touched.
#   sh macos-driver/tests/forget_memory.sh
set -e
HERE="$(cd "$(/usr/bin/dirname "$0")/.." && pwd)"
if ! /usr/bin/xcode-select -p >/dev/null 2>&1 || [ ! -x /usr/bin/python3 ]; then
    echo "skipped: no python3 here"
    exit 0
fi
eval "$(/usr/bin/sed -n '/^FORGET_PY=/,/^# forget-memory python ends/p' "$HERE/uninstall.sh" | /usr/bin/sed '$d')"
[ -n "$FORGET_PY" ] || { echo "FAIL: no FORGET_PY in uninstall.sh" >&2; exit 1; }
ME="$(/usr/bin/id -un)"
HELD="/awfm-held-$$"
PREFIX="/awfm-$$."
GOOD="${PREFIX}AbCdEfGh01234-_z"
# make NAME MODE RECORD: a shared memory object, its first bytes a record of RECORD (or none).
make() {
    /usr/bin/python3 -I -c '
import _posixshmem, mmap, os, sys
name, mode, rec = sys.argv[1], int(sys.argv[2], 8), sys.argv[3]
fd = _posixshmem.shm_open(name, os.O_RDWR | os.O_CREAT | os.O_EXCL, mode)
os.ftruncate(fd, 16384)
m = mmap.mmap(fd, 16384)
if rec:
    b = rec.encode()
    m[9:9 + len(b)] = b
    m[8] = len(b)
    m[0:8] = b"AWCNAME1"
m.close()
os.close(fd)
' "$1" "$2" "$3"
}
exists() {
    /usr/bin/python3 -I -c '
import _posixshmem, os, sys
try:
    os.close(_posixshmem.shm_open(sys.argv[1], os.O_RDONLY, 0))
except FileNotFoundError:
    sys.exit(1)
' "$1"
}
cleanup() {
    for N in "$HELD" "$GOOD" "/awfm-other-$$"; do
        /usr/bin/python3 -I -c 'import _posixshmem, sys
try: _posixshmem.shm_unlink(sys.argv[1])
except FileNotFoundError: pass' "$N"
    done
}
trap cleanup EXIT
run() { (cd / && /usr/bin/python3 -I -c "$FORGET_PY" "$HELD" "$ME" "$PREFIX"); }
fail() { echo "FAIL: $1" >&2; exit 1; }

# 1. The record names memory of the plug-in's form: both removed.
make "$GOOD" 666 ""
make "$HELD" 600 "$GOOD"
run
exists "$GOOD" && fail "the recorded memory is still there"
exists "$HELD" && fail "the held object is still there"
echo "ok: recorded memory and the held object removed"

# 2. A record naming something else: that is left; the held object goes.
make "/awfm-other-$$" 666 ""
make "$HELD" 600 "/awfm-other-$$"
run
exists "/awfm-other-$$" || fail "a name not of the plug-in's form was removed"
exists "$HELD" && fail "the held object is still there"
echo "ok: a name of another form is left alone"

# 3. A held object that is not the plug-in's (mode 0644): nothing removed.
make "$GOOD" 666 ""
make "$HELD" 644 "$GOOD"
if run; then fail "a 0644 held object was taken"; fi
exists "$GOOD" || fail "memory removed on a held object that is not the plug-in's"
exists "$HELD" || fail "a held object that is not the plug-in's was removed"
echo "ok: a held object that is not the plug-in's is refused"
cleanup

# 4. Nothing there: says so.
run | /usr/bin/grep -q "left no shared memory" || fail "no held object not said"
echo "ok: nothing left, said so"
echo "PASS"
