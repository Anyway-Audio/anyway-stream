#!/usr/bin/env python3
# SPDX-License-Identifier: AGPL-3.0-or-later
# Copyright (C) 2026 Chase Fiore
"""Runs the PTP comparison of docs/ptp-comparison-protocol.md, mode (a).

    run.py --tools DIR --anyway PATH --out DIR [--suite NAMES] [--rounds N]
           [--jobs N] [--anyway-extra NAME]... [--quick]

Every run is a cell: one scenario, one round, in namespaces of its own
(cell.py), as the ordinary user running this. Cells are taken round by
round, the order of the scenarios rotated by one each round and the order
the followers start in shuffled by the round's seed. A cell that is there
already (done.json) is kept, so a broken campaign can be taken up again.
The run ends with status 1, naming them, if any cell is missing. No clock
of this machine, no interface and no PTP port of it is touched.
"""
import argparse
import concurrent.futures
import json
import os
import random
import subprocess
import sys

HERE = os.path.dirname(os.path.abspath(__file__))
sys.path.insert(0, HERE)
import impls  # noqa: E402

DOMAIN = 110  # never 0
SETTLE, MEASURE = 120, 300


def clock(seed, ppm, offset_ns=0):
    # 1 ppb a root-second of random walk and 20 ppb of slow sine: a plain
    # crystal in a machine under steady load.
    return dict(seed=seed, ppm=ppm, wander_ppb=1.0, sine_ppb=20.0, offset_ns=offset_ns)


PDV = "delay 300us 100us distribution pareto"
STEADY = {
    # name: (rates, netem towards each follower, netem towards the leader, load)
    "quiet-1": ("default", None, None, False),
    "quiet-8": ("media", None, None, False),
    "pdv-8": ("media", PDV, PDV, False),
    "loss-8": ("media", "loss 10%", "loss 10%", False),
    "asym-8": ("media", "delay 100us", "delay 300us", False),
    "load-8": ("media", "rate 100mbit", "rate 100mbit", True),
}


def base(args, scenario, rnd, rates, leader, followers, **kw):
    """The usual cell: a leader and the followers on one switch. All the
    followers have the same oscillator and start as far from the leader."""
    rng = random.Random(f"{scenario}/{rnd}")
    seed = rng.randrange(1 << 32)
    ppm = rng.uniform(-30, 30)
    offset = rng.choice([-1, 1]) * rng.randrange(5_000_000, 20_000_000)
    followers = list(followers)
    rng.shuffle(followers)
    nodes = [dict(name="lead", impl=leader, role="leader", p1=100, start=0,
                  clock=clock(seed + 1, rng.uniform(-10, 10)))]
    nodes += [dict(name=f, impl=f, role="follower", start=0, clock=clock(seed, ppm, offset))
              for f in followers]
    return dict(scenario=scenario, round=rnd, leader=leader, followers=followers, nodes=nodes,
                profile=dict(rates=rates, domain=DOMAIN), seconds=SETTLE + MEASURE,
                settle=SETTLE, tools=dict(dir=args.tools, anyway=args.anyway), **kw)


def steady(args, rnd):
    for name, (rates, down, up, load) in STEADY.items():
        c = base(args, name, rnd, rates, "ptp4l", args.followers)
        for n in c["nodes"]:
            n["netem"] = up if n["name"] == "lead" else down
        if load:
            c["nodes"].append(dict(name="noise", clock=clock(9, 0)))
            c["events"] = [dict(at=0, do="helper", node="noise", log="noise.log", argv=[
                "/usr/bin/python3", "-I", "{here}/traffic.py", "bursts", "{ip}", "40"])]
        yield c


def leaders(args, rnd):
    for leader in impls.LEADERS:
        c = base(args, f"lead-{leader}", rnd, "media", leader, args.followers)
        c["capture"] = ["ptp4l"]
        yield c


def events(args, rnd):
    c = base(args, "events", rnd, "media", "ptp4l", args.followers)
    two = dict(name="lead2", impl="ptp4l", role="leader", p1=90, start=10**9,
               clock=clock(77 + rnd, -8, 200_000))
    c["nodes"].insert(1, two)
    f = c["followers"]
    c["marks"] = dict(step=180, link_down=300, link_up=330, better=450, worse=600, gone=750)
    c["events"] = ([dict(at=180, do="step", node="lead", ns=3_000_000_000)]
                   + [dict(at=300, do="link", node=n, to="down") for n in f]
                   + [dict(at=330, do="link", node=n, to="up") for n in f]
                   + [dict(at=450, do="start", node="lead2"),
                      dict(at=600, do="kill", node="lead2"),
                      dict(at=750, do="kill", node="lead")])
    c["seconds"] = 1050
    yield c


def slewed(args, rnd):
    """The leader's clock is slewed while it leads: by 45.8 ms, as timesyncd
    slewed a Raspberry Pi's on 2026-12-22 (-179 ppm at once, dying away over
    256 s), and later by 2.56 ms the other way (10 ppm)."""
    c = base(args, "slewed", rnd, "media", "ptp4l", args.followers)
    c["marks"] = dict(fast=150, gentle=420)
    c["events"] = [dict(at=150, do="slew", node="lead", ns=-45_800_000, tau=256, seconds=260),
                   dict(at=420, do="slew", node="lead", ns=2_560_000, tau=256, seconds=110)]
    c["seconds"], c["settle"] = 540, 140
    yield c


def interop(args, rnd):
    """Every leader with every follower on a cable of their own."""
    if rnd > 1:
        return
    who = [f for f in args.followers if f != "ptp4l-twin"]
    for rates in ("default", "media"):
        for mech in ("e2e", "p2p"):
            for leader in impls.LEADERS:
                for f in who:
                    if not (leader == "anyway" or f.startswith("anyway") or leader == "ptp4l"
                            or f == "ptp4l"):
                        continue  # ours, and ptp4l as the yardstick
                    c = base(args, f"interop-{rates}-{mech}-{leader}-{f}", rnd, rates, leader, [f])
                    c["profile"]["mech"] = mech
                    c["seconds"], c["settle"] = 75, 0
                    # Near enough that a program that slews its start
                    # (500 ppm at most) is there in 2 s: whether they work
                    # together, not how fast.
                    c["nodes"][1]["clock"]["offset_ns"] = 1_000_000
                    yield c


def election(args, rnd):
    """Two or three clocks that may all lead. The best by the standard's
    data set comparison must lead alone; then it dies and the next must."""
    if rnd > 1:
        return
    trios = [("anyway", o) for o in impls.LEADERS] + [("ptp4l", "statime"), ("ptp4l", "ptpd")]
    for a, b in trios:
        for first in (0, 1):
            p1 = (100, 110) if first == 0 else (110, 100)
            c = base(args, f"election-{a}-{b}-{'first' if first == 0 else 'second'}", rnd,
                     "media", a, ["ptp4l"])
            obs = c["nodes"][1]
            na = dict(name="a", impl=a, role="leader", p1=p1[0], clock=clock(3, 4))
            nb = dict(name="b", impl=b, role="leader", p1=p1[1], clock=clock(4, -3, 10_000))
            c["nodes"] = [na, nb, dict(obs, name="watch")]
            c["followers"] = ["watch"]
            best = "a" if first == 0 else "b"
            c["expect"] = dict(best=best, next="b" if best == "a" else "a", kill_at=45)
            c["events"] = [dict(at=45, do="kill", node=best)]
            c["seconds"], c["settle"], c["capture"] = 150, 0, ["watch"]
            yield c


def hostile(args, rnd):
    """Under two leaders: ptp4l goes out of service for 16 s at the first
    message it cannot read, so under it the followers' errors are mostly
    their holdover; ours goes on leading."""
    if rnd > 2:
        return
    for leader in ("anyway", "ptp4l"):
        c = base(args, f"hostile-{leader}", rnd, "media", leader, args.followers)
        c["nodes"].append(dict(name="evil", clock=clock(9, 0)))
        c["seconds"] = 420
        c["capture"] = ["anyway"]
        corpus = os.path.join(HERE, "..", "..", "fuzz", "corpus")
        c["events"] = [dict(at=120, do="helper", node="evil", log="evil.log", argv=[
            "/usr/bin/python3", "-I", "{here}/traffic.py", "hostile", "{ip}", str(DOMAIN),
            "00005efffe005301", os.path.realpath(corpus)])]
        yield c


def crowd(args, rnd):
    """Many followers: Delay_Reqs from a crowd at each leader."""
    if rnd > 3:
        return
    for leader in impls.LEADERS:
        c = base(args, f"crowd-{leader}", rnd, "media", leader, ["ptp4l"])
        c["nodes"].append(dict(name="crowd", clock=clock(9, 0)))
        c["seconds"] = 150
        c["events"] = [dict(at=30, do="helper", node="crowd", log="crowd.log", argv=[
            "/usr/bin/python3", "-I", "{here}/traffic.py", "crowd", "{ip}", str(DOMAIN)])]
        yield c


SUITES = dict(steady=steady, leaders=leaders, events=events, slewed=slewed, interop=interop,
              election=election, hostile=hostile, crowd=crowd)


def run_cell(args, spec):
    name = f"{spec['scenario']}.r{spec['round']}"
    directory = os.path.join(args.out, name)
    if os.path.exists(os.path.join(directory, "done.json")):
        return name, "kept"
    if os.path.isdir(directory):
        os.rename(directory, f"{directory}.broken-{os.getpid()}")
    os.makedirs(directory)
    with open(os.path.join(directory, "cell.json"), "w") as f:
        json.dump(spec, f, indent=1)
    with open(os.path.join(directory, "cell.log"), "w") as log:
        subprocess.run(["unshare", "-Urnmpfu", "--kill-child", "--mount-proc", sys.executable,
                        os.path.join(HERE, "cell.py"), directory], stdout=log, stderr=log,
                       timeout=spec["seconds"] + 120, check=False)
    ok = os.path.exists(os.path.join(directory, "done.json"))
    return name, "done" if ok else "MISSING"


def main():
    p = argparse.ArgumentParser()
    p.add_argument("--tools", required=True, help="what prepare.sh made")
    p.add_argument("--anyway", required=True)
    p.add_argument("--anyway-extra", action="append", default=[], metavar="NAME",
                   help="another build of ours, DIR/anyway-NAME, followed beside it")
    p.add_argument("--out", required=True)
    p.add_argument("--suite", default=",".join(SUITES))
    p.add_argument("--rounds", type=int, default=5)
    p.add_argument("--jobs", type=int, default=3)
    p.add_argument("--only", default="", help="scenarios whose name has this")
    args = p.parse_args()
    if os.geteuid() == 0:
        sys.exit("run this as an ordinary user: as root it could reach the real clock")
    args.tools, args.anyway, args.out = map(os.path.abspath, (args.tools, args.anyway, args.out))
    args.followers = impls.FOLLOWERS + ["anyway-" + x for x in args.anyway_extra]
    tools = impls.Tools(args.tools, args.anyway)
    missing = [i for i in args.followers + impls.LEADERS if not tools.has(i)]
    missing += [t for t in ("vclockctl", "vclock_preload.so", "tc")
                if not os.path.exists(os.path.join(args.tools, t))]
    if missing:
        sys.exit(f"missing in {args.tools}: {', '.join(sorted(set(missing)))}")
    os.makedirs(args.out, exist_ok=True)
    cells = []
    for rnd in range(1, args.rounds + 1):
        this = [c for s in args.suite.split(",") for c in SUITES[s](args, rnd)
                if args.only in c["scenario"]]
        k = (rnd - 1) % max(1, len(this))
        cells += this[k:] + this[:k]
    plan = [f"{c['scenario']}.r{c['round']}" for c in cells]
    old = []
    path = os.path.join(args.out, "plan.json")
    if os.path.exists(path):
        with open(path) as f:
            old = json.load(f)
    with open(path, "w") as f:
        json.dump(old + [x for x in plan if x not in old], f, indent=1)
    print(f"{len(cells)} cells, {sum(c['seconds'] for c in cells) / args.jobs / 60:.0f} min "
          f"at least with {args.jobs} at a time", flush=True)
    bad = []
    with concurrent.futures.ThreadPoolExecutor(args.jobs) as pool:
        futures = {pool.submit(run_cell, args, c): c for c in cells}
        for fu in concurrent.futures.as_completed(futures):
            c = futures[fu]
            try:
                name, state = fu.result()
            except Exception as e:  # noqa: BLE001
                name, state = f"{c['scenario']}.r{c['round']}", f"MISSING ({e})"
            print(f"{state}: {name}", flush=True)
            if state.startswith("MISSING"):
                bad.append(name)
    if bad:
        sys.exit(f"{len(bad)} of {len(cells)} runs are MISSING: {', '.join(sorted(bad))}")


if __name__ == "__main__":
    main()
