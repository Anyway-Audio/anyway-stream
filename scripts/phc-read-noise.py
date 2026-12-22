#!/usr/bin/env python3
# SPDX-License-Identifier: AGPL-3.0-or-later
# Copyright (C) 2026 Chase Fiore
"""How noisy is one reading of a PHC against the system clock, and does
averaging a reading's brackets help?

Input: the output of

    anyway phc offset --phc PHC --samples 24 --brackets --interval 0.0625 --count 9600

taken while nothing steers the system clock (or while something does: the
split-half figures do not care). Each line carries every bracket of one
reading as raw=OFFSET:WINDOW,...

It prints, for each estimator (the narrowest bracket, as phc2sys; the
mean of the brackets within a sixteenth of the narrowest's width, as
`--estimator mean`; their median), the noise of one reading made from
half of the brackets, from the even and the odd brackets of the same
reading: the two halves see the same instant, so half the variance of
their difference is one half's noise. The mean over all brackets has
about 1/sqrt(2) of that if the brackets' errors are independent; the
narrowest has about the same as a half's.

It also prints the TDEV of the series of full readings at 1, 2, 4, ...
reading intervals: falling as 1/sqrt(tau) is white reading noise (what a
faster read rate averages away); flat or rising is the clocks' own
wander. The servo bench model (`anyway-servo bench`) assumes white noise
of 18 ns per reading at any rate: this checks it.

    python3 scripts/phc-read-noise.py offset-brackets.txt
"""

import math
import re
import statistics
import sys

RAW = re.compile(r"raw=(\S+)")
T = re.compile(r"^t=([0-9.]+)")


def brackets(line):
    m = RAW.search(line)
    if not m:
        return None
    out = []
    for item in m.group(1).split(","):
        off, win = item.split(":")
        out.append((float(off), int(win)))
    return out


def narrowest(b):
    return min(b, key=lambda x: x[1])[0] if b else None


def mean_of_narrow(b):
    if not b:
        return None
    w = min(x[1] for x in b)
    limit = w + w // 16 + 1
    kept = [o for o, win in b if win <= limit]
    return sum(kept) / len(kept)


def median_of(b):
    return statistics.median(o for o, _ in b) if b else None


ESTIMATORS = [("narrowest", narrowest), ("mean", mean_of_narrow), ("median", median_of)]


def tdev(x, n):
    """TDEV at n samples (modified Allan variance form); None if too short."""
    if len(x) < 3 * n + 1:
        return None
    s = 0.0
    c = 0
    # Running sums of the second difference over windows of n.
    for j in range(len(x) - 3 * n + 1):
        v = 0.0
        for i in range(j, j + n):
            v += x[i + 2 * n] - 2 * x[i + n] + x[i]
        v /= n
        s += v * v
        c += 1
    return math.sqrt(s / (6 * c))


def main(path):
    rows = []
    times = []
    for line in open(path, encoding="utf-8"):
        b = brackets(line)
        if b:
            rows.append(b)
            m = T.match(line)
            times.append(float(m.group(1)) if m else None)
    if not rows:
        sys.exit("no raw= lines: record with anyway phc offset --brackets")
    n = len(rows[0])
    widths = sorted(w for b in rows for _, w in b)
    print(f"{len(rows)} readings of {n} brackets; bracket width median {widths[len(widths) // 2]} ns, "
          f"p99 {widths[int(len(widths) * 0.99)]} ns, max {widths[-1]} ns")
    if n < 4:
        sys.exit("need --samples 4 or more for the split-half figures")
    print()
    print("| estimator | one half's noise, ns | a full reading's, if independent, ns |")
    print("|---|---:|---:|")
    for name, est in ESTIMATORS:
        d = []
        for b in rows:
            a, c = est(b[0::2]), est(b[1::2])
            if a is not None and c is not None:
                d.append(a - c)
        sd = math.sqrt(statistics.pvariance(d) / 2)
        # The narrowest of more brackets is no better than of fewer when
        # the widths do not tell good brackets from bad ones.
        full = sd if name == "narrowest" else sd / math.sqrt(2)
        print(f"| {name} | {sd:.2f} | {full:.2f} |")
    dt = None
    if len(times) > 2 and times[0] is not None:
        dt = (times[-1] - times[0]) / (len(times) - 1)
    print()
    print(f"TDEV of full readings (interval {dt:.4f} s):" if dt else "TDEV of full readings:")
    print("| estimator | " + " | ".join(f"tau {k}" for k in (1, 2, 4, 8, 16, 32, 64)) + " |")
    print("|---|" + "---:|" * 7)
    for name, est in ESTIMATORS:
        x = [est(b) for b in rows]
        cells = []
        for k in (1, 2, 4, 8, 16, 32, 64):
            v = tdev(x, k)
            cells.append("-" if v is None else f"{v:.2f}")
        print(f"| {name} | " + " | ".join(cells) + " |")
    print()
    print("White reading noise: TDEV at tau k is about the noise / sqrt(k) over the first taus.")


if __name__ == "__main__":
    if len(sys.argv) != 2:
        sys.exit(__doc__)
    main(sys.argv[1])
