#!/usr/bin/env bash
# SPDX-License-Identifier: AGPL-3.0-or-later
# Copyright (C) 2026 Chase Fiore

# Tests scripts/fuzz-quiet.sh with a stand-in for cargo: a run that
# crashes prints the target's name and nothing of the input or of the
# fuzzer's output, and leaves no artifact; a clean run prints its totals.
# Needs no fuzzing toolchain.

set -euo pipefail
cd "$(git rev-parse --show-toplevel)"
work=$(mktemp -d)
trap 'rm -rf "$work"; rm -rf fuzz/artifacts/zz_selftest' EXIT
mkdir -p "$work/bin"
cat > "$work/bin/cargo" <<'STUB'
#!/usr/bin/env bash
# Stand-in: `cargo +tc fuzz run TARGET SCRATCH CORPUS -- ARGS`.
target=$4
if [ "${STUB_CRASH:-0}" = 1 ]; then
  mkdir -p "artifacts/$target"
  printf 'SECRETINPUTBYTES' > "artifacts/$target/crash-0123"
  echo "panicked at parser: left: SECRETINPUTBYTES"
  echo "0x53,0x45,0x43,0x52,0x45,0x54,"
  echo "Base64: U0VDUkVUSU5QVVRCWVRFUw=="
  exit 77
fi
echo "#1000 DONE cov: 10 ft: 20 corp: 5/100b"
echo "Done 1000 runs in 1 second(s)"
STUB
chmod +x "$work/bin/cargo"
fail=0
say() { echo "test-fuzz-quiet: $1"; }

out=$(PATH="$work/bin:$PATH" scripts/fuzz-quiet.sh zz_selftest 1 "$work/corpus" 2>&1) || { say "FAIL: a clean run exited non-zero"; fail=1; }
grep -q "Done 1000 runs" <<<"$out" || { say "FAIL: a clean run's totals are not shown"; fail=1; }

set +e
out=$(STUB_CRASH=1 PATH="$work/bin:$PATH" scripts/fuzz-quiet.sh zz_selftest 1 "$work/corpus" 2>&1)
status=$?
set -e
[ "$status" -eq 1 ] || { say "FAIL: a crash exited $status, not 1"; fail=1; }
grep -q "zz_selftest" <<<"$out" || { say "FAIL: a crash does not name the target"; fail=1; }
if grep -q -e "SECRET" -e "0x53" -e "U0VDUkVU" -e "panicked" <<<"$out"; then
  say "FAIL: a crash shows the input or the fuzzer's output"; fail=1
fi
[ ! -e fuzz/artifacts/zz_selftest ] || { say "FAIL: the crashing input was left in fuzz/artifacts"; fail=1; }

set +e
scripts/fuzz-quiet.sh 'bad;name' 1 "$work/corpus" >/dev/null 2>&1; [ $? -eq 2 ] || { say "FAIL: a bad target name was taken"; fail=1; }
set -e

[ "$fail" -eq 0 ] || exit 1
say "all passed"
