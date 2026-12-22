#!/usr/bin/env python3
# SPDX-License-Identifier: AGPL-3.0-or-later
# Copyright (C) 2026 Chase Fiore
"""The report of scripts/ptp-episode-test.sh: for each thing done, by how
much the reading's bracket narrowed during it, and by how much the free
clock's rate moved after it (the largest change of a 3 s mean within 20 s,
against the 30 s before). Then narrow brackets at other times.

    python3 -I scripts/ptp-episode-report.py DIR
"""

import re
import statistics as st
import sys

LINE = re.compile(r"^t=([0-9.]+) offset_ns=(-?\d+) .*? raw=(\S+)$")
# An event is left out when the 30 s before it drift by more, ppb.
UNSTEADY = 30


def main(d):
    start = float(open(f"{d}/start-uptime.txt").read().split()[0])
    events = [(float(t) - start, what) for t, what in (x.split() for x in open(f"{d}/events.txt"))]
    reads = []
    for line in open(f"{d}/offset.txt"):
        m = LINE.match(line.strip())
        if m:
            b = [(float(o), int(w)) for o, w in (x.split(":") for x in m.group(3).split(","))]
            w = min(x[1] for x in b)
            reads.append((float(m.group(1)), st.fmean(o for o, q in b if q <= w + w // 16 + 1), w))
    second = {}
    for t, o, _ in reads:
        second.setdefault(int(t), []).append(o)
    at = {s: st.fmean(v) for s, v in second.items() if len(v) >= 3}
    rate = {s: at[s + 1] - at[s] for s in at if s + 1 in at}

    def mean_rate(a, b):
        v = [rate[s] for s in range(a, b) if s in rate]
        return st.fmean(v) if v else None

    rows = {}
    unsteady = []
    for t, what in events:
        s = int(t)
        before = [w for x, _, w in reads if t - 30 <= x < t - 1]
        during = [w for x, _, w in reads if t + 1 <= x < t + 5]
        base = mean_rate(s - 32, s - 2)
        after = [mean_rate(k, k + 3) for k in range(s, s + 20)]
        if not before or not during or base is None or None in after:
            continue
        # The kernel may still be working off the last correction of the
        # time daemon that was stopped: then the rate moves by itself.
        drift = mean_rate(s - 17, s - 2) - mean_rate(s - 32, s - 17)
        if abs(drift) > UNSTEADY:
            unsteady.append(f"{what} at {t:.0f} s ({drift:+.0f} ppb in 15 s)")
            continue
        move = max((r - base for r in after), key=abs)
        rows.setdefault(what, []).append((st.median(during) - st.median(before), move))
    print("| done for 5 s | times | bracket, ns, each | rate, ppb, each | rate, median |")
    print("|---|---:|---|---|---:|")
    for what, v in rows.items():
        print(f"| {what} | {len(v)} | {' '.join(f'{x[0]:+.0f}' for x in v)} | "
              f"{' '.join(f'{x[1]:+.0f}' for x in v)} | {st.median(x[1] for x in v):+.0f} |")
    if unsteady:
        print(f"\nleft out, the rate not steady before it: {', '.join(unsteady)}")
    usual = st.median(r[2] for r in reads)
    odd = sorted({int(t) for t, _, w in reads
                  if w <= usual - 40 and not any(e - 1 <= t <= e + 7 for e, _ in events)})
    print(f"\nnarrow brackets outside the five seconds, at t = {odd or 'none'}")


if __name__ == "__main__":
    if len(sys.argv) != 2:
        sys.exit(__doc__)
    main(sys.argv[1])
