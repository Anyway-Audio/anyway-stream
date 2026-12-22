#!/usr/bin/env bash
# SPDX-License-Identifier: AGPL-3.0-or-later
# Copyright (C) 2026 Chase Fiore

# Runs one fuzz target for a time, for CI, and shows nothing of an input
# that crashes it. These targets are the parsers of what arrives from the
# network, so an input that crashes one is a ready way to crash a device
# that runs the released crate: it belongs in a private report
# (SECURITY.md), not in a public run log or a downloadable artifact.
#
# On success: the fuzzer's last lines (its totals). On a crash, or any
# other failure of the run: one line that names the target, and exit 1.
# The fuzzer's output is not printed then (libFuzzer prints the input's
# bytes, and a panic message can quote them), and the file it wrote under
# fuzz/artifacts/ is deleted, so no later step can upload it. To get the
# input, run the same command on a machine of your own (fuzz/README.md);
# with the seeds checked in, the same toolchain and the same target, the
# fuzzer finds it again.
#
# Usage: scripts/fuzz-quiet.sh TARGET SECONDS SCRATCH_CORPUS_DIR
#   run from anywhere in the repository; builds are expected to be done
#   already (`cargo fuzz build`), so that a build error is shown by that
#   step and not hidden by this one.
#
# FUZZ_TOOLCHAIN names the toolchain (default: nightly).

set -uo pipefail
if [ "$#" -ne 3 ]; then
  sed -n '5,25p' "$0" | sed 's/^# \{0,1\}//' >&2
  exit 2
fi
target=$1
seconds=$2
scratch=$3
case $target in *[!a-z0-9_]*|'') echo "fuzz-quiet: bad target name" >&2; exit 2 ;; esac
case $seconds in *[!0-9]*|'') echo "fuzz-quiet: bad number of seconds" >&2; exit 2 ;; esac

cd "$(git rev-parse --show-toplevel)/fuzz" || exit 2
mkdir -p "$scratch"
log=$(mktemp)
trap 'rm -f "$log"' EXIT

cargo "+${FUZZ_TOOLCHAIN:-nightly}" fuzz run "$target" "$scratch" "corpus/$target" -- \
  -max_total_time="$seconds" >"$log" 2>&1
status=$?
if [ "$status" -ne 0 ]; then
  rm -rf "artifacts/$target"
  echo "::error title=Fuzz target $target::the run failed (exit $status). Its output and the input are not shown: see scripts/fuzz-quiet.sh."
  echo "fuzz-quiet: $target FAILED (exit $status); nothing of the input is printed or kept"
  exit 1
fi
tail -n 2 "$log"
echo "fuzz-quiet: $target ran $seconds s with no crash"
