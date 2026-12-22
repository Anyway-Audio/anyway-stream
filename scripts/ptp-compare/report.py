#!/usr/bin/env python3
# SPDX-License-Identifier: AGPL-3.0-or-later
# Copyright (C) 2026 Chase Fiore
"""Reports a campaign of run.py, as Markdown, by the rules of
docs/ptp-comparison-protocol.md.

    report.py DIR [--ours NAME] [--no-runs]

Ends with status 1, naming them, if a run of the plan is missing.
"""
import argparse
import bisect
import csv
import json
import math
import os
import re
import statistics
import struct
import sys

INF = float("inf")
FLOOR_NS, FLOOR_S = 100.0, 1.0
STEADY = ["quiet-1", "quiet-8", "pdv-8", "loss-8", "asym-8", "load-8"]
ACCURACY = ["median", "p99", "p99.9", "max", "rms", "tdev1", "tdev8", "tdev64"]


def quantile(ordered, p):
    return ordered[min(len(ordered) - 1, int(p * len(ordered)))] if ordered else INF


def tdev(x, n):
    """Of phase samples a second apart, at n seconds."""
    m = len(x) - 3 * n + 1
    if m < 1:
        return INF
    c = [0.0]
    for v in x:
        c.append(c[-1] + v)

    def mean(i):
        return (c[i + n] - c[i]) / n
    s = [mean(i + 2 * n) - 2 * mean(i + n) + mean(i) for i in range(m)]
    return math.sqrt(sum(v * v for v in s) / len(s) / 6)


class Run:
    def __init__(self, directory):
        self.dir = directory
        with open(os.path.join(directory, "cell.json")) as f:
            self.spec = json.load(f)
        with open(os.path.join(directory, "done.json")) as f:
            self.done = json.load(f)
        self.names = self.done["names"]
        width = 2 * len(self.names) - 1
        self.t, self.rows = [], []
        with open(os.path.join(directory, "judge.csv")) as f:
            for r in csv.reader(f):
                if len(r) == width:
                    self.t.append(float(r[0]) - self.done["origin"])
                    self.rows.append([int(v) for v in r[1::2]])
        for n, i in self.done["info"].items():
            if int(i["unsupported"]):
                sys.exit(f"{directory}: {n} used a clock call that is not simulated")

    def error(self, name, against=None, settled=None, expect=0):
        """The error of `name`'s clock, ns, against the first node's (or
        `against`'s), less its whole seconds at the end of settling."""
        i = self.names.index(name) - 1
        x = [r[i] for r in self.rows]
        settled = settled or self.spec["settle"] or self.spec["seconds"]
        near = [v for t, v in zip(self.t, x) if settled - 10 <= t < settled] or x[-100:]
        whole = round(statistics.median(near) / 1e9) * 10**9
        if against and against != self.names[0]:
            j = self.names.index(against) - 1
            return [r[i] - r[j] - whole for r in self.rows]
        return [v - whole - expect for v in x]

    def between(self, x, start, end):
        return [v for t, v in zip(self.t, x) if start <= t < end]

    def reached(self, x, start, end, bound, hold=60):
        """Seconds from `start` until |x| is under `bound` for `hold`."""
        since = None
        for t, v in zip(self.t, x):
            if t < start:
                continue
            if t >= end:
                break
            if abs(v) < bound:
                since = t if since is None else since
                if t - since >= hold:
                    return since - start
            else:
                since = None
        return INF

    def said(self, name, error, start):
        """The share of its status lines from `start` on in which the true
        error is within what the program states: its own offset, and how far
        off its follower says its time may be. None if it states neither."""
        good = n = 0
        try:
            f = open(f"{self.dir}/{name}/out.log", errors="replace")
        except OSError:
            return None
        begun = self.spec["nodes"][self.names.index(name)].get("start", 0)
        with f:
            for line in f:
                kv = dict(w.split("=", 1) for w in line.split() if "=" in w)
                if not {"t", "time_error_ns", "offset_ns"} <= set(kv) or "-" in (
                        kv["time_error_ns"], kv["offset_ns"]):
                    continue
                t = float(kv["t"]) + begun
                i = bisect.bisect(self.t, t)
                if t < start or i >= len(self.t):
                    continue
                n += 1
                stated = abs(float(kv["offset_ns"])) + float(kv["time_error_ns"])
                good += abs(error[i]) <= stated
        return good / n if n else None

    def crashed(self, name):
        return self.done["exits"].get(name)

    def cost(self, name):
        u = self.done["usage"].get(name)
        return (u["cpu_s"] / u["alive_s"] * 1000, u["rss_kib"] / 1024) if u else (INF, INF)


def accuracy(run, name, start, end, expect=0):
    x = run.between(run.error(name, expect=expect), start, end)
    a = sorted(abs(v) for v in x)
    s = x[::max(1, round(1000 / run.spec.get("judge_ms", 100)))]
    return {"median": quantile(a, .5), "p99": quantile(a, .99), "p99.9": quantile(a, .999),
            "max": a[-1], "rms": math.sqrt(sum(v * v for v in x) / len(x)),
            "mean": sum(x) / len(x), "tdev1": tdev(s, 1), "tdev8": tdev(s, 8),
            "tdev64": tdev(s, 64)}


def verdict(ours, theirs, floor):
    """win, loss or tie, and the median ratio, from the rounds' figures."""
    pairs = [(a, b) for a, b in zip(ours, theirs)]
    ratios = []
    for a, b in pairs:
        if a == b:
            ratios.append(1.0)
        elif math.isinf(b):
            ratios.append(0.0)
        elif math.isinf(a) or b == 0:
            ratios.append(INF)
        else:
            ratios.append(a / b)
    r = statistics.median(ratios)
    need = len(pairs) - 1 if len(pairs) >= 5 else len(pairs)
    a, b = statistics.median(ours), statistics.median(theirs)
    far = a != b and (math.isinf(a) or math.isinf(b) or abs(a - b) > floor)
    if far and r <= 0.9 and sum(x < y for x, y in pairs) >= need:
        return "win", r
    if far and r >= 1 / 0.9 and sum(x > y for x, y in pairs) >= need:
        return "LOSS", r
    return "tie", r


def ns(v):
    if math.isinf(v):
        return "never"
    v = float(v)
    return f"{v / 1e6:.2f} ms" if abs(v) >= 1e6 else f"{v / 1000:.2f} µs"


def sec(v):
    return "never" if math.isinf(v) else f"{v:.1f} s"


def table(head, rows):
    print("| " + " | ".join(head) + " |")
    print("|" + "---|" * len(head))
    for r in rows:
        print("| " + " | ".join(str(c) for c in r) + " |")
    print()


def verdicts(title, ours, figures, floors):
    """figures: {program: {measure: [a figure a round]}}."""
    others = [p for p in figures if p != ours]
    measures = list(figures[ours])
    print(f"**{title}: {ours} against each** (median ratio of ours to theirs)\n")
    rows, out = [], {}
    for p in others:
        row = [p]
        for m in measures:
            v, r = verdict(figures[ours][m], figures[p][m], floors(m))
            out[p, m] = v
            row.append(f"{v} {'>100' if r > 100 else format(r, '.2f')}")
        rows.append(row)
    table(["against"] + measures, rows)
    return out


def pcap(path):
    """(arrival ns, UDP payload) of each packet of a nanosecond pcap."""
    with open(path, "rb") as f:
        d = f.read()
    if len(d) < 24 or struct.unpack("<I", d[:4])[0] != 0xA1B23C4D:
        return
    o = 24
    while o + 16 <= len(d):
        s, n, cap, _ = struct.unpack("<IIII", d[o:o + 16])
        p = d[o + 16:o + 16 + cap]
        o += 16 + cap
        if len(p) > 42 and p[12:14] == b"\x08\x00" and p[23] == 17:
            ihl = (p[14] & 15) * 4
            yield s * 10**9 + n, p[14 + ihl + 8:], p[26:30]


def leader_wire(run, rate):
    """Sync intervals and the scatter of origin time less arrival time."""
    sync, points = {}, []
    arrivals = []
    first = None
    for at, m, _ in pcap(run.dir + "/ptp4l.pcap"):
        first = first or at
        if at - first < run.spec["settle"] * 1e9 or len(m) < 44:
            continue
        kind, seq = m[0] & 15, struct.unpack(">H", m[30:32])[0]
        origin = (struct.unpack(">HI", m[34:40]), struct.unpack(">I", m[40:44])[0])
        ns_ = ((origin[0][0] << 32) + origin[0][1]) * 10**9 + origin[1]
        if kind == 0:
            arrivals.append(at)
            if not m[6] & 2:
                points.append((at, ns_ - at))
            else:
                sync[seq] = at
        elif kind == 8 and seq in sync:
            t = sync.pop(seq)
            points.append((t, ns_ - t))
    if len(points) < 100:
        return None
    gaps = [b - a for a, b in zip(arrivals, arrivals[1:])]
    nominal = 1e9 * 2.0**rate
    late = sorted(abs(g - nominal) for g in gaps)
    left = []
    for i in range(0, len(points) - 200, 240):
        w = points[i:i + 240]
        n = len(w)
        t0, y0 = w[0]
        t = [(a - t0) * 1e-9 for a, _ in w]
        y = [float(b - y0) for _, b in w]
        mt, my = sum(t) / n, sum(y) / n
        k = sum((a - mt) * (b - my) for a, b in zip(t, y)) / sum((a - mt)**2 for a in t)
        left += [abs(b - my - k * (a - mt)) for a, b in zip(t, y)]
    left.sort()
    return dict(mean_ms=sum(gaps) / len(gaps) / 1e6, gap50=quantile(late, .5),
                gap99=quantile(late, .99), stamp50=quantile(left, .5), stamp99=quantile(left, .99))


def steady_section(runs, scenarios, ours, wire=False):
    results = {}
    for s in scenarios:
        rs = runs.get(s)
        if not rs:
            continue
        spec = rs[0].spec
        expect = 100_000 if s == "asym-8" else 0
        print(f"### {s}\n")
        load = sorted(v for r in rs for v in r.done["load"])
        print(f"{len(rs)} rounds of {spec['seconds'] - spec['settle']} s; leader {spec['leader']}; "
              f"this machine's load average {load[0]:.0f} to {load[-1]:.0f}.\n")
        fig, rows, cost = {}, [], []
        for p in sorted(spec["followers"], key=lambda n: (n != ours, n)):
            per = [accuracy(r, p, spec["settle"], spec["seconds"], expect) for r in rs]
            fig[p] = {m: [q[m] for q in per] for m in ACCURACY}
            if not wire:
                for label, b in (("lock 100 µs", 1e5), ("lock 20 µs", 2e4)):
                    fig[p][label] = [r.reached(r.error(p, expect=expect), 0, spec["seconds"], b)
                                     for r in rs]
            med = {m: statistics.median(v) for m, v in fig[p].items()}
            rows.append([p] + [sec(v) if m.startswith("lock") else ns(v) for m, v in med.items()]
                        + [ns(statistics.median(q["mean"] for q in per)),
                           sum(1 for r in rs if r.crashed(p)) or "-"])
            cost.append([p] + [f"{statistics.median(v):.2f}" for v in
                               zip(*(r.cost(p) for r in rs))])
        table(["follower"] + list(fig[ours]) + ["signed mean", "crashed"], rows)
        results[s] = verdicts(s, ours, fig, lambda m: FLOOR_S if m.startswith("lock")
                              else FLOOR_NS)
        if "ptp4l-twin" in fig:
            v = [f"{m} {verdict(fig['ptp4l'][m], fig['ptp4l-twin'][m], FLOOR_NS)[1]:.2f}"
                 + ("" if verdict(fig['ptp4l'][m], fig['ptp4l-twin'][m], FLOOR_NS)[0] == "tie"
                    else " **called different**") for m in ACCURACY]
            print(f"The twins (ptp4l against itself): {', '.join(v)}.\n")
        if s in ("quiet-1", "quiet-8"):
            print("CPU and memory:\n")
            table(["follower", "CPU ms a second", "resident MiB"], cost)
    return results


def events_section(rs, ours):
    m = rs[0].spec["marks"]
    end = rs[0].spec["seconds"]
    print("### events\n")
    print(f"{len(rs)} rounds. The leader's time steps 3 s; the followers' links are down 30 s; a "
          "better leader comes, 200 µs off, and dies; the first leader dies (holdover).\n")
    fig, rows = {}, []
    for p in sorted(rs[0].spec["followers"], key=lambda n: (n != ours, n)):
        f = {k: [] for k in ("step", "link: worst", "link: back", "to better", "back to first",
                             "holdover 60 s", "holdover 300 s")}
        for r in rs:
            e = r.error(p, settled=m["step"])
            b = r.error(p, against="lead2", settled=m["step"])
            f["step"].append(r.reached(e, m["step"], m["link_down"], 1e5))
            f["link: worst"].append(max(map(abs, r.between(e, m["link_down"], m["link_up"]))))
            f["link: back"].append(r.reached(e, m["link_up"], m["better"], 2e4))
            f["to better"].append(r.reached(b, m["better"], m["worse"], 1e5))
            f["back to first"].append(r.reached(e, m["worse"], m["gone"], 1e5))
            f["holdover 60 s"].append(max(map(abs, r.between(e, m["gone"], m["gone"] + 60))))
            f["holdover 300 s"].append(max(map(abs, r.between(e, m["gone"], end))))
        fig[p] = f
        rows.append([p] + [(ns if "worst" in k or "hold" in k else sec)(statistics.median(v))
                           for k, v in f.items()]
                    + [sum(1 for r in rs if r.crashed(p)) or "-"])
    table(["follower"] + list(fig[ours]) + ["crashed"], rows)
    return verdicts("events", ours, fig, lambda k: FLOOR_NS if "worst" in k or "hold" in k
                    else FLOOR_S)


def slewed_section(rs, ours):
    m = rs[0].spec["marks"]
    print("### slewed\n")
    print(f"{len(rs)} rounds. The leader's clock is slewed while it leads, as an NTP client does "
          "it: -179 ppm at once, dying away over 256 s; later +10 ppm. The largest error and "
          "the time over 10 µs, of 240 s and 120 s.\n")
    fig, rows = {}, []
    for p in sorted(rs[0].spec["followers"], key=lambda n: (n != ours, n)):
        f = {k: [] for k in ("179 ppm: worst", "179 ppm: over 10 µs", "10 ppm: worst",
                             "10 ppm: over 10 µs")}
        said = []
        for r in rs:
            e = r.error(p, settled=m["fast"])
            for k, at, end in (("179 ppm", m["fast"], m["fast"] + 240),
                               ("10 ppm", m["gentle"], m["gentle"] + 120)):
                x = [abs(v) for v in r.between(e, at, end)]
                f[k + ": worst"].append(max(x))
                f[k + ": over 10 µs"].append(sum(v > 10_000 for v in x) / 10)
            said.append(r.said(p, e, m["fast"]))
        fig[p] = f
        said = [s for s in said if s]
        rows.append([p] + [(ns if "worst" in k else sec)(statistics.median(v))
                           for k, v in f.items()]
                    + [f"{100 * statistics.median(said):.1f} %" if said else "-"])
    table(["follower"] + list(fig[ours]) + ["true error within what it states"], rows)
    return verdicts("slewed", ours, fig, lambda k: FLOOR_NS if "worst" in k else FLOOR_S)


def interop_section(runs):
    cells = {}
    for name, rs in runs.items():
        m = re.fullmatch(r"interop-(default|media)-(e2e|p2p)-(\w+)-(.+)", name)
        if m:
            r = rs[0]
            f = m[4]
            tail = r.between(r.error(f, settled=70), 60, 75)
            worst = max(map(abs, tail))
            state = "crashed" if r.crashed(f) else "leader crashed" if r.crashed("lead") else \
                "yes" if worst < 200_000 else f"no ({ns(worst)})"
            cells[m[1], m[2], m[3], f] = state
    if not cells:
        return
    print("## Interoperability\n\nWhether the follower (column) is within 200 µs of the leader "
          "(row) for the last 15 s of 75.\n")
    followers = sorted({k[3] for k in cells}, key=lambda n: (not n.startswith("anyway"), n))
    for rates, mech in sorted({k[:2] for k in cells}):
        print(f"**{rates} rates, {mech.upper()}**\n")
        leaders = sorted({k[2] for k in cells if k[:2] == (rates, mech)})
        table(["leader"] + followers, [[le] + [cells.get((rates, mech, le, f), "·")
                                              for f in followers] for le in leaders])


def election_section(runs):
    rows = []
    for name, rs in sorted(runs.items()):
        if not name.startswith("election-"):
            continue
        r = rs[0]
        x = r.spec["expect"]
        ips = {i: n for i, n in enumerate(r.names, 1)}
        start, sync, announce = None, [], []
        for at, m, src in pcap(r.dir + "/watch.pcap"):
            # tcpdump starts a second before the programs do.
            start = start or at
            n = ips.get(src[3])
            (sync if m[0] & 15 == 0 else announce if m[0] & 15 == 11 else []).append((at, n))
        # The capture is on the wall clock: the kill is the best's last Sync.
        last = max((at for at, n in sync if n == x["best"]), default=None)
        if last is None:
            rows.append([name[9:], "the better never led", ""])
            continue
        early = {n for at, n in announce if last - 20e9 < at < last}
        only = early == {x["best"]}
        nxt = min((at for at, n in sync if n == x["next"] and at > last), default=None)
        impl = {n["name"]: n["impl"] for n in r.spec["nodes"]}
        rows.append([f"{impl[x['best']]} over {impl[x['next']]}",
                     "yes" if only else f"NO: {', '.join(sorted(map(str, early)))} announce",
                     sec((nxt - last) / 1e9) if nxt else "never"])
    if rows:
        print("## Elections\n\nTwo clocks that may lead; the better is killed after 45 s. The last "
              "column: from the better's last Sync.\n")
        table(["better over other", "only the better announces", "the other's first Sync"],
              rows)


def hostile_section(rs, ours):
    print(f"### Hostile messages, {rs[0].spec['leader']} leading\n\nThe largest |error| during each phase and the 12 s after it; the "
          "median over the rounds. *dead*: the program ended.\n")
    phases = None
    out = {}
    for r in rs:
        marks = []
        with open(r.dir + "/evil.log") as f:
            for line in f:
                if line.startswith("begin"):
                    marks.append((line.split()[1], float(line.split()[2]) - r.done["origin"]))
        phases = [n for n, _ in marks]
        for p in r.spec["followers"]:
            e = r.error(p)
            x = r.crashed(p)
            for n, t in marks:
                out.setdefault((p, n), []).append(
                    INF if x and x["at"] < t + 27 else max(map(abs, r.between(e, t, t + 27))))
            out.setdefault((p, "before"), []).append(max(map(abs, r.between(e, 90, 120))))
    rows = []
    for p in sorted(rs[0].spec["followers"], key=lambda n: (n != ours, n)):
        rows.append([p] + ["dead" if math.isinf(v := statistics.median(out[p, n])) else ns(v)
                           for n in ["before"] + phases])
    table(["follower", "quiet, before"] + phases, rows)


def crowd_section(runs):
    rows = []
    for name, rs in sorted(runs.items()):
        if name.startswith("crowd-"):
            for r in rs:
                if not os.path.exists(r.dir + "/crowd.log"):
                    continue
                with open(r.dir + "/crowd.log") as f:
                    for line in f:
                        if line.startswith("followers="):
                            d = dict(kv.split("=") for kv in line.split())
                            rows.append((name[6:], int(d["followers"]), r.spec["round"],
                                         f"{100 * int(d['answered']) / max(1, int(d['sent'])):.1f} %",
                                         d["p50_us"], d["p99_us"]))
    if rows:
        print("## A crowd of followers\n")
        table(["leader", "followers", "round", "answered", "median µs", "p99 µs"], sorted(rows))


def main():
    p = argparse.ArgumentParser()
    p.add_argument("dir")
    p.add_argument("--ours", default="anyway")
    p.add_argument("--no-runs", action="store_true", help="leave out the table of every run")
    args = p.parse_args()
    with open(os.path.join(args.dir, "plan.json")) as f:
        plan = json.load(f)
    missing = [n for n in plan if not os.path.exists(os.path.join(args.dir, n, "done.json"))]
    runs = {}
    for n in plan:
        if n not in missing:
            r = Run(os.path.join(args.dir, n))
            runs.setdefault(r.spec["scenario"], []).append(r)
    if missing:
        print(f"**INCOMPLETE: {len(missing)} of {len(plan)} runs are missing:** "
              f"{', '.join(missing)}\n")
    results = {}
    if any(s in runs for s in STEADY):
        print("## Steady scenarios\n\nEach figure is the median over the rounds.\n")
        results = steady_section(runs, STEADY, args.ours)
    if "events" in runs:
        results["events"] = events_section(runs["events"], args.ours)
    if "slewed" in runs:
        results["slewed"] = slewed_section(runs["slewed"], args.ours)
    leads = [s for s in runs if s.startswith("lead-")]
    if leads:
        print("## Leaders\n\nHow well the followers track each leader.\n")
        rows = []
        for s in leads:
            for r in runs[s]:
                w = leader_wire(r, -3)
                if w:
                    rows.append([s[5:], r.spec["round"], f"{w['mean_ms']:.3f}", ns(w["gap50"]),
                                 ns(w["gap99"]), ns(w["stamp50"]), ns(w["stamp99"])])
                else:
                    rows.append([s[5:], r.spec["round"], "no Syncs at 8 a second"] + [""] * 4)
        table(["leader", "round", "mean Sync interval ms", "interval off, median", "p99",
               "origin less arrival: scatter, median", "p99"], rows)
        by = {s: {f: [accuracy(r, f, r.spec["settle"], r.spec["seconds"]) for r in runs[s]]
                  for f in runs[s][0].spec["followers"]} for s in leads}
        for m in ("median", "p99", "mean"):
            print(f"{m} of the error, follower across, leader down:\n")
            fs = sorted(by[leads[0]])
            table(["leader"] + fs, [[s[5:]] + [ns(statistics.median(q[m] for q in by[s][f]))
                                               for f in fs] for s in leads])
        fig = {s[5:]: {f"{f} {m}": [q[m] for q in by[s][f]] for f in ("ptp4l", "statime")
                       for m in ("median", "p99")} for s in leads}
        if "anyway" in fig:
            verdicts("as leader, by its followers", "anyway", fig, lambda m: FLOOR_NS)
    interop_section(runs)
    election_section(runs)
    for s in sorted(runs):
        if s.startswith("hostile"):
            hostile_section(runs[s], args.ours)
    crowd_section(runs)
    if results:
        print("## By the pass rule\n")
        rows = []
        for o in sorted({k[0] for r in results.values() for k in r}):
            core = {(s, m): v for s, r in results.items() for (p_, m), v in r.items() if p_ == o
                    and (m in ("median", "p99", "p99.9") or m.startswith("lock")
                         or s in ("events", "slewed"))}
            losses = [f"{s} {m}" for (s, m), v in core.items() if v == "LOSS"]
            steady = [s for s in results if s in STEADY]
            wins = sum(core.get((s, "median")) == core.get((s, "p99")) == "win" for s in steady)
            word = "falls short" if losses else "exceeds" if 2 * wins >= len(steady) else "meets"
            tally = [sum(v == w for v in core.values()) for w in ("win", "tie", "LOSS")]
            rows.append([o, f"**{word}**", *tally, ", ".join(losses) or "-"])
        table(["against", args.ours, "wins", "ties", "losses", "lost"], rows)
    if not args.no_runs:
        print("## Every steady run\n")
        rows = []
        for s in STEADY + leads:
            for r in runs.get(s, []):
                for f in sorted(r.spec["followers"]):
                    a = accuracy(r, f, r.spec["settle"], r.spec["seconds"],
                                 100_000 if s == "asym-8" else 0)
                    rows.append([s, r.spec["round"], f] + [ns(a[m]) for m in
                                                          ("median", "p99", "p99.9", "max", "mean")])
        table(["scenario", "round", "follower", "median", "p99", "p99.9", "max", "signed mean"],
              rows)
    if missing:
        print(f"{len(missing)} runs are missing: {', '.join(missing)}", file=sys.stderr)
        sys.exit(1)


if __name__ == "__main__":
    main()
