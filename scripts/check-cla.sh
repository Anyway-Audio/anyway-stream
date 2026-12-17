#!/usr/bin/env bash
# SPDX-License-Identifier: AGPL-3.0-or-later
# Copyright (C) 2026 Chase Fiore

# Fails if a commit of a pull request is authored by someone who has not
# signed the Contributor Licence Agreement (CLA.md), that is, whose GitHub
# login is not a line of CLA-SIGNATURES. The maintainer's own commits and
# Dependabot's are exempt.
#
# Reads, on standard input, one line per commit: its id, a tab, and the
# GitHub login of its author (empty when GitHub could not match the
# author's email address to an account). CI makes that list with
#
#   gh api "repos/OWNER/REPO/pulls/N/commits" --paginate \
#     --jq '.[] | [.sha, (.author.login // "")] | @tsv'
#
# and the same works by hand. Logins are compared without regard to case,
# as GitHub's are.

set -euo pipefail
cd "$(git rev-parse --show-toplevel)"

exempt=("TheChaseFiore" "dependabot[bot]")

if [ ! -f CLA-SIGNATURES ]; then
  echo "check-cla: CLA-SIGNATURES is missing"
  exit 1
fi
# The signed logins: one per line; blank lines and lines starting with #
# are skipped, as is anything after the first space.
signed=$(sed -e 's/#.*//' -e 's/[[:space:]].*//' CLA-SIGNATURES | grep -v '^$' | tr '[:upper:]' '[:lower:]' || true)

bad=0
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
if [ "$bad" = 1 ]; then
  exit 1
fi
echo "check-cla: every author of the $count commits has signed the CLA or is exempt"
