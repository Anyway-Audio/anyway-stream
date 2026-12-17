#!/usr/bin/env bash
# This Source Code Form is subject to the terms of the Mozilla Public
# License, v. 2.0. If a copy of the MPL was not distributed with this
# file, You can obtain one at https://mozilla.org/MPL/2.0/.

# Checks rule 1 of the deprecation policy (CONTRIBUTING.md, "Deprecation"):
# every `#[deprecated(...)]` in a tracked Rust file gives `since` and a
# `note`, and the note names a replacement ("use" or "replaced by").
# `#[deprecated]` alone, or with only one of the two, fails. It does not
# check the other rules (the item stays a minor release; removal only in a
# major; the CHANGELOG names both): those are for review.

set -euo pipefail
cd "$(git rev-parse --show-toplevel)"
git ls-files -z -- '*.rs' | python3 -I -c '
import re, sys
bad = 0
count = 0
for name in sys.stdin.buffer.read().split(b"\0"):
    if not name:
        continue
    path = name.decode()
    text = open(path, encoding="utf-8").read()
    for m in re.finditer(r"#\[deprecated\b(.*?)\]\s*$", text, re.S | re.M):
        count += 1
        body = m.group(1)
        line = text.count("\n", 0, m.start()) + 1
        problems = []
        if not re.search(r"\bsince\s*=", body):
            problems.append("no since")
        note = re.search(r"\bnote\s*=\s*\"((?:[^\"\\]|\\.)*)\"", body, re.S)
        if not note:
            problems.append("no note")
        elif not re.search(r"\b(use|replaced by|replace)\b", note.group(1), re.I):
            problems.append("the note names no replacement (use ...)")
        if problems:
            bad = 1
            print("check-deprecations: %s:%d: %s" % (path, line, ", ".join(problems)))
if bad:
    sys.exit(1)
print("check-deprecations: %d #[deprecated] attribute(s), each with since and a note naming its replacement" % count)
'
