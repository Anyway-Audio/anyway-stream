#!/usr/bin/env bash
# This Source Code Form is subject to the terms of the Mozilla Public
# License, v. 2.0. If a copy of the MPL was not distributed with this
# file, You can obtain one at https://mozilla.org/MPL/2.0/.

# Checks the Rust-version policy of CONTRIBUTING.md ("Minimum supported
# Rust version"), in three parts. Works with GNU or BSD date. Needs the two MSRV
# toolchains installed (the Linux MSRV job installs them).
#
# 1. The versions in the manifests: `rust-version` in the workspace's
#    Cargo.toml and in crates/paradiso-dns/Cargo.toml, read from the files.
# 2. The CI jobs build on those versions: the job msrv-linux of
#    .github/workflows/ci.yml has a `cargo +<workspace version> check
#    --workspace` and a `cargo +<paradiso-dns version> check -p
#    paradiso-dns` line, and the job msrv-macos of
#    .github/workflows/msrv-macos.yml the first, so a raise in a
#    manifest that leaves a job behind fails here.
# 3. Their age: the commit date `rustc +<version> -V -v` reports is no
#    later than 183 days (six months) before today. The commit date is
#    a few days before the release date, so a version released
#    just inside the six months can pass; a raise to a version released
#    well inside them fails.
#
# It cannot check that the CHANGELOG records a raise, or that a raise
# is a minor release: those are for review.

set -euo pipefail
cd "$(git rev-parse --show-toplevel 2>/dev/null || pwd)"

version_of() { # $1 = manifest
  sed -n 's/^rust-version *= *"\([0-9][0-9.]*\)".*/\1/p' "$1" | head -n 1
}

workspace=$(version_of Cargo.toml)
dns=$(version_of crates/paradiso-dns/Cargo.toml)
fail=0
for v in "$workspace" "$dns"; do
  if [ -z "$v" ]; then
    echo "check-msrv: no rust-version found in Cargo.toml or crates/paradiso-dns/Cargo.toml"
    exit 1
  fi
done

# The text of one job of a workflow file: from its key (two spaces, then
# the name) to the next job's key.
job() { # $1 = workflow file, $2 = job key
  awk -v key="  $2:" '$0 == key { on = 1; next } on && /^  [A-Za-z0-9_-]+:/ { exit } on' ".github/workflows/$1"
}
needs() { # $1 = workflow file, $2 = job key, $3 = the command text it must hold (fixed string)
  if ! job "$1" "$2" | grep -qF -- "$3"; then
    echo "check-msrv: job $2 of $1 has no '$3'"
    fail=1
  fi
}
needs ci.yml msrv-linux "cargo +$workspace check --workspace"
needs ci.yml msrv-linux "cargo +$dns check -p paradiso-dns"
needs msrv-macos.yml msrv-macos "cargo +$workspace check --workspace"

# GNU date, else BSD date (macOS).
cutoff=$(date -u -d '183 days ago' +%F 2>/dev/null || date -u -v-183d +%F)
for v in "$workspace" "$dns"; do
  if ! info=$(rustc "+$v" -V -v 2>/dev/null); then
    echo "check-msrv: toolchain $v is not installed (rustup toolchain install $v)"
    fail=1
    continue
  fi
  built=$(printf '%s\n' "$info" | sed -n 's/^commit-date: *//p')
  if [ -z "$built" ]; then
    echo "check-msrv: rustc +$v gave no commit-date"
    fail=1
  elif [[ "$built" > "$cutoff" ]]; then
    echo "check-msrv: Rust $v was built on $built, after $cutoff (six months ago): too new for an MSRV"
    fail=1
  else
    echo "check-msrv: Rust $v built $built, no later than $cutoff: ok"
  fi
done
[ "$fail" = 0 ] || exit 1
echo "check-msrv: the manifests, the CI jobs and the age rule agree"
