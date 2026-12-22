#!/usr/bin/env python3
# SPDX-License-Identifier: AGPL-3.0-or-later
# Copyright (C) 2026 Chase Fiore
"""Reports a run of pi.sh by the rules of docs/ptp-comparison-protocol.md.

    pi-report.py DIR [--rounds N] [--configs LIST] [--settle 180]

The system clock's error is the sum of two judges: this card's clock less
the leader's (ptp4l, steering nothing, on the judge's domain) and this
system clock less this card's (`anyway phc offset`). Ends with status 1 if a
run is missing or was judged for less than 90 % of its time.
"""
import argparse
import bisect
import math
import os
import re
import statistics
import sys

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
from report import quantile, table, tdev, verdict, sec  # noqa: E402

FLOOR_NS = 5.0


def lines(path, pattern):
    out = []
    with open(path, errors="replace") as f:
        for line in f:
            m = re.match(r"(\d+\.\d+) .*?" + pattern, line)
            if m:
                out.append((float(m[1]), int(m[2])))
    return out


def load(directory):
    marks = {}
    with open(directory + "/marks.txt") as f:
        for line in f:
            k, v = line.split()
            marks[k] = float(v)
    net = lines(directory + "/judge-net.log", r"master offset\s+(-?\d+)")
    local = lines(directory + "/judge-sys.log", r"\boffset_ns=(-?\d+)")
    ts = [t for t, _ in net]
    total = []
    for t, v in local:
        i = bisect.bisect(ts, t)
        if 0 < i < len(ts) and ts[i] - ts[i - 1] < 1:
            (a, x), (b, y) = net[i - 1], net[i]
            total.append((t, v + x + (y - x) * (t - a) / (b - a)))
    return marks, total


def main():
    p = argparse.ArgumentParser()
    p.add_argument("dir")
    p.add_argument("--rounds", type=int, default=3)
    p.add_argument("--configs", default="ah,lh,sh,fh,as,ls,ss,pd,pp")
    p.add_argument("--settle", type=float, default=180)
    a = p.parse_args()
    missing, figures, rows = [], {}, []
    for c in a.configs.split(","):
        for r in range(1, a.rounds + 1):
            d = f"{a.dir}/r{r}-{c}"
            try:
                marks, x = load(d)
                end = marks.get("holdover", marks["end"])
                part = [v for t, v in x if marks["start"] + a.settle <= t < end]
                want = (end - marks["start"] - a.settle) * 8 * 0.9
                if len(part) < want:
                    raise ValueError(f"judged {len(part)} times, {want:.0f} wanted")
            except (OSError, KeyError, ValueError) as e:
                missing.append(f"r{r}-{c} ({e})")
                continue
            q = sorted(abs(v) for v in part)
            each = part[::8]
            since, lock = None, math.inf
            for t, v in x:
                if marks["start"] <= t < end:
                    since = (since or t) if abs(v) < 1000 else None
                    if since and t - since >= 60:
                        lock = since - marks["start"]
                        break
            hold = [abs(v) for t, v in x if "holdover" in marks and t >= marks["holdover"]]
            f = {"median": quantile(q, .5), "p99": quantile(q, .99), "p99.9": quantile(q, .999),
                 "max": q[-1], "rms": math.sqrt(sum(v * v for v in part) / len(part)),
                 "tdev1": tdev(each, 1), "tdev8": tdev(each, 8), "tdev64": tdev(each, 64),
                 "lock 1 µs": lock, "holdover": max(hold) if hold else math.nan}
            for k, v in f.items():
                figures.setdefault(c, {}).setdefault(k, []).append(v)
            rows.append([c, r] + [sec(v) if k.startswith("lock") else f"{v:.0f}"
                                  for k, v in f.items()] + [f"{statistics.mean(part):.0f}"])
    if rows:
        head = list(next(iter(figures.values())))
        print("Every run, ns:\n")
        table(["config", "round"] + head + ["signed mean"], rows)
        for ours, others in (("ah", ("lh", "sh", "fh")), ("as", ("ls", "ss", "pd", "pp"))):
            if ours in figures:
                print(f"{ours} against each (median ratio; floor {FLOOR_NS:.0f} ns):\n")
                table(["against"] + head, [[o] + [
                    "{} {:.2f}".format(*verdict(figures[ours][k], figures[o][k],
                                                1 if k.startswith("lock") else FLOOR_NS))
                    for k in head] for o in others if o in figures])
    if missing:
        sys.exit("MISSING: " + "; ".join(missing))


if __name__ == "__main__":
    main()
