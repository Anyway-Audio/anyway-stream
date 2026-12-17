#!/usr/bin/env bash
# SPDX-License-Identifier: AGPL-3.0-or-later
# Copyright (C) 2026 Chase Fiore

# A reminder and a record, not proof of identity: fails if a commit of a
# pull request is authored by someone whose GitHub login is not on a line of
# CLA-SIGNATURES (that is, who has not signed the Contributor Licence
# Agreement, CLA.md). The maintainer's own commits and Dependabot's are
# exempt. GitHub names a commit's author from its email address, which
# anyone can set; a maintainer confirms that a login added to
# CLA-SIGNATURES was added by that person.
#
# Reads, on standard input, one line per commit: its id, a tab, and the
# GitHub login of its author (empty when GitHub could not match the
# author's email address to an account). CI makes that list with
#
#   gh api "repos/OWNER/REPO/pulls/N/commits" --paginate \
#     --jq '.[] | [.sha, (.author.login // "")] | @tsv'
#
# and the same works by hand. That API lists at most 250 commits, so a list
# of 250 or more fails: split the pull request. The signatures are read from
# the file named by CLA_SIGNATURES (default: CLA-SIGNATURES at the top of
# the repository). Each signature line is "LOGIN VERSION [DATE]", VERSION
# being the CLA version signed (e.g. 0.1). Logins are compared without
# regard to case, as GitHub's are. In CI this script is taken from the base
# branch, not from the pull request.

set -euo pipefail
cd "$(git rev-parse --show-toplevel)"

exempt=("TheChaseFiore" "dependabot[bot]")
max_commits=250
signatures=${CLA_SIGNATURES:-CLA-SIGNATURES}

summary() {
  if [ -n "${GITHUB_STEP_SUMMARY:-}" ]; then
    printf '%s\n' "$@" >>"$GITHUB_STEP_SUMMARY"
  fi
}
summary "### CLA signatures" "" \
  "A reminder and a record, not proof of identity: commit authors are named by their email address, which anyone can set. A maintainer confirms that each login added to CLA-SIGNATURES is that person's own (see CONTRIBUTING.md)." ""

if [ ! -f "$signatures" ]; then
  echo "check-cla: $signatures is missing"
  exit 1
fi

bad=0
# The signed logins: blank lines and anything after a # are skipped; every
# other line must be "LOGIN VERSION [DATE]".
signed=""
lineno=0
while IFS= read -r line || [ -n "$line" ]; do
  lineno=$((lineno + 1))
  line=${line%%#*}
  read -r login version _ <<<"$line" || true
  [ -n "${login:-}" ] || continue
  if ! [[ "${version:-}" =~ ^[0-9]+\.[0-9]+$ ]]; then
    echo "::error::$signatures line $lineno: write \"LOGIN VERSION [DATE]\", e.g. \"octocat 0.1 2027-01-15\" (the CLA version signed)"
    bad=1
    continue
  fi
  signed+="$(tr '[:upper:]' '[:lower:]' <<<"$login")"$'\n'
done <"$signatures"

count=0
while IFS=$'\t' read -r sha login || [ -n "${sha:-}" ]; do
  [ -n "$sha" ] || continue
  count=$((count + 1))
  short=${sha:0:12}
  if [ -z "${login:-}" ]; then
    echo "::error::commit $short: GitHub could not match its author's email address to an account; author it with an address linked to your account (see CONTRIBUTING.md)"
    bad=1
    continue
  fi
  lower=$(tr '[:upper:]' '[:lower:]' <<<"$login")
  for e in "${exempt[@]}"; do
    if [ "$lower" = "$(tr '[:upper:]' '[:lower:]' <<<"$e")" ]; then
      continue 2
    fi
  done
  if ! grep -qxF -- "$lower" <<<"$signed"; then
    echo "::error::commit $short: its author, $login, is not in CLA-SIGNATURES; read CLA.md and add your login there (see CONTRIBUTING.md)"
    bad=1
  fi
done
if [ "$count" = 0 ]; then
  echo "check-cla: no commits read"
  exit 1
fi
if [ "$count" -ge "$max_commits" ]; then
  echo "::error::$count commits: GitHub lists at most $max_commits, so some cannot be checked; split the pull request"
  summary "Failed: $count commits, at or over the $max_commits that can be checked."
  exit 1
fi
if [ "$bad" = 1 ]; then
  summary "Failed: see the errors above."
  exit 1
fi
summary "Every author of the $count commits is in CLA-SIGNATURES or exempt."
echo "check-cla: every author of the $count commits is in CLA-SIGNATURES or exempt"
