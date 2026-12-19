#!/usr/bin/env bash
# SPDX-License-Identifier: AGPL-3.0-or-later
# Copyright (C) 2026 Chase Fiore

# Each crate that reads a setting through env_alias.rs holds its own copy
# (a file outside the crate directory is not in the published package, and
# the `test-hooks` feature must build from the package); so does each
# Windows card tool that logs from a real-time thread through rtlog.rs.
# Fails unless every copy of each is byte-identical, and unless no source
# file reaches out of its crate with `#[path = "../../..."]`.

set -euo pipefail
cd "$(git rev-parse --show-toplevel)"
bad=0
total=0
# The shared files, and how many copies each must have at least.
for spec in env_alias.rs:2 rtlog.rs:2; do
  name=${spec%%:*}
  least=${spec##*:}
  first=""
  count=0
  while IFS= read -r f; do
    count=$((count + 1))
    if [ -z "$first" ]; then first=$f; continue; fi
    if ! cmp -s "$first" "$f"; then
      echo "check-env-alias-copies: $f differs from $first"
      bad=1
    fi
  done < <(git ls-files -- "*/$name")
  if [ "$count" -lt "$least" ]; then
    echo "check-env-alias-copies: $count copies of $name found, expected at least $least"
    exit 1
  fi
  total=$((total + count))
done
count=$total
if out=$(git grep -n '#\[path = "\.\./\.\./' -- 'crates/*.rs' 'tools/*.rs'); then
  echo "check-env-alias-copies: a source file reaches outside its crate:"
  echo "$out"
  bad=1
fi
if [ "$bad" = 1 ]; then exit 1; fi
echo "check-env-alias-copies: $count copies (env_alias.rs, rtlog.rs), each identical; no #[path] leaves a crate"
