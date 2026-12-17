#!/usr/bin/env bash
# This Source Code Form is subject to the terms of the Mozilla Public
# License, v. 2.0. If a copy of the MPL was not distributed with this
# file, You can obtain one at https://mozilla.org/MPL/2.0/.

# Checks a list of crate@version before anything is published: every name
# is one of the eight published crates, the names are in the publish order
# of docs/RELEASING.md ("Publish order") with none twice, and each version
# is the version in that crate's Cargo.toml (read with `cargo metadata`).
# Prints "crate manifest-path" lines on success; exits 1 on the first
# problem, so a mismatch is found before any publish.
#
# Usage: scripts/check-publish-list.sh crate@version ...

set -euo pipefail
set -f # the arguments are never globs
cd "$(git rev-parse --show-toplevel)"

# Publish order, as in docs/RELEASING.md. Keep the two in step.
order=(
  "paradiso-dns crates/paradiso-dns/Cargo.toml"
  "paradiso-proto crates/paradiso-proto/Cargo.toml"
  "paradiso crates/paradiso/Cargo.toml"
  "paradiso-audio crates/paradiso-audio/Cargo.toml"
  "paradiso-card-layout macos-driver/layout/Cargo.toml"
  "paradiso-card macos-driver/card/Cargo.toml"
  "paradiso-card-bridge crates/paradiso-card-bridge/Cargo.toml"
  "paradiso-cli tools/paradiso-cli/Cargo.toml"
)

if [ "$#" -eq 0 ]; then
  echo "check-publish-list: the list is empty" >&2
  exit 1
fi

last=-1
for spec in "$@"; do
  if [[ ! "$spec" =~ ^[a-z-]+@[0-9A-Za-z.+-]+$ ]]; then
    echo "check-publish-list: bad entry '$spec' (want crate@version)" >&2
    exit 1
  fi
  name="${spec%@*}"
  vers="${spec#*@}"
  idx=-1
  for i in "${!order[@]}"; do
    if [ "${order[$i]%% *}" = "$name" ]; then idx=$i; fi
  done
  if [ "$idx" -lt 0 ]; then
    echo "check-publish-list: '$name' is not a published crate of this repository" >&2
    exit 1
  fi
  if [ "$idx" -le "$last" ]; then
    echo "check-publish-list: '$name' is repeated or out of publish order" >&2
    exit 1
  fi
  last=$idx
  manifest="${order[$idx]#* }"
  have=$(cargo metadata --no-deps --format-version 1 --manifest-path "$manifest" \
    | python3 -I -c 'import json,sys
d = json.load(sys.stdin)
m = sys.argv[1]
print(next(p["version"] for p in d["packages"] if p["name"] == m))' "$name")
  if [ "$have" != "$vers" ]; then
    echo "check-publish-list: $name is $have in $manifest, not $vers" >&2
    exit 1
  fi
  echo "$name $manifest"
done
