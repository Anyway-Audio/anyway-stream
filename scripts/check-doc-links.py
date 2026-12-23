#!/usr/bin/env python3
# SPDX-License-Identifier: AGPL-3.0-or-later
# Copyright (C) 2026 Chase Fiore

"""Fails if a tracked Markdown file links to a file that is not in the
repository.

Checked: inline links and images, `[text](target)`, and reference
definitions, `[name]: target`, whose target is a path. The path is taken
from the linking file's directory (or from the repository's root when it
starts with `/`), and must be a tracked file or a directory with tracked
files.

Not checked: links with a scheme (`https:`, `mailto:`), the part after
`#` (that a heading of that name exists), links that are only `#...`,
anything inside a code block or code span, and file names that are
written without a link.

Usage: scripts/check-doc-links.py            (the repository)
       scripts/check-doc-links.py --self-test
"""

import posixpath
import re
import subprocess
import sys
from urllib.parse import unquote

INLINE = re.compile(r"\]\(\s*<?([^)\s>]+)>?(?:\s+[\"'(][^)]*)?\)")
DEFINITION = re.compile(r"^ {0,3}\[[^\]]+\]:\s*<?(\S+?)>?(?:\s|$)")
SCHEME = re.compile(r"^[A-Za-z][A-Za-z0-9+.-]*:")
FENCE = re.compile(r"^\s*(```|~~~)")
SPAN = re.compile(r"`[^`]*`")


def targets(text):
    """The link targets of a Markdown text, with their line numbers."""
    fenced = False
    for number, line in enumerate(text.splitlines(), 1):
        if FENCE.match(line):
            fenced = not fenced
            continue
        if fenced:
            continue
        line = SPAN.sub("``", line)
        found = INLINE.findall(line)
        definition = DEFINITION.match(line)
        if definition:
            found.append(definition.group(1))
        for target in found:
            yield number, target


def path_of(source, target):
    """The repository path a target names, or None when it is not a path."""
    if SCHEME.match(target) or target.startswith("#"):
        return None
    path = unquote(target.split("#", 1)[0].split("?", 1)[0])
    if not path:
        return None
    if path.startswith("/"):
        return posixpath.normpath(path.lstrip("/"))
    return posixpath.normpath(posixpath.join(posixpath.dirname(source), path))


def broken(files, read):
    """(file, line, target) for each link to a path that is not in `files`."""
    known = set(files)
    for name in files:
        parts = name.split("/")
        known.update("/".join(parts[:n]) for n in range(1, len(parts)))
    known.add(".")
    out = []
    for name in sorted(files):
        if not name.endswith(".md"):
            continue
        for number, target in targets(read(name)):
            path = path_of(name, target)
            if path is not None and path.rstrip("/") not in known:
                out.append((name, number, target))
    return out


def self_test():
    tree = {
        "README.md": "\n".join(
            [
                "[a](docs/a.md) [b](docs/a.md#part) [c](https://example.org/x.md)",
                "[d](#here) [e](docs/) ![f](docs/pic.png \"title\") [g](/docs/a.md)",
                "`[h](no/such.md)`",
                "```",
                "[i](no/such.md)",
                "```",
                "[j]: docs/a.md",
                "[k](docs/gone.md) and [l](docs/a.md)",
                "[m]: docs/gone-too.md",
                "[n](mailto:a@example.org) [o](docs/with%20space.md)",
            ]
        ),
        "docs/a.md": "[up](../README.md) [out](../../outside.md) [same](a.md) [x](design/b.md)",
        "docs/pic.png": "",
        "docs/with space.md": "",
        "docs/notes.txt": "[not markdown](no/such.md)",
    }
    got = broken(list(tree), tree.__getitem__)
    want = [
        ("README.md", 8, "docs/gone.md"),
        ("README.md", 9, "docs/gone-too.md"),
        ("docs/a.md", 1, "../../outside.md"),
        ("docs/a.md", 1, "design/b.md"),
    ]
    if got != want:
        print("check-doc-links: self-test FAILED\n  got  %r\n  want %r" % (got, want))
        return 1
    print("check-doc-links: self-test passed")
    return 0


def main():
    if sys.argv[1:] == ["--self-test"]:
        return self_test()
    if sys.argv[1:]:
        print(__doc__)
        return 2
    root = subprocess.run(
        ["git", "rev-parse", "--show-toplevel"], check=True, capture_output=True, text=True
    ).stdout.strip()
    files = subprocess.run(
        ["git", "-C", root, "ls-files", "-z"], check=True, capture_output=True, text=True
    ).stdout.split("\0")
    files = [f for f in files if f]

    def read(name):
        with open(posixpath.join(root, name), encoding="utf-8") as f:
            return f.read()

    found = broken(files, read)
    for name, number, target in found:
        print("check-doc-links: %s:%d links to %s, which is not in the repository" % (name, number, target))
    if found:
        return 1
    count = sum(1 for f in files if f.endswith(".md"))
    print("check-doc-links: no broken link to a file in %d Markdown files" % count)
    return 0


if __name__ == "__main__":
    sys.exit(main())
