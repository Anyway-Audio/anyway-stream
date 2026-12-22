#!/usr/bin/env python3
# SPDX-License-Identifier: AGPL-3.0-or-later
# Copyright (C) 2026 Chase Fiore
"""The report of scripts/ptp-perf-compare.sh: for each configuration, the
judged |offset| of the system clock from the card's clock after the
settling window, pooled over its runs (median, p99, p99.9, max, RMS), the
p99 of each run, and the settling time of each run (from the start until
|offset| stays under 1 us, and under 100 ns, for 60 s).

The judge's own reading noise is in every figure. It is estimated from
the judge's brackets (half the variance of the difference between the
narrowest of the even and of the odd brackets of each reading), and the
RMS less that noise (in quadrature) is printed as an estimate of the
true RMS. The same table is printed again with the judge's offsets made
from the mean of its brackets (less judge noise, if its brackets'
errors are independent: see scripts/phc-read-noise.py).

    python3 -I scripts/ptp-perf-report.py DIR [--settle S]
"""

import math
import os
import re
import statistics
import sys

NAMES = {
    "l1": "phc2sys -R 1",
    "l8": "phc2sys -R 8",
    "a1": "anyway 1 Hz",
    "a8": "anyway 8 Hz",
    "a8m": "anyway 8 Hz, mean of 24",
    "k1": "anyway kalman 1 Hz",
    "p1": "anyway pi 1 Hz",
}
LINE = re.compile(r"^t=([0-9.]+) offset_ns=(-?\d+).*?(?: raw=(\S+))?$")


def read_judge(path):
    """(t, narrowest offset, mean offset, half-difference) per reading."""
    out = []
    for line in open(path, encoding="utf-8"):
        m = LINE.match(line.strip())
        if not m:
            continue
        t, off, raw = float(m.group(1)), int(m.group(2)), m.group(3)
        mean = diff = None
        if raw:
            b = [(float(o), int(w)) for o, w in (x.split(":") for x in raw.split(","))]
            w = min(x[1] for x in b)
            kept = [o for o, win in b if win <= w + w // 16 + 1]
            mean = sum(kept) / len(kept)
            if len(b) >= 4:
                ev = min(b[0::2], key=lambda x: x[1])[0]
                od = min(b[1::2], key=lambda x: x[1])[0]
                diff = ev - od
        out.append((t, off, mean, diff))
    return out


def pct(sorted_abs, p):
    if not sorted_abs:
        return float("nan")
    i = min(len(sorted_abs), max(1, math.ceil(len(sorted_abs) * p)))
    return sorted_abs[i - 1]


def settle(series, threshold, hold_s=60.0):
    """First t from which |x| < threshold for hold_s (or to the end)."""
    start = None
    for t, x in series:
        if abs(x) < threshold:
            if start is None:
                start = t
            if t - start >= hold_s:
                return start
        else:
            start = None
    return start


def table(title, runs, settle_s, which):
    print(title)
    print("| config | runs | n | median ns | p99 ns | p99.9 ns | max ns | RMS ns | RMS less judge noise ns | p99 per run ns | settle 1 us s (worst) | settle 100 ns s (worst) |")
    print("|---|---:|---:|---:|---:|---:|---:|---:|---:|---|---:|---:|")
    noise2 = []
    for rs in runs.values():
        for r in rs:
            noise2 += [d * d / 2 for (_, _, _, d) in r if d is not None]
    judge_var = statistics.fmean(noise2) if noise2 else 0.0
    if which == "mean":
        # The mean of all brackets has about half the variance of one half's
        # narrowest if the brackets are independent; not subtracted then.
        judge_var = None
    for cfg in sorted(runs, key=lambda c: list(NAMES).index(c) if c in NAMES else 99):
        pooled = []
        per_run = []
        s1, s100 = [], []
        for r in runs[cfg]:
            series = [(t, (o if which == "narrowest" else m)) for (t, o, m, _) in r]
            series = [(t, x) for t, x in series if x is not None]
            after = [x for t, x in series if t >= settle_s]
            pooled += after
            a = sorted(abs(x) for x in after)
            per_run.append(pct(a, 0.99))
            s1.append(settle(series, 1000.0))
            s100.append(settle(series, 100.0))
        a = sorted(abs(x) for x in pooled)
        if not a:
            continue
        rms = math.sqrt(statistics.fmean(x * x for x in pooled))
        true = "-" if judge_var is None else f"{math.sqrt(max(0.0, rms * rms - judge_var)):.1f}"
        worst = lambda v: "never" if any(x is None for x in v) else f"{max(v):.0f}"
        print(f"| {NAMES.get(cfg, cfg)} | {len(runs[cfg])} | {len(a)} | {pct(a, 0.5):.1f} | {pct(a, 0.99):.1f} | "
              f"{pct(a, 0.999):.1f} | {a[-1]:.1f} | {rms:.1f} | {true} | "
              f"{' / '.join(f'{p:.0f}' for p in per_run)} | {worst(s1)} | {worst(s100)} |")
    if judge_var is not None:
        print(f"\njudge noise (narrowest of 12 brackets, split-half): {math.sqrt(judge_var):.1f} ns")
    print()


def main(argv):
    if not argv:
        sys.exit(__doc__)
    d = argv[0]
    settle_s = 120.0
    if "--settle" in argv:
        settle_s = float(argv[argv.index("--settle") + 1])
    runs = {}
    for name in sorted(os.listdir(d)):
        m = re.match(r"r(\d+)-(\w+)\.judge\.txt$", name)
        if m:
            runs.setdefault(m.group(2), []).append(read_judge(os.path.join(d, name)))
    if not runs:
        sys.exit(f"{d}: no rN-CONFIG.judge.txt files")
    about = os.path.join(d, "about.txt")
    if os.path.exists(about):
        print(open(about, encoding="utf-8").read())
    print(f"|offset| after {settle_s:.0f} s, judged once a second by anyway phc offset --samples 24.\n")
    table("Judged by the narrowest bracket (as the runs of 2026-12-21):", runs, settle_s, "narrowest")
    table("Judged by the mean of the brackets:", runs, settle_s, "mean")


if __name__ == "__main__":
    main(sys.argv[1:])
