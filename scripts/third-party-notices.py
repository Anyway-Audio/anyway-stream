# SPDX-License-Identifier: AGPL-3.0-or-later
# Copyright (C) 2026 Chase Fiore

"""Writes the licence notices of the crates linked into the `anyway` command.

Usage: python3 scripts/third-party-notices.py --target TRIPLE [-o FILE]

Run from the repository (it runs `cargo metadata --locked --filter-platform
TRIPLE`, which downloads the crates' sources if they are not there yet).
It walks the normal dependencies of `anyway-cli` for that target (not dev
or build dependencies, and not proc-macro crates or their dependencies,
which run in the compiler and are not linked), and for each crate from a
registry writes its name, version, licence expression and repository, then
the text of every licence file in its package (LICENSE*, LICENCE*, COPYING*,
NOTICE*, COPYRIGHT*, UNLICENSE*, and the manifest's `license-file`).
Identical texts are written once, with every crate that carries them.
The project's own crates are under LICENSE and are not listed.

Python 3.11 or later, standard library only. Exit status 0 on success, 1
if `cargo metadata` fails or `anyway-cli` is not in its output.
"""

import argparse
import hashlib
import json
import os
import re
import subprocess
import sys

ROOT_PACKAGE = "anyway-cli"
LICENCE_FILE = re.compile(r"^(licen[cs]e|copying|notice|copyright|unlicense)", re.I)


def metadata(target):
    out = subprocess.run(
        ["cargo", "metadata", "--format-version", "1", "--locked", "--filter-platform", target],
        check=True,
        stdout=subprocess.PIPE,
        stdin=subprocess.DEVNULL,
    ).stdout
    return json.loads(out)


def linked_packages(meta):
    packages = {p["id"]: p for p in meta["packages"]}
    nodes = {n["id"]: n for n in meta["resolve"]["nodes"]}
    roots = [p["id"] for p in meta["packages"] if p["name"] == ROOT_PACKAGE and p["source"] is None]
    if len(roots) != 1:
        raise SystemExit(f"third-party-notices: {ROOT_PACKAGE} not found once in cargo metadata")
    seen = set()
    stack = list(roots)
    while stack:
        pid = stack.pop()
        if pid in seen:
            continue
        pkg = packages[pid]
        if any("proc-macro" in t["kind"] for t in pkg["targets"]):
            continue
        seen.add(pid)
        for dep in nodes[pid]["deps"]:
            if any(k["kind"] is None for k in dep["dep_kinds"]):
                stack.append(dep["pkg"])
    return [packages[p] for p in seen if packages[p]["source"] is not None]


def licence_texts(pkg):
    folder = os.path.dirname(pkg["manifest_path"])
    names = set()
    try:
        for name in os.listdir(folder):
            if LICENCE_FILE.match(name) and os.path.isfile(os.path.join(folder, name)):
                names.add(name)
    except OSError:
        pass
    if pkg.get("license_file"):
        names.add(os.path.normpath(pkg["license_file"]))
    texts = []
    for name in sorted(names):
        path = os.path.join(folder, name)
        try:
            with open(path, "rb") as f:
                texts.append((name.replace(os.sep, "/"), f.read().decode("utf-8", "replace")))
        except OSError:
            pass
    return texts


def main():
    ap = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    ap.add_argument("--target", required=True)
    ap.add_argument("-o", "--output", default="-")
    args = ap.parse_args()

    try:
        meta = metadata(args.target)
    except subprocess.CalledProcessError as e:
        print(f"third-party-notices: cargo metadata failed ({e.returncode})", file=sys.stderr)
        return 1
    crates = sorted(linked_packages(meta), key=lambda p: (p["name"], p["version"]))

    lines = [
        "Third-party software in the `anyway` command",
        "",
        f"Target: {args.target}. The `anyway` command is under the GNU Affero",
        "General Public License, version 3 or later (LICENSE). It is linked with",
        "the crates below, each under its own licence. Each crate's licence",
        "expression is as its manifest gives it; the texts follow the list,",
        "each identical text once.",
        "",
    ]
    by_text = {}
    order = []
    for pkg in crates:
        label = f"{pkg['name']} {pkg['version']}"
        lines.append(f"- {label}: {pkg.get('license') or 'see its licence file'}"
                     + (f" ({pkg['repository']})" if pkg.get("repository") else ""))
        texts = licence_texts(pkg)
        if not texts:
            lines.append("  (no licence file in the published package)")
        for name, text in texts:
            key = hashlib.sha256(text.encode("utf-8")).hexdigest()
            if key not in by_text:
                by_text[key] = (text, [])
                order.append(key)
            by_text[key][1].append(f"{label} ({name})")
    lines.append("")
    for key in order:
        text, users = by_text[key]
        lines.append("=" * 72)
        lines.append("Used by: " + ", ".join(users))
        lines.append("=" * 72)
        lines.append("")
        lines.append(text.rstrip())
        lines.append("")

    body = "\n".join(lines) + "\n"
    if args.output == "-":
        sys.stdout.write(body)
    else:
        with open(args.output, "w", encoding="utf-8", newline="\n") as f:
            f.write(body)
        print(f"third-party-notices: {len(crates)} crates, {len(order)} distinct texts, wrote {args.output}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
