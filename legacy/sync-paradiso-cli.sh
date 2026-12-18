#!/usr/bin/env bash
# SPDX-License-Identifier: AGPL-3.0-or-later
# Copyright (C) 2026 Chase Fiore

# Makes legacy/paradiso-cli/src and build.rs from tools/anyway-cli: the
# same code, plus one line on stderr at the start of `main` that says the
# command was renamed. `--check` changes nothing and fails if the copy is
# not what a sync would write (CI runs it).
#
# Why a copy: anyway-cli is a binary crate with no library, and a binary
# cannot be depended on, so `cargo install paradiso-cli` can only keep
# working if the shim holds the code. A file outside a crate's directory
# is not in its package, so the copy is real files, kept in step by this
# script. Run it again after any change to tools/anyway-cli, until the
# shims are published; then delete legacy/ (see legacy/README.md).

set -euo pipefail
cd "$(git rev-parse --show-toplevel)"
src=tools/anyway-cli
dst=legacy/paradiso-cli
notice='    eprintln!("paradiso is now `anyway` (cargo install anyway-cli)");'
mode=${1:-}
out=$dst
if [ "$mode" = "--check" ]; then out=$(mktemp -d); fi
mkdir -p "$out/src"
cp "$src/build.rs" "$out/build.rs"
cp "$src/LICENSE" "$out/LICENSE"
for f in "$src"/src/*.rs; do
  b=$(basename "$f")
  if [ "$b" = main.rs ]; then
    # The first line of `fn main()`, before the arguments are parsed, so
    # that --help and --version say it too.
    awk -v n="$notice" '{print} /^fn main\(\) \{$/ && !done {print n; done=1} END {if (!done) exit 3}' "$f" >"$out/src/$b"
  else
    cp "$f" "$out/src/$b"
  fi
done
if [ "$mode" = "--check" ]; then
  ok=0
  diff -r -x Cargo.toml -x README.md -x target "$out" "$dst" >/dev/null || ok=1
  rm -rf "$out"
  if [ "$ok" = 1 ]; then
    echo "sync-paradiso-cli: $dst is not a copy of $src; run legacy/sync-paradiso-cli.sh"
    exit 1
  fi
  echo "sync-paradiso-cli: $dst matches $src"
fi
