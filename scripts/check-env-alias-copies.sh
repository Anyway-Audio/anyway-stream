#!/usr/bin/env bash
# SPDX-License-Identifier: AGPL-3.0-or-later
# Copyright (C) 2026 Chase Fiore

# Some files are held as a copy by each crate that needs them, env_alias.rs
# (settings read by either name) and judged.rs (tests on a busy machine): a
# file outside the crate directory is not in the published package, and the
# `test-hooks` feature and the tests must build from the package. Fails
# unless every copy of each is byte-identical and there are two or more, and
# unless no source file reaches out of its crate with
# `#[path = "../../..."]`.

set -euo pipefail
cd "$(git rev-parse --show-toplevel)"
bad=0
total=0
for name in env_alias.rs judged.rs; do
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
  if [ "$count" -lt 2 ]; then
    echo "check-env-alias-copies: $count of $name found, two or more expected"
    bad=1
  fi
  total=$((total + count))
done
if out=$(git grep -n '#\[path = "\.\./\.\./' -- 'crates/*.rs' 'tools/*.rs'); then
  echo "check-env-alias-copies: a source file reaches outside its crate:"
  echo "$out"
  bad=1
fi
if [ "$bad" = 1 ]; then exit 1; fi
echo "check-env-alias-copies: $total copies, identical; no #[path] leaves a crate"
