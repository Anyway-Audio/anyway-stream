#!/usr/bin/env bash
# SPDX-License-Identifier: AGPL-3.0-or-later
# Copyright (C) 2026 Chase Fiore

# Fails unless the file list of every crate `cargo publish` would upload
# (`cargo package --list`, both workspaces) holds LICENSE and a README.
# legacy/ is left out: its shims pin the new crates exactly, so no required
# job may package them (CI checks them in a job that is not required).

set -euo pipefail
cd "$(git rev-parse --show-toplevel)"
bad=0
count=0
while IFS= read -r -d '' manifest; do
  grep -q '^\[package\]' "$manifest" || continue
  grep -qE '^publish *= *false' "$manifest" && continue
  name=$(sed -n 's/^name *= *"\(.*\)"/\1/p' "$manifest" | head -n1)
  list=$(cargo package --list --allow-dirty --quiet --manifest-path "$manifest")
  count=$((count + 1))
  for want in LICENSE README.md; do
    if ! grep -qx "$want" <<<"$list"; then
      echo "check-packages: $name ($manifest) does not package $want"
      bad=1
    fi
  done
done < <(git ls-files -z -- 'Cargo.toml' '*/Cargo.toml' ':!legacy/')
if [ "$bad" = 1 ]; then exit 1; fi
echo "check-packages: all $count packaged crates hold LICENSE and README.md"
