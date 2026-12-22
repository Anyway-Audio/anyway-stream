#!/usr/bin/env python3
# SPDX-License-Identifier: AGPL-3.0-or-later
# Copyright (C) 2026 Chase Fiore
"""The verdict of docs/phc-perf-protocol.md, "The held-out check", on one
directory of scripts/ptp-perf-compare.sh. The rule was written before
this program, and both before the data; the text there decides if the two
disagree.

    python3 -I scripts/ptp-perf-heldout.py DIR --anyway-servo PATH [--drop-round N]...

PATH is Anyway Base's anyway-servo at the commit the protocol names.
--drop-round leaves a round out, for the reasons the protocol allows only.
"""

import argparse
import bisect
import math
import os
import random
import re
import statistics
import subprocess
import sys

WARMUP = 120.0
BLOCK = 60
DRAWS = 10_000
LINE = re.compile(r"^t=([0-9.]+) offset_ns=(-?\d+) .*? raw=(\S+)$")


def read_judge(path):
    """[(t, narrowest offset, mean offset, narrowest width)]"""
    out = []
    for line in open(path, encoding="utf-8"):
        m = LINE.match(line.strip())
        if not m:
            continue
        b = [(float(o), int(w)) for o, w in (x.split(":") for x in m.group(3).split(","))]
        off, w = min(b, key=lambda x: x[1])
        kept = [o for o, win in b if win <= w + w // 16 + 1]
        out.append((float(m.group(1)), off, sum(kept) / len(kept), w))
    return out


def rank(sorted_values, p):
    return sorted_values[max(1, math.ceil(len(sorted_values) * p)) - 1]


def p99(values):
    return rank(sorted(values), 0.99)


def episodes(run):
    """Index ranges [first, last] of the protocol's episodes."""
    if not run:
        return []
    usual = statistics.median(r[3] for r in run)
    out, start = [], None
    for i, r in enumerate(run + [(0, 0, 0, usual)]):
        if r[3] <= usual - 40:
            start = i if start is None else start
        elif start is not None:
            if i - start >= 3:
                out.append((start, i - 1))
            start = None
    return out


def settle(run, column, threshold=100.0, hold=60.0):
    start = None
    for r in run:
        if abs(r[column]) < threshold:
            start = r[0] if start is None else start
            if r[0] - start >= hold:
                return start
        else:
            start = None
    return start if start is not None else math.inf


def after(run, column, cut=()):
    """|offset| after the warm-up, without the time ranges in `cut`."""
    return [abs(r[column]) for r in run
            if r[0] >= WARMUP and not any(a <= r[0] <= b for a, b in cut)]


def interval(ours, theirs):
    """95 % moving-block bootstrap of p99(ours) - p99(theirs), pooled."""
    rng = random.Random(1)

    def prepare(runs):
        # Ranks instead of values, so that a draw is a count, not a sort.
        values = sorted(set(v for r in runs for v in r))
        return values, [[bisect.bisect_left(values, v) for v in r] for r in runs]

    def draw(values, runs):
        counts = [0] * len(values)
        total = 0
        for r in runs:
            need = len(r)
            total += need
            block = min(BLOCK, need)
            while need > 0:
                at = rng.randrange(len(r) - block + 1)
                for v in r[at:at + min(block, need)]:
                    counts[v] += 1
                need -= block
        over = total - math.ceil(total * 0.99)
        i = len(counts) - 1
        while counts[i] <= over:
            over -= counts[i]
            i -= 1
        return values[i]

    a, b = prepare(ours), prepare(theirs)
    d = sorted(draw(*a) - draw(*b) for _ in range(DRAWS))
    return rank(d, 0.025), rank(d, 0.975)


def live(title, runs, ours, theirs, column):
    """The conditions of A.1; (all hold, interval)."""
    print(f"{title}: {ours} against {theirs}")
    a = [after(r, column) for r in runs[ours].values()]
    b = [after(r, column) for r in runs[theirs].values()]
    pa, pb = p99(sum(a, [])), p99(sum(b, []))
    low, high = interval(a, b)
    rounds = [(p99(x), p99(y)) for x, y in zip(a, b)]
    ma, mb = (statistics.median(sum(x, [])) for x in (a, b))
    sa, sb = (max(settle(r, column) for r in runs[c].values()) for c in (ours, theirs))
    checks = [
        (f"pooled p99 {pa:.1f} against {pb:.1f} ns", pa < pb),
        (f"95 % interval of the difference {low:+.1f} to {high:+.1f} ns, below 0", high < 0),
        ("each round's p99 lower: " + ", ".join(f"{x:.1f}/{y:.1f}" for x, y in rounds),
         all(x < y for x, y in rounds)),
        (f"median {ma:.1f} against {mb:.1f} ns, at most 1 worse", ma <= mb + 1),
        (f"worst settling {sa:.0f} against {sb:.0f} s, at most 1 slower", sa <= sb + 1),
    ]
    for text, ok in checks:
        print(f"  {'holds' if ok else 'FAILS'}  {text}")
    ca = [after(r, column, [(r[i][0], r[j][0] + 60) for i, j in episodes(r)])
          for r in runs[ours].values()]
    cb = [after(r, column, [(r[i][0], r[j][0] + 60) for i, j in episodes(r)])
          for r in runs[theirs].values()]
    print(f"  (beside, not deciding: without episodes, p99 {p99(sum(ca, [])):.1f} "
          f"against {p99(sum(cb, [])):.1f} ns)")
    return all(ok for _, ok in checks), low, high


def replay(tool, path, smooth):
    """{servo: (RMS, p99)} against the stand-in for the truth."""
    text = subprocess.run([tool, "replay", path, "--warmup", str(WARMUP), "--smooth", str(smooth)],
                          check=True, capture_output=True, text=True).stdout
    out = {}
    for line in text.split("Measured offsets")[0].splitlines():
        f = [x.strip() for x in line.split("|")]
        if len(f) > 4 and f[1].endswith("(replayed)"):
            out[f[1].split()[0]] = (float(f[2]), float(f[3]))
    return out


def main():
    p = argparse.ArgumentParser()
    p.add_argument("dir")
    p.add_argument("--anyway-servo", required=True)
    p.add_argument("--drop-round", type=int, action="append", default=[])
    a = p.parse_args()
    first, second = {}, {}
    for name in sorted(os.listdir(a.dir)):
        m = re.match(r"r(\d+)-(\w+)\.judge(2?)\.txt$", name)
        if m and int(m.group(1)) not in a.drop_round:
            into = second if m.group(3) else first
            into.setdefault(m.group(2), {})[int(m.group(1))] = read_judge(os.path.join(a.dir, name))
    if a.drop_round:
        print(f"rounds left out: {a.drop_round}")
    print("Episodes, and readings by the first judge, per run:")
    for c, rs in first.items():
        print(f"  {c}: " + ", ".join(f"r{k}: {len(episodes(r))} ({len(r)})" for k, r in sorted(rs.items())))
    print()

    def outcome(ok, fail):
        return "PASS" if ok else "FAIL" if fail else "UNDECIDED"

    ok, low, _ = live("A.1, mean of the first judge's brackets", first, "a1", "l1", 2)
    print("\nA.2, adaptive against PI on the programs' own logs (RMS / p99 ns):")
    ok2, pi_wins = True, True
    for smooth in (16, 8):
        rows = []
        for c in ("l1", "a1"):
            for k in sorted(first[c]):
                r = replay(a.anyway_servo, os.path.join(a.dir, f"r{k}-{c}.self.txt"), smooth)
                rows.append((r["adaptive"], r["PI"]))
                print(f"  {smooth:2} s r{k}-{c}: adaptive {r['adaptive'][0]} / {r['adaptive'][1]}, "
                      f"PI {r['PI'][0]} / {r['PI'][1]}")
        lower = sum(x[0] < y[0] for x, y in rows)
        higher = sum(x[0] > y[0] for x, y in rows)
        mx, my = (statistics.fmean(r[i][1] for r in rows) for i in (0, 1))
        good = lower >= len(rows) - 1 and mx <= my
        print(f"  {'holds' if good else 'FAILS'}  RMS lower in {lower} of {len(rows)}; "
              f"mean p99 {mx:.1f} against {my:.1f}")
        ok2 = ok2 and good
        pi_wins = pi_wins and higher > len(rows) / 2
    print(f"\nA: {outcome(ok and ok2, low > 0 or pi_wins)}\n")

    if "a8m" in second and "l8" in second:
        ok, low, _ = live("B, narrowest bracket of the second judge", second, "a8m", "l8", 1)
        bias = statistics.fmean(r[1] - r[2] for rs in first.values() for run in rs.values() for r in run)
        good = abs(bias) <= 2
        print(f"  {'holds' if good else 'FAILS'}  narrowest less mean {bias:+.2f} ns, within 2")
        print(f"\nB: {outcome(ok and good, low > 0)}")
    else:
        print("B: not answered (no second judge, or no a8m and l8)")


if __name__ == "__main__":
    sys.exit(main())
