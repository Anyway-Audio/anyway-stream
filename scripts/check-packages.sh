#!/usr/bin/env bash
# This Source Code Form is subject to the terms of the Mozilla Public
# License, v. 2.0. If a copy of the MPL was not distributed with this
# file, You can obtain one at https://mozilla.org/MPL/2.0/.

# Fails unless the file list of every crate `cargo publish` would upload
# (`cargo package --list`, both workspaces) holds LICENSE and a README.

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
done < <(git ls-files -z -- 'Cargo.toml' '*/Cargo.toml')
if [ "$bad" = 1 ]; then exit 1; fi
echo "check-packages: all $count packaged crates hold LICENSE and README.md"
