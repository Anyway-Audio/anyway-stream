#!/usr/bin/env bash
# SPDX-License-Identifier: AGPL-3.0-or-later
# Copyright (C) 2026 Chase Fiore

# Checks a list of crate@version before anything is published: every name
# is one of the nine published crates, the names are in the publish order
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
  "anyway-dns crates/anyway-dns/Cargo.toml"
  "anyway-stream-proto crates/anyway-stream-proto/Cargo.toml"
  "anyway-ptp-servo crates/anyway-ptp-servo/Cargo.toml"
  "anyway-clock-discipline crates/anyway-clock-discipline/Cargo.toml"
  "anyway-stream crates/anyway-stream/Cargo.toml"
  "anyway-stream-audio crates/anyway-stream-audio/Cargo.toml"
  "anyway-card-layout macos-driver/layout/Cargo.toml"
  "anyway-card macos-driver/card/Cargo.toml"
  "anyway-card-bridge crates/anyway-card-bridge/Cargo.toml"
  "anyway-cli tools/anyway-cli/Cargo.toml"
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
