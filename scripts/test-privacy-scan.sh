#!/usr/bin/env bash
# This Source Code Form is subject to the terms of the Mozilla Public
# License, v. 2.0. If a copy of the MPL was not distributed with this
# file, You can obtain one at https://mozilla.org/MPL/2.0/.

# Tests scripts/privacy-scan.sh against the planted cases in
# scripts/privacy-scan-fixtures/ (which the real scan skips by path):
# every file in found/ is a finding of the kind its first line names;
# clean/ passes; the allow-list passes a finding and refuses an entry with
# no reason; the deny-list finds its words, in any case, without printing
# them, and its absence is said.

set -euo pipefail
here=$(cd "$(dirname "$0")" && pwd)
scan="$here/privacy-scan.sh"
fix="$here/privacy-scan-fixtures"
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
failed=0
fail() { echo "FAIL: $*"; failed=1; }
pass() { echo "ok:   $*"; }

run() { # $1 = folder, rest = more arguments; sets status and out
  set +e
  out=$(PARADISO_PRIVACY_DENYLIST=${DENY:-} "$scan" --dir "$1" --allowlist "$work/none" "${@:2}" 2>&1)
  status=$?
  set -e
}

for f in "$fix"/found/*; do
  name=$(basename "$f")
  want=$(sed -n '1s/^expect: //p' "$f")
  rm -rf "$work/one" && mkdir "$work/one" && cp "$f" "$work/one/"
  run "$work/one"
  if [ "$status" = 1 ] && grep -q "$name:2: $want:" <<<"$out"; then
    pass "found/$name: $want"
  else
    fail "found/$name: wanted '$want' on line 2 and status 1, got status $status:"
    echo "$out" | sed 's/^/      /'
  fi
done

run "$fix/clean"
if [ "$status" = 0 ] && grep -q 'deny-list not given, generic patterns only' <<<"$out"; then
  pass "clean/ passes, and says no deny-list was given"
else
  fail "clean/: wanted status 0, got $status:"; echo "$out" | sed 's/^/      /'
fi

# An allow-list entry passes its token in its file only.
mkdir -p "$work/allow/found"
cp "$fix/found/ipv4-home.txt" "$fix/found/ipv4-ten.txt" "$work/allow/found/"
set +e
out=$("$scan" --dir "$work/allow" --allowlist "$fix/allow-match.txt" 2>&1); status=$?
set -e
if [ "$status" = 1 ] && ! grep -q '192\.168\.1\.50' <<<"$out" && grep -q '10\.20\.30\.40' <<<"$out"; then
  pass "a match entry passes its token and nothing else"
else
  fail "allow-match: got status $status:"; echo "$out" | sed 's/^/      /'
fi
set +e
out=$("$scan" --dir "$work/allow" --allowlist "$fix/allow-no-reason.txt" 2>&1); status=$?
set -e
if [ "$status" = 2 ] && grep -q "no ' -- reason'" <<<"$out"; then
  pass "an entry with no reason is refused"
else
  fail "allow-no-reason: wanted status 2, got $status:"; echo "$out" | sed 's/^/      /'
fi

# The deny-list.
mkdir -p "$work/deny" && cp "$fix/deny/planted.txt" "$work/deny/"
DENY="$fix/deny/denylist.txt" run "$work/deny"
if [ "$status" = 1 ] && grep -q 'planted.txt:1: deny-list entry (text not shown)' <<<"$out" &&
  ! grep -qi 'bench-desk-seven' <<<"$out"; then
  pass "the deny-list finds its word and does not print it"
else
  fail "deny-list: got status $status:"; echo "$out" | sed 's/^/      /'
fi
run "$work/deny"
if [ "$status" = 0 ]; then pass "without the deny-list the same file passes"; else fail "deny-list absent: status $status"; fi

# The scan does not stop at the first file: two findings in two files.
mkdir -p "$work/two" && cp "$fix/found/mail.txt" "$fix/found/mac-dash.txt" "$work/two/"
run "$work/two"
if [ "$status" = 1 ] && grep -q 'FOUND 2' <<<"$out"; then pass "two files, two findings"; else fail "two: $out"; fi

if [ "$failed" = 1 ]; then echo "test-privacy-scan: FAILED"; exit 1; fi
echo "test-privacy-scan: all passed"
