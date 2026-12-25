# SPDX-License-Identifier: AGPL-3.0-or-later
# Copyright (C) 2026 Chase Fiore

"""Tests scripts/third-party-notices.py without cargo: a made-up package folder.

Usage: python3 -I scripts/test-third-party-notices.py
"""

import importlib.util
import os
import sys
import tempfile

here = os.path.dirname(os.path.abspath(__file__))
spec = importlib.util.spec_from_file_location("notices", os.path.join(here, "third-party-notices.py"))
notices = importlib.util.module_from_spec(spec)
spec.loader.exec_module(notices)


def fail(msg):
    print(f"test-third-party-notices: FAILED: {msg}", file=sys.stderr)
    sys.exit(1)


def put(root, rel, text):
    path = os.path.join(root, rel)
    os.makedirs(os.path.dirname(path), exist_ok=True)
    with open(path, "w", encoding="utf-8") as f:
        f.write(text)


with tempfile.TemporaryDirectory() as d:
    put(d, "Cargo.toml", "[package]\n")
    put(d, "LICENSE", "top text\n")
    put(d, "LICENSE-MIT", "mit text\n")
    put(d, "third_party/fiat/LICENSE", "fiat text\n")
    put(d, "vendor/copy/LICENSE", "top text\n")  # the same text again: not given twice
    put(d, "schemas/set-a/NOTICE", "amwa notice\n")
    put(d, "target/debug/LICENSE", "build output\n")  # never read
    put(d, "src/lib.rs", "not a licence\n")
    got = notices.licence_texts({"manifest_path": os.path.join(d, "Cargo.toml")})
    names = [n for n, _ in got]
    texts = sorted(t for _, t in got)
    if texts != ["amwa notice\n", "fiat text\n", "mit text\n", "top text\n"]:
        fail(f"texts {texts!r} from {names!r}")
    if "third_party/fiat/LICENSE" not in names or "schemas/set-a/NOTICE" not in names:
        fail(f"a file below the top folder is missing: {names!r}")
    if "LICENSE" not in names or "vendor/copy/LICENSE" in names:
        fail(f"the doubled text is not given once, from the top: {names!r}")

gnu = notices.system_entries("x86_64-unknown-linux-gnu")
if len(gnu) != 1 or "Rust standard library" not in gnu[0][0]:
    fail(f"gnu entries: {gnu!r}")
musl = notices.system_entries("aarch64-unknown-linux-musl", "1.2.5")
if len(musl) != 2 or "musl libc 1.2.5" not in musl[1][0] or "standard MIT license" not in musl[1][1]:
    fail(f"musl entries: {musl!r}")
print("test-third-party-notices: ok")
