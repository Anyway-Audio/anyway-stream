#!/usr/bin/env bash
# SPDX-License-Identifier: AGPL-3.0-or-later
# Copyright (C) 2026 Chase Fiore

# Runs `cargo semver-checks` on each published library crate that this
# machine can build, against its latest version on crates.io, and says
# what it finds. It is a report (exit 0 whatever breaking change is
# found) except for the crates frozen at beta, anyway-stream-proto and
# anyway-dns (or the crates named in SEMVER_BLOCKING, below), which
# BLOCK (exit 1) when both the crate's version in this
# tree and the baseline's (the latest on crates.io) are beta or later:
# not an alpha, between which any change is allowed, so the first beta
# (whose baseline is an alpha) is a report too. See CONTRIBUTING.md,
# "Semver checks". It exits 1 whenever a check could not run (no tool, a
# failed build, no crates.io), and for a frozen crate at beta whose
# baseline version cannot be read from the tool's output.
#
# Checked, with the features a user gets:
#   anyway-dns          default features and `std` (the socket driver)
#   anyway-stream-proto, anyway-stream, anyway-stream-audio   default features
#   anyway-card-layout  default features (macos-driver/'s workspace)
# Not checked: anyway-card (macOS only; it does not build here),
# anyway-card-bridge (never published), anyway-cli (a program, no
# library), and the `test-hooks` / `test-support` features, which are not
# covered by any stability promise.
#
# SEMVER_BLOCKING: the crates whose breaking change blocks, separated by
# spaces. Default: anyway-stream-proto anyway-dns. For the 1.0 release
# candidates and after 1.0.0 (gate P-1-13) the stable crates are added:
# SEMVER_BLOCKING="anyway-stream-proto anyway-dns anyway-stream anyway-stream-audio"
# (the list D18 rules stable, 2026-12-17). Each
# crate's row in the summary names the version in the tree and the
# baseline it was checked against.
#
# Until the new crate names have a release on crates.io, the baseline is the
# old crate (see old_name below) and the result is a report, not a block.
#
# Needs cargo-semver-checks on the PATH (CI installs a pinned version:
# see .github/workflows/ci.yml) and network access to crates.io.

set -uo pipefail
# The crates whose breaking change blocks; the others only report.
frozen=" ${SEMVER_BLOCKING:-anyway-stream-proto anyway-dns} "
root=$(git rev-parse --show-toplevel 2>/dev/null || pwd)
cd "$root"

summary=${GITHUB_STEP_SUMMARY:-/dev/null}
broken=()
failed=()
blocked=()
rows=()

# --release-type minor: the versions are pre-releases, between which
# Cargo's rules allow any change, so left to itself the tool would skip
# every lint. Declaring the release a minor one runs exactly the lints
# whose change needs a new major version: the breaking ones.
is_alpha() { case $1 in *-alpha*) return 0 ;; *) return 1 ;; esac; }

# The rename from paradiso-* (transition). Until a crate has a release under
# its new name on crates.io, its baseline is the latest release of the old
# crate, with [package] name (and [lib] name) rewritten to the new name:
# cargo-semver-checks finds the baseline package by the current package's
# name and takes the library name from the manifest, so the rewrite is
# enough (--baseline-root; --baseline-rev does not work across a rename).
# A crate that depends on renamed siblings still resolves the old sibling
# names from crates.io, so the types it re-exports have other paths in the
# baseline: a break reported for that reason is a false one. So while the
# map is used for a crate, its result is a report and never blocks, except
# anyway-dns, which has no renamed sibling and blocks (see map_blocks); the
# first release under the new name is checked by hand (a rustdoc JSON
# comparison, with the old crate name rewritten to the new one). Delete this
# map, old_baseline and the "via_map" lines after the first release of the
# new names; check() then asks crates.io for the new name itself.
declare -A old_name=(
  [anyway-dns]=paradiso-dns
  [anyway-stream-proto]=paradiso-proto
  [anyway-stream]=paradiso
  [anyway-stream-audio]=paradiso-audio
  [anyway-card-layout]=paradiso-card-layout
)
baseline_dirs=()
trap 'rm -rf "${baseline_dirs[@]}"' EXIT
via_map=" "
map_blocks=" anyway-dns "

# Whether crate $1 has a release on crates.io.
on_crates_io() {
  curl -fsS -o /dev/null -A "anyway-stream-ci semver-report" "https://crates.io/api/v1/crates/$1" 2>/dev/null
}

# Prints the directory of the renamed baseline of crate $1 (old name $2).
old_baseline() {
  local crate=$1 old=$2 version dir meta tgz
  dir=$(mktemp -d) || return 1
  baseline_dirs+=("$dir")
  # Files, not pipes: a pipe into tar or a parser can end the transfer early
  # (curl: (23)). No python3 or jq: the CI container has neither, so the
  # version is cut out of the JSON with grep and sed.
  meta="$dir.json"
  tgz="$dir.crate"
  baseline_dirs+=("$meta" "$tgz")
  curl -fsS -A "anyway-stream-ci semver-report" -o "$meta" "https://crates.io/api/v1/crates/$old" || return 1
  version=$(grep -o '"max_version" *: *"[^"]*"' "$meta" | head -n 1 | sed 's/.*: *"\(.*\)"/\1/')
  # Fail closed: anything but a semver-looking version is no baseline.
  case $version in
    [0-9]*.[0-9]*.[0-9]*) ;;
    *) return 1 ;;
  esac
  case $version in *[!0-9A-Za-z.+-]*) return 1 ;; esac
  curl -fsSL -A "anyway-stream-ci semver-report" -o "$tgz" "https://crates.io/api/v1/crates/$old/$version/download" || return 1
  tar -xzf "$tgz" -C "$dir" --strip-components=1 || return 1
  grep -q "^name = \"$old\"\$" "$dir/Cargo.toml" || return 1
  # The package name, and the library name that cargo package writes out
  # in full (name = "paradiso_proto").
  # (For a crate without a hyphen, such as `paradiso`, the two are the same
  # text: the first one is the package, the others are the library.)
  sed -i -e "0,/^name = \"$old\"\$/s//name = \"$crate\"/" \
    -e "s/^name = \"$old\"\$/name = \"${crate//-/_}\"/" \
    -e "s/^name = \"${old//-/_}\"\$/name = \"${crate//-/_}\"/" "$dir/Cargo.toml"
  printf '%s\n' "$dir"
}

# The version of $1 in this tree (the end of `cargo pkgid`'s answer:
# ...#X.Y.Z, or ...#name@X.Y.Z).
tree_version() {
  local id
  id=$(cargo pkgid -p "$1" "${@:2}" 2>/dev/null) || return 1
  id=${id##*#}
  printf '%s\n' "${id##*@}"
}

# Whether a breaking change in crate $1, found against baseline version
# $2 (empty if unknown), blocks. Prints nothing; returns 0 for yes.
blocks() {
  case $frozen in *" $1 "*) ;; *) return 1 ;; esac
  # A check against the renamed old crate reports and does not block, except
  # for a crate with no renamed sibling (anyway-dns depends on none, so the
  # sibling false positives that made the others non-blocking cannot occur).
  case $via_map in *" $1 "*) case $map_blocks in *" $1 "*) ;; *) return 1 ;; esac ;; esac
  local mine
  mine=$(tree_version "$1") || mine=""
  is_alpha "$mine" && return 1
  # Cannot tell: block (fail closed) rather than wave a break through.
  [ -z "$mine" ] || [ -z "$2" ] && return 0
  is_alpha "$2" && return 1
  return 0
}

check() { # $1 = crate, rest = arguments for cargo semver-checks
  local crate=$1 out status baseline root
  shift
  if [ -n "${old_name[$crate]:-}" ] && ! on_crates_io "$crate"; then
    if root=$(old_baseline "$crate" "${old_name[$crate]}"); then
      set -- "$@" --baseline-root "$root"
      via_map="$via_map$crate "
    else
      echo "::warning title=semver-checks::$crate: no baseline (not on crates.io under its new name, and the old crate ${old_name[$crate]} could not be prepared)"
    fi
  fi
  local manifest=() a prev=""
  for a in "$@"; do
    [ "$prev" = "--manifest-path" ] && manifest=(--manifest-path "$a")
    prev=$a
  done
  out=$(mktemp)
  echo "::group::$crate"
  cargo semver-checks --package "$crate" --release-type minor "$@" 2>&1 | tee "$out"
  status=${PIPESTATUS[0]}
  echo "::endgroup::"
  # The baseline's version, from the tool's line "Parsing NAME vX.Y.Z
  # (baseline)". In CI the tool colours its lines, so the colour codes are
  # taken out first (seen on the first beta's pull request, where the line
  # was not found and the break blocked). If the line is not found, a
  # frozen crate's break blocks (see blocks).
  baseline=$(sed 's/\x1b\[[0-9;]*m//g' "$out" |
    sed -n 's/^ *Parsing [^ ]* v\([^ ]*\) (baseline.*/\1/p' | head -n 1)
  local result="no break found"
  if [ "$status" = 0 ]; then
    echo "semver-report: $crate: no breaking change found"
  elif grep -q 'semver requires new major version' "$out"; then
    broken+=("$crate")
    result="BREAKING (report)"
    if blocks "$crate" "$baseline"; then
      blocked+=("$crate")
      result="BREAKING (blocks)"
      echo "::error title=semver-checks::$crate: breaking changes against its last published version, $baseline, which a beta crate may not make (see the log)"
    fi
    grep -E '^--- failure ' "$out" | sed "s/^--- failure \(.*\) ---$/semver-report: $crate: \1/"
    [ ${#blocked[@]} -gt 0 ] && [ "${blocked[${#blocked[@]}-1]}" = "$crate" ] ||
      echo "::warning title=semver-checks::$crate: breaking changes against its last published version (see the log)"
  else
    failed+=("$crate")
    result="could not run"
    echo "::warning title=semver-checks::$crate: the check could not run (see the log)"
  fi
  rows+=("| $crate | $(tree_version "$crate" "${manifest[@]}" || true) | ${baseline:-unknown} | $result |")
  rm -f "$out"
}

check anyway-dns --default-features --features std
check anyway-stream-proto --default-features
check anyway-stream --default-features
check anyway-stream-audio --default-features
check anyway-card-layout --manifest-path macos-driver/Cargo.toml --default-features

{
  echo "## Semver report"
  echo
  echo "| Crate | In this tree | Baseline (crates.io) | Result |"
  echo "|---|---|---|---|"
  printf '%s\n' "${rows[@]}"
  echo
  if [ ${#broken[@]} -eq 0 ] && [ ${#failed[@]} -eq 0 ]; then
    echo "No breaking change found against the last published versions."
  fi
  if [ ${#broken[@]} -gt 0 ]; then
    echo "Breaking changes in: ${broken[*]}. Each must be marked \"Breaking\""
    echo "in the README's change list. Known false finding: anyway-stream-proto's"
    echo "\`dns\` module, re-exported whole from anyway-dns (\`pub use"
    echo "anyway_dns::wire as dns\`), is reported as removed with its items."
  fi
  if [ ${#failed[@]} -gt 0 ]; then
    echo "Could not run for: ${failed[*]} (see the log)."
  fi
  if [ ${#blocked[@]} -gt 0 ]; then
    echo
    echo "BLOCKING: ${blocked[*]} (frozen at beta, and beta or later on both sides)."
  else
    echo
    echo "Not blocking: only${frozen}block, and only when neither their"
    echo "version nor their baseline's is an alpha."
  fi
} | tee -a "$summary"

# A check that could not run fails, whatever the crate: "could not run" must
# never look like "nothing found".
if [ ${#failed[@]} -gt 0 ]; then
  echo "::error title=semver-checks::could not run for: ${failed[*]}"
  exit 1
fi
if [ ${#blocked[@]} -gt 0 ]; then
  echo "::error title=semver-checks::breaking changes in frozen crates: ${blocked[*]}"
  exit 1
fi
exit 0
