#!/usr/bin/env python3
# SPDX-License-Identifier: AGPL-3.0-or-later
# Copyright (C) 2026 Chase Fiore
"""Reports runs of pi-side.sh.

    pi-side-report.py DIR... [--settle 60]

The error of the time a build follows is what the judges say this system
clock is off by (ptp4l's card - leader, and `anyway phc offset`'s system -
card), less what the build says. It holds the software stamps' own constant
asymmetry, the same for both builds: "about its mean" leaves that out.
Whole seconds are taken off, as the clocks' epochs differ.

Ends with status 1 if a build was judged for less than 90 % of the seconds.
"""
import argparse
import bisect
import math
import os
import re
import statistics
import sys

SECOND = 1_000_000_000


def whole(ns):
    return (ns + SECOND // 2) % SECOND - SECOND // 2


def lines(path, pattern):
    out = []
    with open(path, errors="replace") as f:
        for line in f:
            m = re.match(r"(\d+\.\d+) .*?" + pattern, line)
            if m:
                out.append((float(m[1]), *(int(g) if g else None for g in m.groups()[1:])))
    return out


class Judge:
    def __init__(self, path, pattern):
        self.x = lines(path, pattern)
        self.t = [t for t, _ in self.x]

    def at(self, t):
        i = bisect.bisect(self.t, t)
        if not 0 < i < len(self.t) or self.t[i] - self.t[i - 1] > 1:
            return None
        (a, x), (b, y) = self.x[i - 1], self.x[i]
        return x + (y - x) * (t - a) / (b - a)


def quantile(q, p):
    return q[min(len(q) - 1, int(p * len(q)))]


def figures(errors):
    v = list(errors)
    q = sorted(map(abs, v))
    return [quantile(q, .5), quantile(q, .99), q[-1],
            math.sqrt(statistics.fmean(e * e for e in v)), statistics.fmean(v),
            statistics.pstdev(v)]


def compare(what, one, a, other, b):
    both = a.keys() & b.keys()
    if not both:
        return
    nearer = sum(abs(b[t]) < abs(a[t]) for t in both)
    rms = [math.sqrt(statistics.fmean(x[t] ** 2 for t in both)) for x in (a, b)]
    # Ten-minute parts, as neighbouring seconds are not independent.
    parts = {}
    for t in both:
        parts.setdefault(t // 600, []).append(t)
    better = [sum(b[t] ** 2 for t in p) < sum(a[t] ** 2 for t in p)
              for p in parts.values() if len(p) > 300]
    print(f"{what}: {other} is nearer the leader than {one} in "
          f"{100 * nearer / len(both):.0f} % of the seconds and {sum(better)} of {len(better)} "
          f"parts of ten minutes; its RMS error is {rms[1] / max(rms[0], 1e-9):.2f} of {one}'s")


def main():
    p = argparse.ArgumentParser()
    p.add_argument("dirs", nargs="+")
    p.add_argument("--settle", type=float, default=60)
    a = p.parse_args()
    short = []
    for d in a.dirs:
        net = Judge(d + "/judge-net.log", r"master offset\s+(-?\d+)")
        card = Judge(d + "/judge-sys.log", r"\boffset_ns=(-?\d+)")
        with open(d + "/bytes.txt") as f:
            marks = [(float(t), *map(int, b.split(":"))) for b, t in (x.split() for x in f)]
        start, end = marks[0][0] + a.settle, marks[-1][0] + 10
        took = marks[-1][0] - marks[0][0]
        rx, tx = ((marks[-1][i] - marks[0][i]) * 8e-6 / took if took else 0 for i in (1, 2))
        print(f"{d}: {end - start:.0f} s judged; the link carried {rx:.0f} Mbit/s in, {tx:.0f} out\n")
        cpu = {}
        try:
            with open(d + "/cpu.txt") as f:
                for line in f:
                    who, ticks, hz = line.split()
                    cpu[who] = 1e3 * int(ticks) / int(hz) / (end - start + a.settle)
        except OSError:
            pass
        print("| build | median | p99 | max | rms | mean | rms about its mean "
              "| within what it states | CPU ms/s | readings |")
        print("|---|---|---|---|---|---|---|---|---|---|")
        arms = [w for w in "abc" if os.path.exists(f"{d}/{w}.log")]
        errors, steered = {}, {}
        for who in arms:
            got, held, stated = {}, 0, 0
            steered[who] = {}
            said = lines(f"{d}/{who}.log",
                         r"follower=locked offset_ns=(-?\d+) system_offset_ns=(-?\d+)(?:.*?time_error_ns=(\d+))?")
            for t, copy, off, bound in said:
                j, c = net.at(t), card.at(t)
                if not start <= t < end or j is None or c is None:
                    continue
                e = whole(j + c - off)
                got[int(t)] = e
                # The servo's own copy of this clock, steered; this one is not.
                steered[who][int(t)] = whole(copy) + e
                if bound is not None:
                    stated += 1
                    held += abs(e) <= bound
            errors[who] = got
            if len(got) < 0.9 * (end - start):
                short.append(f"{d} {who}: {len(got)} readings")
            if not got:
                continue
            print(f"| {who} | " + " | ".join(f"{x / 1e3:.2f} µs" for x in figures(got.values())) +
                  f" | {f'{100 * held / stated:.1f} %' if stated else '-'} | "
                  f"{f'{cpu[who]:.1f}' if who in cpu else '-'} | {len(got)} |")
        print("\nWhat each would have made of this clock, had it steered it:\n")
        print("| build | median | p99 | max | rms | mean | rms about its mean |")
        print("|---|---|---|---|---|---|---|")
        for who in arms:
            if steered[who]:
                print(f"| {who} | " + " | ".join(
                    f"{x / 1e3:.2f} µs" for x in figures(steered[who].values())) + " |")
        print()
        for what, all_of in (("followed", errors), ("steered", steered)):
            for one, other in [("a", "b"), ("a", "c"), ("b", "c")]:
                if one in arms and other in arms:
                    compare(what, one, all_of[one], other, all_of[other])
        print()
    if short:
        sys.exit("TOO FEW READINGS: " + "; ".join(short))


if __name__ == "__main__":
    main()
