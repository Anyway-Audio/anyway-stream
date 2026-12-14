#!/usr/bin/env bash
# This Source Code Form is subject to the terms of the Mozilla Public
# License, v. 2.0. If a copy of the MPL was not distributed with this
# file, You can obtain one at https://mozilla.org/MPL/2.0/.

# Fails if a tracked source file (Rust, shell, Python, C, Objective-C, Swift, or a
# workflow) does not carry the MPL-2.0 notice in its first ten lines, as
# CONTRIBUTING.md asks. Manifests, lock files, text and documentation are
# not source files here.

set -euo pipefail
cd "$(git rev-parse --show-toplevel)"
missing=0
while IFS= read -r f; do
  if ! head -n 10 "$f" | grep -q 'This Source Code Form is subject to the terms of the Mozilla Public'; then
    echo "check-mpl-notice: no MPL notice in the first ten lines: $f"
    missing=1
  fi
done < <(git ls-files -- '*.rs' '*.sh' '*.py' '*.c' '*.h' '*.m' '*.swift' '.github/workflows/*.yml')
if [ "$missing" = 1 ]; then
  echo "check-mpl-notice: add the notice (see CONTRIBUTING.md, \"Licence of contributions\")"
  exit 1
fi
echo "check-mpl-notice: every source file carries the notice"
