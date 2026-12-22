#!/usr/bin/env python3
# SPDX-License-Identifier: AGPL-3.0-or-later
# Copyright (C) 2026 Chase Fiore
"""One run of the comparison, inside namespaces of its own.

run.py starts this as the first process of new user, network, mount, PID
and UTS namespaces (`unshare -Urnmpf --mount-proc`): root here is nobody
outside, the machine's interfaces are not here, and the kernel refuses any
setting of the clock. Reads cell.json in the directory given, builds a
switch (a bridge in a namespace) with one veth cable for each node, starts
each node's program on its own simulated clock, carries out the timed
events, and writes raw logs and done.json. done.json exists only when the
run went to its end.
"""
import json
import os
import shutil
import signal
import subprocess
import sys
import time

HERE = os.path.dirname(os.path.abspath(__file__))
sys.path.insert(0, HERE)
import impls  # noqa: E402

IP = "/usr/sbin/ip" if os.path.exists("/usr/sbin/ip") else "/usr/bin/ip"


def sh(*argv, **kw):
    r = subprocess.run([str(a) for a in argv], capture_output=True, text=True, **kw)
    if r.returncode:
        raise RuntimeError(f"{' '.join(map(str, argv))}: {r.stderr.strip()}")
    return r.stdout


class Cell:
    def __init__(self, directory):
        self.dir = directory
        with open(os.path.join(directory, "cell.json")) as f:
            self.spec = json.load(f)
        t = self.spec["tools"]
        self.tools = impls.Tools(t["dir"], t["anyway"])
        self.tc = os.path.join(t["dir"], "tc")
        self.preload = os.path.join(t["dir"], "vclock_preload.so")
        self.ctl = os.path.join(t["dir"], "vclockctl")
        self.nodes = {n["name"]: n for n in self.spec["nodes"]}
        self.procs = {}
        self.helpers = []
        self.events = []
        self.usage = {}

    def path(self, *parts):
        return os.path.join(self.dir, *parts)

    def network(self):
        sh("/usr/bin/mount", "-t", "tmpfs", "tmpfs", "/run")
        os.mkdir("/run/netns")
        sh(IP, "netns", "add", "sw")
        sh(IP, "-n", "sw", "link", "add", "br0", "type", "bridge", "mcast_snooping", "0")
        sh(IP, "-n", "sw", "link", "set", "br0", "up")
        for i, n in enumerate(self.nodes.values(), 1):
            ns = n["name"]
            n["ip"] = f"192.0.2.{i}"
            n["mac"] = f"00:00:5e:00:53:{i:02x}"
            sh(IP, "netns", "add", ns)
            sh(IP, "-n", "sw", "link", "add", f"p{i}", "type", "veth", "peer", "name",
               "eth0", "netns", ns)
            n["port"] = f"p{i}"
            sh(IP, "-n", "sw", "link", "set", f"p{i}", "master", "br0", "up")
            sh(IP, "-n", ns, "link", "set", "eth0", "address", n["mac"])
            sh(IP, "-n", ns, "addr", "add", f"{n['ip']}/24", "dev", "eth0")
            sh(IP, "-n", ns, "link", "set", "eth0", "up")
            sh(IP, "-n", ns, "link", "set", "lo", "up")
            sh(IP, "-n", ns, "route", "add", "224.0.0.0/4", "dev", "eth0")
            if n.get("netem"):
                self.netem(ns, n["netem"])

    def netem(self, name, args):
        """Impairs what the switch sends to this node; the stamps are taken
        in the node, on the far side of it."""
        port = self.nodes[name]["port"]
        env = dict(os.environ, TC_LIB_DIR=os.path.join(os.path.dirname(self.tc), "tc-lib"))
        tc = [IP, "netns", "exec", "sw", self.tc, "qdisc", "replace", "dev", port]
        sh(*tc, "root", "handle", "1:", "netem", "limit", "10000", *args.split(), env=env)
        # A first-in first-out queue inside netem keeps the order of
        # packets under jitter (tc-netem(8)), as a switch does.
        if "reorder" not in args:
            sh(*tc, "parent", "1:1", "handle", "10:", "pfifo", "limit", "10000", env=env)

    def clocks(self):
        for n in self.nodes.values():
            c = n["clock"]
            n["vclock"] = self.path(n["name"] + ".vclock")
            sh(self.ctl, "create", n["vclock"], c["seed"], c["ppm"], c["wander_ppb"],
               c["sine_ppb"], c["offset_ns"])

    def start(self, name, impl=None, role=None):
        n = self.nodes[name]
        impl, role = impl or n["impl"], role or n["role"]
        d = self.path(name)
        os.makedirs(d, exist_ok=True)
        argv, extra = impls.command(self.tools, impl, role, n, self.spec["profile"], d)
        env = dict(PATH="/usr/bin:/usr/sbin", HOME=d, LANG="C", RUST_LOG="info",
                   LD_PRELOAD=self.preload, VCLOCK_FILE=n["vclock"], TMPDIR=d,
                   XDG_RUNTIME_DIR=d)
        env.update(extra)
        with open(os.path.join(d, "command.txt"), "a") as f:
            f.write(" ".join(argv) + "\n")
        out = open(os.path.join(d, "out.log"), "ab")
        err = open(os.path.join(d, "err.log"), "ab")
        self.procs[name] = subprocess.Popen(
            [IP, "netns", "exec", name, "/usr/bin/sh", os.path.join(HERE, "node.sh"), name] + argv, env=env, cwd=d, stdout=out, stderr=err,
            stdin=subprocess.DEVNULL)

    def note_usage(self, name):
        """CPU seconds and peak memory from /proc, before it is stopped."""
        p = self.procs.get(name)
        if not p or p.poll() is not None:
            return
        try:
            with open(f"/proc/{p.pid}/stat") as f:
                s = f.read().rsplit(")", 1)[1].split()
            cpu = (int(s[11]) + int(s[12])) / os.sysconf("SC_CLK_TCK")
            started = int(s[19]) / os.sysconf("SC_CLK_TCK")
            with open("/proc/uptime") as f:
                alive = float(f.read().split()[0]) - started
            hwm = rss = None
            with open(f"/proc/{p.pid}/status") as f:
                for line in f:
                    if line.startswith("VmHWM"):
                        hwm = int(line.split()[1])
                    if line.startswith("VmRSS"):
                        rss = int(line.split()[1])
            self.usage[name] = dict(cpu_s=cpu, alive_s=alive, hwm_kib=hwm, rss_kib=rss)
        except OSError:
            pass

    def stop(self, name, sig=signal.SIGTERM):
        self.note_usage(name)
        p = self.procs.pop(name, None)
        if not p:
            return
        if p.poll() is None:
            p.send_signal(sig)
            try:
                p.wait(3)
            except subprocess.TimeoutExpired:
                p.kill()
                p.wait()

    def event(self, e):
        what, name = e["do"], e.get("node")
        if what == "start":
            self.start(name, e.get("impl"), e.get("role"))
        elif what == "kill":
            self.stop(name, signal.SIGKILL)
        elif what == "stop":
            self.stop(name)
        elif what == "step":
            sh(self.ctl, "step", self.nodes[name]["vclock"], e["ns"])
        elif what == "slew":
            self.helpers.append(subprocess.Popen(
                [self.ctl, "slew", self.nodes[name]["vclock"], str(e["ns"]), str(e["tau"]),
                 str(e["seconds"])]))
        elif what == "link":
            sh(IP, "-n", "sw", "link", "set", self.nodes[name]["port"], e["to"])
        elif what == "netem":
            self.netem(name, e["args"])
        elif what == "helper":
            argv = [a.replace("{ip}", self.nodes[name]["ip"]).replace("{here}", HERE)
                    .replace("{dir}", self.dir).replace("{mac}", self.nodes[name]["mac"])
                    for a in e["argv"]]
            log = open(self.path(e["log"]), "ab")
            self.helpers.append(subprocess.Popen(
                [IP, "netns", "exec", name] + argv, stdout=log, stderr=log,
                stdin=subprocess.DEVNULL))
        else:
            raise ValueError(what)

    def run(self):
        self.network()
        self.clocks()
        names = list(self.nodes)
        watch = self.spec.get("capture", [])
        for name in watch:
            self.helpers.append(subprocess.Popen(
                [IP, "netns", "exec", name, "/usr/bin/tcpdump", "-Z", "root", "-i", "eth0", "-p", "-n", "-U",
                 "--time-stamp-precision=nano", "-w", self.path(f"{name}.pcap"),
                 "udp", "port", "319", "or", "udp", "port", "320"],
                stderr=open(self.path(f"{name}.tcpdump.log"), "w"), stdout=subprocess.DEVNULL))
        time.sleep(1.0)
        judge = subprocess.Popen(
            [self.ctl, "judge", self.spec.get("judge_ms", 100).__str__()]
            + [self.nodes[n]["vclock"] for n in names],
            stdout=open(self.path("judge.csv"), "w"))
        origin = time.clock_gettime(time.CLOCK_MONOTONIC_RAW)
        plan = [dict(at=n.get("start", 0), do="start", node=n["name"])
                for n in self.nodes.values() if n.get("impl")]
        plan += self.spec.get("events", [])
        plan.sort(key=lambda e: e["at"])
        end = self.spec["seconds"]
        exits = {}
        load = []
        next_load = 0
        while True:
            now = time.clock_gettime(time.CLOCK_MONOTONIC_RAW) - origin
            while plan and plan[0]["at"] <= now:
                e = plan.pop(0)
                self.event(e)
                self.events.append(dict(e, t=time.clock_gettime(time.CLOCK_MONOTONIC_RAW)))
            for name, p in list(self.procs.items()):
                if p.poll() is None:
                    self.note_usage(name) if int(now) % 5 == 0 else None
                elif name not in exits:
                    exits[name] = dict(code=p.returncode, at=now)
            if now >= next_load:
                load.append(os.getloadavg()[0])
                next_load = now + 10
            if now >= end:
                break
            time.sleep(max(0.005, min(0.1, (plan[0]["at"] - now) if plan else 0.1)))
        for name in list(self.procs):
            self.stop(name)
        judge.send_signal(signal.SIGTERM)
        for h in self.helpers:
            if h.poll() is None:
                h.send_signal(signal.SIGTERM)
        judge.wait()
        for h in self.helpers:
            h.wait()
        info = {n: dict(kv.split("=") for kv in sh(self.ctl, "info", self.nodes[n]["vclock"])
                        .split()) for n in names}
        for n in names:
            os.unlink(self.nodes[n]["vclock"])
            for junk in ("state",):
                shutil.rmtree(self.path(n, junk), ignore_errors=True)
        with open(self.path("done.json.part"), "w") as f:
            json.dump(dict(names=names, origin=origin, events=self.events, exits=exits,
                           usage=self.usage, info=info, load=load), f, indent=1)
        os.rename(self.path("done.json.part"), self.path("done.json"))


if __name__ == "__main__":
    Cell(sys.argv[1]).run()
