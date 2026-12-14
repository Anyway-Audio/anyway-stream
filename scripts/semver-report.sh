#!/usr/bin/env bash
# This Source Code Form is subject to the terms of the Mozilla Public
# License, v. 2.0. If a copy of the MPL was not distributed with this
# file, You can obtain one at https://mozilla.org/MPL/2.0/.

# Runs `cargo semver-checks` on each published library crate that this
# machine can build, against its latest version on crates.io, and says
# what it finds. While the crates are alpha this is a report: it exits 0
# whatever breaking change is found, unless --blocking is given (see
# CONTRIBUTING.md, "Semver checks", for when that starts). It exits 1
# whenever a check could not run (no tool, a failed build, no crates.io).
#
# Checked, with the features a user gets:
#   paradiso-dns          default features and `std` (the socket driver)
#   paradiso-proto, paradiso, paradiso-audio   default features
#   paradiso-card-layout  default features (macos-driver/'s workspace)
# Not checked: paradiso-card (macOS only; it does not build here),
# paradiso-card-bridge (never published), paradiso-cli (a program, no
# library), and the `test-hooks` / `test-support` features, which are not
# covered by any stability promise.
#
# Needs cargo-semver-checks on the PATH (CI installs a pinned version:
# see .github/workflows/ci.yml) and network access to crates.io.

set -uo pipefail
blocking=0
[ "${1:-}" = "--blocking" ] && blocking=1
root=$(git rev-parse --show-toplevel 2>/dev/null || pwd)
cd "$root"

summary=${GITHUB_STEP_SUMMARY:-/dev/null}
broken=()
failed=()

# --release-type minor: the versions are pre-releases, between which
# Cargo's rules allow any change, so left to itself the tool would skip
# every lint. Declaring the release a minor one runs exactly the lints
# whose change needs a new major version: the breaking ones.
check() { # $1 = crate, rest = arguments for cargo semver-checks
  local crate=$1 out status
  shift
  out=$(mktemp)
  echo "::group::$crate"
  cargo semver-checks --package "$crate" --release-type minor "$@" 2>&1 | tee "$out"
  status=${PIPESTATUS[0]}
  echo "::endgroup::"
  if [ "$status" = 0 ]; then
    echo "semver-report: $crate: no breaking change found"
  elif grep -q 'semver requires new major version' "$out"; then
    broken+=("$crate")
    grep -E '^--- failure ' "$out" | sed "s/^--- failure \(.*\) ---$/semver-report: $crate: \1/"
    echo "::warning title=semver-checks::$crate: breaking changes against its last published version (see the log)"
  else
    failed+=("$crate")
    echo "::warning title=semver-checks::$crate: the check could not run (see the log)"
  fi
  rm -f "$out"
}

check paradiso-dns --default-features --features std
check paradiso-proto --default-features
check paradiso --default-features
check paradiso-audio --default-features
check paradiso-card-layout --manifest-path macos-driver/Cargo.toml --default-features

{
  echo "## Semver report"
  echo
  if [ ${#broken[@]} -eq 0 ] && [ ${#failed[@]} -eq 0 ]; then
    echo "No breaking change found against the last published versions."
  fi
  if [ ${#broken[@]} -gt 0 ]; then
    echo "Breaking changes in: ${broken[*]}. Each must be marked \"Breaking\""
    echo "in the README's change list. Known false finding: paradiso-proto's"
    echo "\`dns\` module, re-exported whole from paradiso-dns (\`pub use"
    echo "paradiso_dns::wire as dns\`), is reported as removed with its items."
  fi
  if [ ${#failed[@]} -gt 0 ]; then
    echo "Could not run for: ${failed[*]} (see the log)."
  fi
  if [ "$blocking" = 0 ]; then
    echo
    echo "Not blocking while the crates are alpha."
  fi
} | tee -a "$summary"

# A check that could not run fails, blocking or not: "could not run" must
# never look like "nothing found".
if [ ${#failed[@]} -gt 0 ]; then
  echo "::error title=semver-checks::could not run for: ${failed[*]}"
  exit 1
fi
if [ "$blocking" = 1 ] && [ ${#broken[@]} -gt 0 ]; then
  exit 1
fi
exit 0
