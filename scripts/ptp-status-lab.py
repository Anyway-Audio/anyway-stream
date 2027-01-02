#!/usr/bin/env python3
# SPDX-License-Identifier: AGPL-3.0-or-later
# Copyright (C) 2026 Chase Fiore
"""Plants one fault at a time and checks what `anyway ptp status` says of it.

Each case runs in network namespaces of its own: this computer with one
interface, and one or two devices behind it. PTP domain 110 and 111 only, never
0. The devices are linuxptp's ptp4l where a real foreign clock is needed, and a
small sender in this file where the fault has to be exact. Documentation
addresses (RFC 5737). Nothing reaches a real interface, no clock is set, and
the namespaces go when the script ends. Linux; needs unshare, nsenter, ip, tc,
nft, and ptp4l for the cases that name it.

    scripts/ptp-status-lab.py [--binary target/debug/anyway] [CASE...]

A case passes when the expected reason is the main one, no other reason that
stops stands beside it, the exit status is the right one, and the clock was
never called locked (except where the fault comes after the lock).
"""

import argparse
import ctypes
import json
import os
import random
import select
import signal
import socket
import struct
import subprocess
import sys
import tempfile
import time

HERE = "198.51.100.1"
GROUP = "224.0.1.129"
PEERS = "224.0.0.107"
DOMAIN = 110
TAI = 37


def sh(command):
    subprocess.run(command, shell=True, check=True)


# ------------------------------------------------------------ a device's sender


def message(kind, clock, sequence, body, domain, flags=0, log=0, control=0):
    identity = bytes([0x00, 0x1D, 0xC1, 0xFF, 0xFE, 0, 0, clock])
    head = struct.pack(
        ">BBHBBHq4x8sHHBb", kind, 2, 34 + len(body), domain, 0, flags, 0, identity, 1, sequence & 0xFFFF, control, log
    )
    return head + body


def stamp(ns):
    seconds, ns = divmod(int(ns), 10**9)
    return struct.pack(">HII", seconds >> 32, seconds & 0xFFFFFFFF, ns)


def leader(o):
    """A leader with the fault asked for."""

    def multicast(port, groups):
        s = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
        s.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
        s.bind(("", port))
        for group in groups:
            member = socket.inet_aton(group) + socket.inet_aton(o.address)
            s.setsockopt(socket.IPPROTO_IP, socket.IP_ADD_MEMBERSHIP, member)
        s.setsockopt(socket.IPPROTO_IP, socket.IP_MULTICAST_IF, socket.inet_aton(o.address))
        s.setsockopt(socket.IPPROTO_IP, socket.IP_MULTICAST_LOOP, 0)
        return s

    event, general = multicast(319, [GROUP]), multicast(320, [GROUP])
    began = time.monotonic()
    # By the counter that nothing steers: NTP moves the rate of the others while
    # a case runs, and the leader's time with it.
    counter = lambda: time.clock_gettime_ns(time.CLOCK_MONOTONIC_RAW)
    first = counter()
    base = time.time_ns() - first

    def now():
        run = time.monotonic() - began
        ns = counter() + base + (TAI + o.off) * 10**9
        if o.year_1970:
            ns = counter() - first
        if o.slew_at and run > o.slew_at:
            ns += int(min(run - o.slew_at, o.slew_for) * o.slew * 1000)
        if o.step_at and run > o.step_at:
            ns += int(o.step_by * 1e9)
        return ns

    flags = 0x0008 | (0x0004 if o.utc_valid else 0) | (0x0030 if o.traceable else 0)
    announce_no, sync_no = 1000, 1000
    next_announce = next_sync = next_other = 0.0
    late = []
    while True:
        run = time.monotonic() - began
        if run >= next_announce and not o.no_announce:
            next_announce = run + 1
            announce_no += 1
            who = bytes([0x00, 0x1D, 0xC1, 0xFF, 0xFE, 0, 0, o.clock])
            quality = struct.pack(">BBBBHB", 1, o.clock_class, 0x21, 0x4E, 0x5D, 128)
            quality = struct.pack(">B", o.priority) + struct.pack(">BBH", o.clock_class, 0x21, 0x4E5D) + b"\x80"
            body = stamp(0) + struct.pack(">hx", o.utc) + quality + who + struct.pack(">HB", o.steps, 0x20)
            general.sendto(message(0xB, o.clock, announce_no, body, o.domain, flags, 0, 5), (GROUP, 320))
        if run >= next_sync and not o.no_sync and not (o.sync_until and run > o.sync_until):
            next_sync = max(next_sync + 0.125, run)
            sync_no += 1
            numbers = [sync_no]
            if o.copied and run > o.copied:
                numbers.append(sync_no + 30000)
            for number in numbers:
                origin = now()
                sync = message(0x0, o.clock, number, stamp(0), o.domain, 0x0200, o.sync_log)
                late.append((run + random.uniform(0, o.jitter / 1000), sync, number, origin))
        for entry in [entry for entry in late if entry[0] <= run]:
            late.remove(entry)
            origin = entry[3] if o.jitter else now()
            event.sendto(entry[1], (GROUP, 319))
            follow = message(0x8, o.clock, entry[2], stamp(origin), o.domain, 0, o.sync_log, 2)
            if not o.no_follow_up:
                general.sendto(follow, (GROUP, 320))
        if run >= next_other:
            next_other = run + 0.5
            if o.version_1:
                old = struct.pack(">HH16sBB", 1, 1, b"_DFLT", 1, 1) + bytes(102)
                event.sendto(old, (GROUP, 319))
            if o.peers:
                event.sendto(message(0x2, o.clock, sync_no, bytes(20), o.peers_domain or o.domain), (PEERS, 319))
            if o.asks:
                event.sendto(message(0x1, o.clock + 1, sync_no, bytes(10), o.domain), (GROUP, 319))
            if o.ethernet is not None:
                raw = socket.socket(socket.AF_PACKET, socket.SOCK_RAW)
                raw.bind((o.interface, 0x88F7))
                to = bytes.fromhex("011b19000000" if o.ethernet == 0 else "0180c200000e")
                frame = message(0x0 | o.ethernet << 4, o.clock, sync_no, bytes(10), 0)
                raw.send(to + bytes.fromhex("020000000001") + b"\x88\xf7" + frame)
                raw.close()
        ready, _, _ = select.select([event, general], [], [], 0.002)
        for s in ready:
            data, came_from = s.recvfrom(1500)
            arrived = now()
            answers = not o.no_delay and not (o.delay_until and run > o.delay_until)
            if s is event and data[0] & 0xF == 1 and data[4] == o.domain and answers:
                sequence = struct.unpack(">H", data[30:32])[0]
                body = stamp(arrived) + data[20:30]
                general.sendto(message(0x9, o.clock, sequence, body, o.domain, 0, 0, 3), (GROUP, 320))


def leader_options(words):
    p = argparse.ArgumentParser()
    p.add_argument("--address", default="198.51.100.2")
    p.add_argument("--interface", default="far")
    p.add_argument("--clock", type=int, default=1)
    p.add_argument("--domain", type=int, default=DOMAIN)
    p.add_argument("--priority", type=int, default=1)
    p.add_argument("--clock-class", type=int, default=6)
    p.add_argument("--utc", type=int, default=TAI)
    p.add_argument("--utc-valid", action="store_true")
    p.add_argument("--traceable", action="store_true")
    p.add_argument("--off", type=int, default=0)
    p.add_argument("--year-1970", action="store_true")
    p.add_argument("--step-at", type=float)
    p.add_argument("--step-by", type=float, default=5)
    p.add_argument("--slew-at", type=float)
    p.add_argument("--slew-for", type=float, default=20)
    p.add_argument("--slew", type=float, default=185, help="ppm")
    p.add_argument("--copied", type=float)
    p.add_argument("--jitter", type=float, default=0)
    p.add_argument("--delay-until", type=float)
    p.add_argument("--ethernet", type=int)
    p.add_argument("--sync-until", type=float)
    p.add_argument("--sync-log", type=int, default=-3, help="the interval stated, not the one kept")
    p.add_argument("--steps", type=int, default=0)
    p.add_argument("--peers-domain", type=int)
    for name in ["no-announce", "no-sync", "no-follow-up", "no-delay", "version-1", "peers", "asks"]:
        p.add_argument(f"--{name}", action="store_true")
    return p.parse_args(words)


# ----------------------------------------------------------------- a case's rig


class Rig:
    """This computer, and devices on isolated ports of one switch."""

    def __init__(self, binary):
        self.binary = binary
        self.children = []
        sh("mount -t sysfs sysfs /sys; mount -t tmpfs tmpfs /run; mount -t tmpfs tmpfs /tmp")
        sh("ip link set lo up; ip link add sw type bridge forward_delay 0 mcast_snooping 0 group_fwd_mask 0x4000")
        sh("ip link add net type veth peer name net-sw; ip link set net-sw master sw")
        sh(f"ip addr add {HERE}/24 dev net; ip link set net up; ip link set net-sw up; ip link set sw up")
        self.devices = []

    def wired(self, *more):
        """A clock leads only on a link known to be wired, which no virtual one
        is: for this case the system says that these are cards on a bus."""
        for name in ["net", "far", *more]:
            os.makedirs(f"/tmp/class-net/{name}/device")
            os.symlink("/drivers/igc", f"/tmp/class-net/{name}/device/driver")
            told = {"type": "1", "operstate": "up", "address": "02:00:00:00:00:10", "flags": "0x1003", "carrier": "1"}
            for file, text in told.items():
                with open(f"/tmp/class-net/{name}/{file}", "w") as f:
                    f.write(text + "\n")
        sh("mount --bind /tmp/class-net /sys/class/net")

    def pull_cable(self):
        sh("ip link set net-sw down")
        self.cable("net", False)

    def cable(self, name, there):
        """After `wired`, which stands in for what the system says of it."""
        for file, text in [("operstate", "up" if there else "down"), ("carrier", str(int(there)))]:
            with open(f"/tmp/class-net/{name}/{file}", "w") as f:
                f.write(text + "\n")

    def device(self):
        n = len(self.devices) + 2
        held = subprocess.Popen(["unshare", "-nm", "sh", "-c", "mount -t sysfs sysfs /sys; exec sleep 600"])
        self.children.append(held)
        own = os.readlink("/proc/self/ns/net")
        while os.readlink(f"/proc/{held.pid}/ns/net") == own:
            time.sleep(0.02)
        sh(f"ip link add d{n} type veth peer name far netns {held.pid}")
        sh(f"ip link set d{n} master sw; ip link set d{n} up; bridge link set dev d{n} isolated on")
        sh(f"nsenter -t {held.pid} -n sh -c 'ip link set lo up; ip addr add 198.51.100.{n}/24 dev far; ip link set far up'")
        self.devices.append(held.pid)
        return held.pid, f"198.51.100.{n}"

    def spawn(self, words, inside=None, **more):
        if inside:
            words = ["nsenter", "-t", str(inside), "-n"] + words
        child = subprocess.Popen(words, **more)
        self.children.append(child)
        return child

    def leader(self, *words, clock=1):
        pid, address = self.device()
        return self.spawn(
            [sys.executable, "-I", os.path.abspath(__file__), "--leader", "--address", address, "--clock", str(clock), *words],
            inside=pid,
        )

    def ptp4l(self, domain=DOMAIN, extra="", priority=1):
        pid, _ = self.device()
        config = f"/tmp/ptp4l-{pid}.conf"
        with open(config, "w") as f:
            f.write(
                f"[global]\ndomainNumber {domain}\npriority1 {priority}\ntime_stamping software\nfree_running 1\n"
                f"logSyncInterval -3\nlogAnnounceInterval 0\nuds_address /tmp/ptp4l-{pid}\n"
                f"uds_ro_address /tmp/ptp4lro-{pid}\n{extra}\n[far]\n"
            )
        return self.spawn(["ptp4l", "-f", config], inside=pid, stdout=subprocess.DEVNULL)

    def anyway(self, *words, domain=DOMAIN, drop=(), command=("ptp",), prefix=()):
        self.log = open("/tmp/anyway.log", "w")
        return self.spawn(
            [*prefix, self.binary, "--interface", HERE, "--domain", str(domain), *words, *command],
            stdout=self.log,
            stderr=self.log,
        )

    def status(self, *words):
        done = subprocess.run([self.binary, "ptp", "status", *words], capture_output=True, text=True)
        return done.returncode, done.stdout, done.stderr

    def look(self):
        code, out, _ = self.status("--json")
        clocks = json.loads(out)["clocks"]
        return code, clocks[0] if clocks else None

    def close(self):
        for child in reversed(self.children):
            child.kill()
        for child in self.children:
            child.wait()


def shut_out(ports):
    """This computer's firewall lets nothing out to these UDP ports."""
    sh("nft add table ip t; nft 'add chain ip t o { type filter hook output priority 0; }'")
    sh(f"nft 'add rule ip t o udp dport {{ {ports} }} drop'")


class Wrong(Exception):
    pass


def check(so, what):
    if not so:
        raise Wrong(what)


# Only that a clock has begun a moment ago: may stand first, for a while.
ROUTINE = {"gathering", "still_listening", "adjusting", "time_settling"}


def stops(clock):
    return [r["code"] for r in clock["reasons"] if r["level"] == "stops"]


def until(rig, code, seconds=30, level="stops", after_lock=False, also=()):
    """Waits for `code`, and that it is the only one that stops, or a note
    beside "ready"."""
    end = time.monotonic() + seconds
    seen, clock, began = [], None, time.monotonic()
    good = None
    while time.monotonic() < end:
        exit_code, clock = rig.look()
        if clock is None:
            time.sleep(0.1)
            continue
        seen.append((round(time.monotonic() - began, 1), clock["state"], *[r["code"] for r in clock["reasons"]]))
        if not after_lock:
            check(clock["state"] != "locked", f"it was called locked: {seen[-1]}")
        all_codes = {r["code"]: r["level"] for r in clock["reasons"]}
        beside = [c for c in stops(clock) if c != code and c not in also]
        early = [c for c in beside if c not in ROUTINE]
        if level == "stops" and not after_lock:
            check(not early, f"another reason stood: {early}, {seen[-1]}")
        so = all_codes.get(code) == level and not beside
        so = so and (exit_code == 3 if level == "stops" else exit_code == 0)
        if so:
            good = good or time.monotonic()
            # It stands, and does not only come by.
            if time.monotonic() - good > 1.5:
                return clock, round(good - began, 1)
        else:
            good = None
        time.sleep(0.1)
    last = [s for n, s in enumerate(seen) if n == 0 or s[1:] != seen[n - 1][1:]]
    raise Wrong(f"no {code} as {level} in {seconds} s; it said: {last[-12:]}\n{open('/tmp/anyway.log').read()[-1500:]}")


def ready(rig, seconds=40):
    code, out, err = rig.status("--wait", str(seconds))
    check(code == 0, f"not ready: {out}{err}\n{open('/tmp/anyway.log').read()[-1500:]}")


def text_of(rig, *words):
    return rig.status(*words)[1]


# ------------------------------------------------------------------- the cases

CASES = {}


def case(f):
    CASES[f.__name__] = f
    return f


@case
def good_with_ptp4l(rig):
    rig.ptp4l()
    code, out, _ = rig.status("--wait", "1")
    check(code == 1, "no clock runs: exit 1")
    began = time.monotonic()
    rig.anyway("--no-serve")
    code, out, err = rig.status("--wait", "40")
    check(code == 0, f"exit {code}: {out}{err}")
    took = time.monotonic() - began
    _, clock = rig.look()
    check(clock["state"] == "locked" and stops(clock) == [], clock)
    check(clock["path_delay_ns"] is not None and clock["offset_ns"] is not None, clock)
    check(clock["time_error_ns"] is None or clock["time_error_ns"] >= 0, clock)
    leader = clock["leader"]["grandmaster"]
    check(rig.status("--leader", leader)[0] == 0, "the leader asked for")
    check(rig.status("--leader", "00-00-00-FF-FE-00-00-01")[0] == 3, "another leader asked for")
    check(rig.status("--for", "time-of-day")[0] == 3, "the time of day is not set here")
    check('state="locked"} 1' in text_of(rig, "--metrics"), "metrics")
    time.sleep(1)
    log = open("/tmp/anyway.log").read()
    check("Ready for audio." in log and "Locked. It follows" in log, log)
    return f"ready {took:.1f} s after the start\n" + text_of(rig)


def cpu_ms(pid):
    """The processor time each thread of `pid` has used, ms."""
    used = {}
    for task in os.listdir(f"/proc/{pid}/task"):
        with open(f"/proc/{pid}/task/{task}/comm") as f:
            name = f.read().strip()
        with open(f"/proc/{pid}/task/{task}/schedstat") as f:
            used[name] = used.get(name, 0) + int(f.read().split()[0]) // 10**6
    return used


@case
def steady_and_nothing_comes_and_goes(rig):
    rig.ptp4l()
    clock_program = rig.anyway("--no-serve")
    check(rig.status("--wait", "40")[0] == 0, "not ready")
    _, clock = rig.look()
    last = clock["changes"][-1]["n"]
    used = cpu_ms(clock_program.pid)
    end = time.monotonic() + 120
    while time.monotonic() < end:
        code, clock = rig.look()
        new = [c for c in clock["changes"] if c["n"] > last]
        check(code == 0 and not new, f"{new} {clock['reasons']}")
        time.sleep(0.5)
    used = {name: ms - used.get(name, 0) for name, ms in cpu_ms(clock_program.pid).items()}
    return f"120 s without a change; processor time of each thread meanwhile, ms: {used}"


@case
def no_clock_runs(rig):
    code, out, err = rig.status()
    check(code == 1 and "No PTP clock of Anyway runs here" in err and out == "", (code, out, err))
    check(rig.status("--json")[1].strip() == '{"schema":1,"clocks":[]}', "json")
    check(rig.status("--json", "--metrics")[0] == 2, "options that do not go together")
    return err


@case
def clock_silent(rig):
    clock = rig.anyway("--no-serve")
    time.sleep(2)
    clock.send_signal(signal.SIGSTOP)
    time.sleep(4)
    code, out, _ = rig.status()
    check(code == 1 and "has not answered for" in out, (code, out))
    clock.send_signal(signal.SIGCONT)
    time.sleep(1)
    check(rig.status()[0] == 3, "it answers again")
    clock.kill()
    clock.wait()
    time.sleep(4)
    check(rig.status()[0] == 1 and rig.look()[1] is None, "gone, and passed over")
    return out


@case
def no_leader(rig):
    rig.anyway("--no-serve")
    until(rig, "no_leader")
    return text_of(rig)


@case
def leads_alone(rig):
    rig.wired()
    rig.anyway()
    until(rig, "leads_alone", level="note", after_lock=True)
    check(rig.status("--leader", "any")[0] == 3, "--leader any while it leads")
    return text_of(rig)


@case
def leads_as_asked(rig):
    rig.wired()
    rig.leader("--domain", "111")
    rig.anyway("--grandmaster")
    until(rig, "other_domain", level="note", after_lock=True)
    return text_of(rig)


@case
def may_not_lead(rig):
    # A virtual interface, which is not known to be wired.
    rig.anyway("--grandmaster")
    until(rig, "may_not_lead")
    return text_of(rig)


@case
def other_domain(rig):
    rig.ptp4l(domain=111)
    rig.anyway("--no-serve")
    until(rig, "other_domain")
    return text_of(rig)


@case
def other_domain_while_leading(rig):
    rig.wired()
    rig.ptp4l(domain=111)
    rig.anyway()
    clock, _ = until(rig, "other_domain")
    check(clock["state"] == "leading", clock["state"])
    return text_of(rig)


@case
def announce_no_sync(rig):
    rig.wired()
    rig.leader("--no-sync")
    rig.anyway()
    until(rig, "announce_no_sync")
    return text_of(rig)


@case
def announce_no_sync_port_319_shut(rig):
    rig.ptp4l()
    sh("nft add table ip t; nft 'add chain ip t in { type filter hook input priority 0; }'; nft add rule ip t in udp dport 319 drop")
    rig.anyway("--no-serve")
    until(rig, "announce_no_sync")
    return text_of(rig)


@case
def sync_no_announce_port_320_shut(rig):
    rig.ptp4l()
    sh("nft add table ip t; nft 'add chain ip t in { type filter hook input priority 0; }'; nft add rule ip t in udp dport 320 drop")
    rig.anyway("--no-serve")
    until(rig, "sync_no_announce")
    return text_of(rig)


@case
def delay_unanswered(rig):
    rig.leader("--no-delay")
    rig.anyway("--no-serve")
    until(rig, "delay_unanswered")
    return text_of(rig)


@case
def delay_old(rig):
    rig.leader("--delay-until", "15")
    rig.anyway("--no-serve")
    clock, _ = until(rig, "delay_old", 40, level="note", after_lock=True)
    check(clock["state"] == "locked", clock["state"])
    said = text_of(rig)
    clock, took = until(rig, "delay_old", 150, after_lock=True)
    check(clock["path_delay_age_s"] >= 128, clock["path_delay_age_s"])
    return said + f"\nstops at an age of {clock['path_delay_age_s']} s\n" + text_of(rig)


@case
def delay_way_differs_we_e2e_with_ptp4l(rig):
    rig.ptp4l(extra="delay_mechanism P2P")
    rig.anyway("--no-serve")
    until(rig, "delay_way_differs_we_e2e", also=("delay_unanswered",))
    return text_of(rig)


@case
def delay_way_differs_we_p2p(rig):
    rig.leader("--asks")
    rig.anyway("--no-serve", "--ptp-delay-mechanism", "p2p")
    until(rig, "delay_way_differs_we_p2p", also=("peer_unanswered",))
    return text_of(rig)


@case
def peer_unanswered(rig):
    rig.leader()
    rig.anyway("--no-serve", "--ptp-delay-mechanism", "p2p")
    until(rig, "peer_unanswered")
    return text_of(rig)


@case
def way_too_long(rig):
    rig.leader()
    # In the switch, both ways: what a computer holds back itself is stamped
    # after it.
    sh("tc qdisc add dev d2 root netem delay 12ms; tc qdisc add dev net-sw root netem delay 12ms")
    rig.anyway("--no-serve")
    until(rig, "way_too_long")
    return text_of(rig)


@case
def only_version_1(rig):
    rig.wired()
    rig.leader("--no-announce", "--no-sync", "--version-1")
    rig.anyway()
    until(rig, "only_version_1")
    return text_of(rig)


@case
def only_ethernet(rig):
    rig.wired()
    rig.leader("--no-announce", "--no-sync", "--ethernet", "0")
    rig.anyway()
    until(rig, "only_ethernet")
    return text_of(rig)


@case
def only_gptp(rig):
    rig.leader("--no-announce", "--no-sync", "--ethernet", "1")
    rig.anyway("--no-serve")
    until(rig, "only_gptp")
    return text_of(rig)


@case
def ethernet_not_looked(rig):
    rig.wired()
    rig.leader("--no-announce", "--no-sync", "--ethernet", "1")
    without = ("setpriv", "--bounding-set", "-net_raw", "--inh-caps", "-net_raw")
    rig.anyway(prefix=without)
    until(rig, "ethernet_not_looked", level="note", after_lock=True)
    _, clock = rig.look()
    check(clock["ethernet_look"] == "not_permitted", clock["ethernet_look"])
    return text_of(rig)


@case
def two_leaders(rig):
    rig.ptp4l()
    rig.ptp4l(priority=2)
    rig.anyway("--no-serve")
    until(rig, "two_leaders", 40, level="note", after_lock=True)
    return text_of(rig)


@case
def leader_copied(rig):
    rig.leader("--copied", "12")
    rig.anyway("--no-serve")
    until(rig, "leader_copied", 40, after_lock=True, also=("noisy", "leader_moves"))
    return text_of(rig)


@case
def leader_silent(rig):
    leader = rig.leader()
    rig.anyway("--no-serve")
    check(rig.status("--wait", "30")[0] == 0, "not ready")
    leader.kill()
    began = time.monotonic()
    while rig.status()[0] == 0:
        check(time.monotonic() - began < 5, "ready 5 s after the leader went")
    took = time.monotonic() - began
    said = text_of(rig)
    check("Nothing has arrived from the leader" in said, said)
    until(rig, "no_leader", after_lock=True)
    return f"not ready {took:.1f} s after the leader went\n{said}"


@case
def path_delay_changed(rig):
    """3 ms more from the switch to here alone: 1.5 ms off, unsure for two
    minutes, then locked and ready, with a note for as long as it lasts and two
    minutes more."""
    rig.leader()
    rig.anyway("--no-serve")
    ready(rig)
    time.sleep(40)
    check(not rig.look()[1]["reasons"], rig.look()[1]["reasons"])
    sh("tc qdisc add dev net-sw root netem delay 3ms")
    clock, took = until(rig, "path_delay_changed", 200, level="note", after_lock=True)
    check(clock["state"] == "locked", clock)
    fields = next(r["fields"] for r in clock["reasons"] if r["code"] == "path_delay_changed")
    check(1400 < fields["error_us"] < 1700 and fields["before_us"] < 300, fields)
    said = text_of(rig) + text_of(rig, "--json") + text_of(rig, "--metrics")
    sh("tc qdisc del dev net-sw root")
    began = time.monotonic()
    while any(r["code"] == "path_delay_changed" for r in rig.look()[1]["reasons"]):
        check(time.monotonic() - began < 180, "it still stands")
        time.sleep(0.5)
    gone = time.monotonic() - began
    check(gone > 120, f"gone after {gone:.0f} s")
    return f"ready with it {took} s after the change\n{said}\ngone {gone:.0f} s after the old delay was back"


@case
def noisy(rig):
    rig.leader("--jitter", "20")
    rig.anyway("--no-serve")
    until(rig, "noisy", 40, after_lock=True, also=("leader_moves", "gathering"))
    return text_of(rig)


@case
def leader_moves(rig):
    """A leader whose clock is being corrected at 185 ppm: unsure, and ready for
    audio exactly while the time given is not more than 1 ms off by its own word."""
    rig.leader("--slew-at", "14")
    rig.anyway("--no-serve")
    check(rig.status("--wait", "13")[0] == 0, "not ready before the leader moves")
    end, unsure, said = time.monotonic() + 40, [], ""
    while time.monotonic() < end and len(unsure) < 15:
        exit_code, clock = rig.look()
        level = {r["code"]: r["level"] for r in clock["reasons"]}.get("leader_moves")
        check((level is None) == (clock["state"] != "unsure"), clock)
        if level:
            off_ns = clock["time_error_ns"]
            check(off_ns > 50e3 and level == ("note" if off_ns <= 1e6 else "stops"), clock)
            check(exit_code == 3 or level == "note", clock)
            unsure.append(off_ns)
            said = said or text_of(rig)
        time.sleep(0.1)
    check(len(unsure) == 15 and "Locked" not in said, f"unsure at {len(unsure)} looks: {said}")
    check(rig.status("--wait", "60")[0] == 0, "not ready after the leader has moved")
    return said + f"\noff by up to {max(unsure) / 1e3:.0f} us, as it says\n" + text_of(rig)


@case
def step_held(rig):
    rig.leader("--step-at", "14")
    rig.anyway("--no-serve", "--ptp-max-step", "100")
    clock, _ = until(rig, "step_held", 40, after_lock=True)
    check(clock["state"] == "holding", clock["state"])
    # It is measured against a leader that is not followed.
    check(clock["offset_ns"] is None and "agreement" not in text_of(rig), clock)
    return text_of(rig)


@case
def interface_away(rig):
    rig.anyway("--no-serve")
    time.sleep(2)
    sh("ip link del net")
    until(rig, "interface_away", after_lock=True, also=("no_link",))
    return text_of(rig)


@case
def another_program(rig):
    rig.leader()
    s = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
    s.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
    s.bind(("", 319))
    rig.anyway("--no-serve")
    until(rig, "another_program", 40, level="note", after_lock=True)
    return text_of(rig)


@case
def not_allowed(rig):
    rig.leader("--traceable")
    rig.anyway(command=("ptp", "sys", "--observe", "--ptp-allowed-grandmaster", "00-1D-C1-FF-FE-00-00-77"))
    until(rig, "not_allowed")
    return text_of(rig)


def kept():
    """Whether the kernel says that this computer's clock is kept to UTC."""
    timex = ctypes.create_string_buffer(512)
    return ctypes.CDLL(None).ntp_adjtime(timex) not in (-1, 5)


def date(rig, code, *words, level="note"):
    rig.leader(*words)
    rig.anyway("--no-serve")
    clock, _ = until(rig, code, level=level, after_lock=True)
    said = text_of(rig)
    check("Ready for audio: yes" in said, said)
    return f"leader less computer: {clock['leader_minus_computer_s']} s\n{said}"


@case
def leader_1970(rig):
    return date(rig, "leader_1970", "--year-1970", "--clock-class", "248")


@case
def leader_37(rig):
    if not kept():
        return "SKIPPED: this computer's clock is not kept to UTC, so nothing is compared"
    return date(rig, "leader_37", "--off", "-37", "--traceable")


@case
def leader_36(rig):
    if not kept():
        return "SKIPPED: this computer's clock is not kept to UTC, so nothing is compared"
    return date(rig, "leader_36", "--off", "-36", "--traceable")


@case
def leader_off(rig):
    if not kept():
        return "SKIPPED: this computer's clock is not kept to UTC, so nothing is compared"
    return date(rig, "leader_off", "--off", "5", "--traceable")


@case
def utc_offset_wrong(rig):
    return date(rig, "utc_offset_wrong", "--utc", "36", "--utc-valid", "--traceable")


@case
def ptp_sys_observes(rig):
    rig.leader("--traceable", "--utc-valid")
    rig.anyway(command=("ptp", "sys", "--observe"))
    code, out, err = rig.status("--wait", "40")
    check(code == 0 and "does not set the computer's clock" in out, (code, out, err))
    _, clock = rig.look()
    check(clock["program"] == "ptp sys" and clock["system_clock"]["set_here"] is False, clock)
    check(rig.status("--for", "time-of-day")[0] == 3, "observing is never ready for the time of day")
    return out


def doctor(rig, words, *leader):
    rig.leader("--no-announce", "--no-sync", *leader)
    checkup = [rig.binary, "--interface", HERE, "--domain", str(DOMAIN), "doctor", "--seconds", "5"]
    out = subprocess.run(checkup, capture_output=True, text=True).stdout
    check(words in out, out)
    return "\n".join(line for line in out.splitlines() if words in line)


@case
def doctor_names_gptp(rig):
    return doctor(rig, "gPTP (802.1AS, as used by AVB) is heard.", "--ethernet", "1")


@case
def doctor_names_version_1(rig):
    return doctor(rig, "Only PTP version 1 is heard", "--version-1")


def by_address(rig, *words):
    rig.anyway("--no-serve", "--ptp-unicast-leader", "198.51.100.2", *words)


@case
def asked_no_answer(rig):
    rig.device()
    by_address(rig)
    until(rig, "asked_no_answer")
    return text_of(rig)


@case
def by_address_with_anyway(rig):
    rig.wired()
    pid, address = rig.device()
    rig.spawn(
        [rig.binary, "--interface", address, "--domain", str(DOMAIN), "--grandmaster", "--ptp-unicast-serve", "ptp"],
        inside=pid,
        stdout=subprocess.DEVNULL,
        stderr=subprocess.DEVNULL,
        env={**os.environ, "RUNTIME_DIRECTORY": "/nowhere"},
    )
    by_address(rig)
    code, out, err = rig.status("--wait", "40")
    check(code == 0 and "Locked. It follows" in out, (code, out, err, open("/tmp/anyway.log").read()))
    return out


@case
def asked_refused(rig):
    rig.wired()
    # A clock that only follows, and is asked to serve: it refuses.
    pid, address = rig.device()
    rig.ptp4l()
    rig.spawn(
        [rig.binary, "--interface", address, "--domain", str(DOMAIN), "--ptp-unicast-serve", "ptp"],
        inside=pid,
        stdout=subprocess.DEVNULL,
        stderr=subprocess.DEVNULL,
        env={**os.environ, "RUNTIME_DIRECTORY": "/nowhere"},
    )
    by_address(rig)
    until(rig, "asked_refused", after_lock=True, also=("asked_withdrawn",))
    return text_of(rig)


@case
def watch_tells_the_changes(rig):
    leader = rig.leader()
    rig.anyway("--no-serve")
    watch = subprocess.Popen(
        [rig.binary, "ptp", "status", "--watch"], stdout=open("/tmp/watch", "w"), stderr=subprocess.STDOUT
    )
    rig.children.append(watch)
    check(rig.status("--wait", "30")[0] == 0, "not ready")
    leader.kill()
    time.sleep(17)
    watch.send_signal(signal.SIGINT)
    code = watch.wait(5)
    out = open("/tmp/watch").read()
    for line in ["Locked. It follows", "Ready for audio.", "Not ready for audio any more.", "! No PTP clock was heard"]:
        check(line in out, f"{line!r} not in\n{out}")
    check(code == 3, code)
    return out


@case
def cannot_send_from_the_start(rig):
    rig.leader()
    shut_out("319")
    rig.anyway("--no-serve")
    until(rig, "cannot_send")
    return text_of(rig)


@case
def cannot_send_after_the_lock(rig):
    """The path delay ages though no request was ever counted as missing."""
    rig.leader()
    rig.anyway("--no-serve")
    ready(rig)
    shut_out("319")
    until(rig, "cannot_send", 10, level="note", after_lock=True)
    said = text_of(rig)
    until(rig, "delay_old", 150, after_lock=True, also=("cannot_send",))
    age = rig.look()[1]["path_delay_age_s"]
    check(age <= 135, f"found out at an age of {age} s")
    return said + f"\nstops at an age of {age} s\n" + text_of(rig)


@case
def cannot_send_and_the_way_changes(rig):
    """8 ms more from the switch to here, and no request gets out."""
    rig.leader()
    rig.anyway("--no-serve")
    ready(rig)
    time.sleep(3)
    shut_out("319")
    sh("tc qdisc add dev net-sw root netem delay 8ms")
    time.sleep(2)
    end = time.monotonic() + 40
    while time.monotonic() < end:
        code, clock = rig.look()
        check(code == 3, f"ready, {clock['leader_minus_computer_s']} s from this computer: {clock['reasons']}")
        time.sleep(0.1)
    codes = [r["code"] for r in rig.look()[1]["reasons"]]
    check("way_not_measured_since" in codes and "delay_old" not in codes, codes)
    return text_of(rig)


@case
def leads_and_cannot_send(rig):
    rig.wired()
    rig.device()
    shut_out("319, 320")
    rig.anyway()
    clock, _ = until(rig, "cannot_send")
    check(clock["state"] == "leading", clock["state"])
    return text_of(rig)


@case
def leads_as_asked_and_cannot_send_sync(rig):
    rig.wired()
    rig.device()
    shut_out("319")
    rig.anyway("--grandmaster")
    clock, _ = until(rig, "cannot_send")
    check(clock["state"] == "leading", clock["state"])
    return text_of(rig)


@case
def leads_and_the_cable_is_pulled(rig):
    rig.wired()
    rig.device()
    rig.anyway("--grandmaster")
    ready(rig)
    rig.pull_cable()
    _, took = until(rig, "no_link", 10, after_lock=True)
    return f"not ready {took} s after\n" + text_of(rig)


@case
def follows_and_the_cable_is_pulled(rig):
    rig.wired()
    rig.leader()
    rig.anyway("--no-serve")
    ready(rig)
    rig.pull_cable()
    _, took = until(rig, "no_link", 10, after_lock=True)
    return f"not ready {took} s after\n" + text_of(rig)


def led(rig, n):
    """One more network of this computer's, and its address there."""
    pid = rig.spawn(["unshare", "-n", "sleep", "600"]).pid
    own = os.readlink("/proc/self/ns/net")
    while os.readlink(f"/proc/{pid}/ns/net") == own:
        time.sleep(0.02)
    sh(f"ip link add led{n} type veth peer name far netns {pid}; nsenter -t {pid} -n ip link set far up")
    sh(f"ip addr add 203.0.113.{n * 16 + 1}/28 dev led{n}; ip link set led{n} up")
    return f"203.0.113.{n * 16 + 1}"


def leads_and_asks(rig, stdin):
    """Home's good clock goes and a worse one comes, 5 s off: what somebody who
    looks later is told, also of a network whose cable was out meanwhile."""
    rig.wired("led1", "led2", "led3")
    networks = [led(rig, 1), led(rig, 2)]
    late = "203.0.113.49"
    good = rig.leader("--traceable")
    words = [rig.binary, "--interface", HERE, "--domain", str(DOMAIN), "--no-serve", "ptp"]
    for address in [*networks, late]:
        words += ["--lead-on", address]

    def start():
        rig.log = open("/tmp/anyway.log", "a")
        return rig.spawn(words, stdin=stdin, stdout=rig.log, stderr=rig.log)

    def wait(what, so, seconds=60):
        end = time.monotonic() + seconds
        while time.monotonic() < end:
            clock = rig.look()[1]
            if clock and so(clock):
                return clock
            time.sleep(0.2)
        said = [line for line in open("/tmp/anyway.log") if not line.startswith("PTP locked")]
        check(False, f"{what}: {clock}\n{str().join(said)}")

    def states(clock):
        return [network["state"] for network in clock["leads"]]

    ours = start()
    clock = wait("given", lambda c: states(c) == ["giving", "giving", "missing"])
    check(clock["questions"] == [], clock)
    good.kill()
    wait("held", lambda c: states(c)[:2] == ["holding", "holding"])
    rig.leader("--off", "5", "--clock-class", "248", clock=2)
    clock = wait("asked", lambda c: c["questions"] and c["questions"][0]["networks"] == networks)
    asked = clock["questions"][0]
    check((asked["code"], asked["doubt"], asked["networks"]) == ("jump", "worse", networks), asked)
    check(abs(asked["jump_ns"] - 5e9) < 1e8 and asked["without_time"] == [], asked)
    # One cable is out for a moment, and the third network's interface comes.
    sh("ip link set led2 down")
    rig.cable("led2", False)
    wait("no cable", lambda c: states(c)[1] == "looking")
    sh("ip link set led2 up")
    rig.cable("led2", True)
    check(led(rig, 3) == late, late)
    none = [networks[1], late]
    clock = wait("they wait", lambda c: c["questions"] and c["questions"][0]["without_time"] == none)
    check([network["gets_time"] for network in clock["leads"]] == [True, False, False], clock)
    check(clock["questions"][0]["since_s"] >= 5, clock)
    text = text_of(rig)
    lines = [line.split() for line in text.splitlines()]
    for address in none:
        check([address, *"gets no time from this computer until somebody answers".split()] in lines, text)
    check(f"gives no time at {', '.join(none)}." in text, text)
    log = open("/tmp/anyway.log").read()
    check(log.count(f"gives no time at {', '.join(none)}.") == 1, log)
    _, metrics, _ = rig.status("--metrics")
    check(f'network="{late}"}} 0' in metrics and 'code="jump"' in metrics, metrics)
    return ours, start, wait, states, text


@case
def leads_and_asks_a_closed_input(rig):
    ours, start, wait, states, text = leads_and_asks(rig, subprocess.DEVNULL)
    check("start it again: that counts as yes" in text and "--lead-unattended" in text, text)
    ours.terminate()
    ours.wait()
    start()
    clock = wait("a restart is a yes", lambda c: states(c) == ["giving"] * 3, 90)
    check(clock["questions"] == [], clock)
    return text


@case
def leads_and_asks_a_terminal(rig):
    ours, _, wait, states, text = leads_and_asks(rig, subprocess.PIPE)
    check("type yes or no where" in text and "closed" not in text, text)
    ours.stdin.write(b"yes\n")
    ours.stdin.flush()
    clock = wait("yes", lambda c: states(c) == ["giving"] * 3)
    check(clock["questions"] == [], clock)
    return text


@case
def clock_killed(rig):
    rig.leader()
    clock = rig.anyway("--no-serve")
    ready(rig)
    clock.kill()
    # Not yet waited for: it is there as a dead process still.
    os.waitid(os.P_PID, clock.pid, os.WEXITED | os.WNOWAIT)
    check(rig.status()[0] == 1, "ready, and it is dead")
    clock.wait()
    check(rig.status()[0] == 1, "ready, and it is gone")
    code, out, err = rig.status("--wait", "1")
    check(code == 1, (code, out, err))
    return out + err


@case
def syncs_stop_at_a_slow_stated_interval(rig):
    said = ""
    for stated in ["127", "1"]:
        leader = rig.leader("--sync-log", stated, "--sync-until", "20")
        began = time.monotonic()
        clock = rig.anyway("--no-serve")
        ready(rig)
        while rig.status()[0] == 0:
            check(time.monotonic() - began < 20 + 4.5, "ready 4.5 s after the last Sync")
            time.sleep(0.1)
        said += f"stated 2^{stated} s, 8 a second: not ready {time.monotonic() - began - 20:.1f} s after the last Sync\n"
        for child in [clock, leader]:
            child.kill()
            child.wait()
    return said


@case
def a_strangers_peer_delay_is_not_the_leaders(rig):
    rig.leader("--no-delay")
    rig.leader("--no-announce", "--no-sync", "--peers", "--peers-domain", "111", clock=7)
    rig.anyway("--no-serve")
    until(rig, "delay_unanswered")
    end = time.monotonic() + 10
    while time.monotonic() < end:
        found = stops(rig.look()[1])
        check(found == ["delay_unanswered"], found)
        time.sleep(0.2)
    return text_of(rig)


@case
def a_neighbours_peer_delay_is_only_a_hint(rig):
    rig.leader("--no-delay")
    rig.leader("--no-announce", "--no-sync", "--peers", clock=7)
    rig.anyway("--no-serve")
    until(rig, "delay_way_may_differ", also=("delay_unanswered",))
    return text_of(rig)


@case
def sync_no_follow_up(rig):
    rig.leader("--no-follow-up")
    rig.anyway("--no-serve")
    until(rig, "sync_no_follow_up")
    return text_of(rig)


@case
def heard_not_followed(rig):
    rig.leader("--steps", "255")
    rig.anyway("--no-serve")
    until(rig, "heard_not_followed", 40)
    return text_of(rig)


@case
def the_folder_goes(rig):
    rig.leader()
    rig.anyway("--no-serve")
    ready(rig)
    sh("rm -r /run/anyway")
    time.sleep(2)
    check(rig.status()[0] == 0, "gone from sight with its folder")
    # A folder it may not use: said once, and once when that is over.
    sh("chmod 777 /run/anyway")
    time.sleep(4)
    log = open("/tmp/anyway.log").read()
    check(log.count("does not show this clock") == 1, log)
    sh("chmod 755 /run/anyway")
    time.sleep(2)
    log = open("/tmp/anyway.log").read()
    check(log.count("shows this clock again") == 1 and rig.status()[0] == 0, log)
    return "\n".join(line for line in log.splitlines() if "ptp status" in line)


@case
def a_units_own_folder_is_seen(rig):
    os.makedirs("/run/anyway/a-unit", mode=0o755)
    rig.leader()
    rig.anyway("--no-serve", prefix=("env", "RUNTIME_DIRECTORY=/run/anyway/a-unit"))
    ready(rig)
    check(os.listdir("/run/anyway") == ["a-unit"], os.listdir("/run/anyway"))
    return text_of(rig)


# A system clock that one process believes it has: `ptp sys` steers that, and
# nothing reaches the kernel's. It runs by the counter that nothing steers.
PRETENDED_CLOCK = """
#define _GNU_SOURCE
#include <dlfcn.h>
#include <errno.h>
#include <stdlib.h>
#include <sys/socket.h>
#include <sys/timex.h>
#include <time.h>
typedef long long ns;
static ns added, since;
static double rate;
static long freq;
static int steered;
static int real_time(clockid_t c, struct timespec *t) {
    static int (*real)(clockid_t, struct timespec *);
    if (!real) real = dlsym(RTLD_NEXT, "clock_gettime");
    return real(c, t);
}
static ns raw(void) {
    struct timespec t;
    real_time(CLOCK_MONOTONIC_RAW, &t);
    return t.tv_sec * 1000000000LL + t.tv_nsec;
}
int clock_gettime(clockid_t c, struct timespec *t) {
    int r = real_time(c, t);
    if (!r && c == CLOCK_REALTIME) {
        static ns base;
        if (!base) base = t->tv_sec * 1000000000LL + t->tv_nsec - raw();
        ns n = base + raw() + added;
        if (steered) n += (ns)((raw() - since) * rate);
        t->tv_sec = n / 1000000000;
        t->tv_nsec = n % 1000000000;
    }
    return r;
}
static int look(struct timex *t) {
    static int (*real)(clockid_t, struct timex *);
    if (!real) real = dlsym(RTLD_NEXT, "clock_adjtime");
    struct timex now = {0};
    real(CLOCK_REALTIME, &now);
    *t = now;
    if (steered) t->freq = freq;
    if (getenv("PRETEND_UNKEPT")) {
        t->status |= STA_UNSYNC;
        return TIME_ERROR;
    }
    t->status &= ~STA_UNSYNC;
    return TIME_OK;
}
int clock_adjtime(clockid_t c, struct timex *t) {
    (void)c;
    if (t->modes & ADJ_SETOFFSET)
        added += t->time.tv_sec * 1000000000LL + t->time.tv_usec * ((t->modes & ADJ_NANO) ? 1 : 1000);
    if (t->modes & ADJ_FREQUENCY) {
        static long first;
        struct timex was;
        long wanted = t->freq;
        look(&was);
        ns now = raw();
        if (steered) added += (ns)((now - since) * rate);
        else first = was.freq;
        since = now;
        rate = (wanted - first) / 65536.0 * 1e-6;
        freq = wanted;
        steered = 1;
    }
    return look(t);
}
/* The kernel stamps by its own clock, not by this one: the program stamps. */
int setsockopt(int s, int level, int name, const void *value, socklen_t size) {
    static int (*real)(int, int, int, const void *, socklen_t);
    if (!real) real = dlsym(RTLD_NEXT, "setsockopt");
    int stamps = name == SO_TIMESTAMP || name == SO_TIMESTAMPNS || name == SO_TIMESTAMPING;
    if (level == SOL_SOCKET && stamps) {
        errno = ENOPROTOOPT;
        return -1;
    }
    return real(s, level, name, value, size);
}
int ntp_adjtime(struct timex *t) { return look(t); }
int adjtimex(struct timex *t) { return look(t); }
"""


def ptp_sys(rig, *env):
    """`ptp sys` that steers, with process numbers of its own, so that it does
    not see the program that keeps this computer's clock."""
    os.makedirs("/tmp/pretended")
    with open("/tmp/pretended/clock.c", "w") as f:
        f.write(PRETENDED_CLOCK)
    sh("cc -shared -fPIC -o /tmp/pretended/clock.so /tmp/pretended/clock.c -ldl")
    apart = ("setpriv", "--pdeathsig", "KILL", "unshare", "-p", "-f", "--mount-proc", "--kill-child")
    rig.anyway(prefix=(*apart, "env", "LD_PRELOAD=/tmp/pretended/clock.so", *env), command=("ptp", "sys"))


RIGHT = ("--traceable", "--utc-valid")
SETTLING = {"time_settling", "time_not_settled"}


def settled(rig, notes):
    """Waits for "ready for the time of day" with these notes and no other. On
    a busy computer, with the program's own stamps, the clock may never be held
    close enough: then that has to be the only thing said to stop it, or that
    messages are held up (`leader_moves`), which is so there."""
    code, said, _ = rig.status("--wait", "300")
    ready, found = for_the_time_of_day(rig)
    log = open("/tmp/anyway.log").read()[-1500:]
    held_up = SETTLING | {"leader_moves"}
    if code == 3 and ready == "no" and set(found) & held_up:
        check({c: l for c, l in found.items() if c not in held_up} == notes, f"{found}\n{said}\n{log}")
        return "NOT SETTLED in 300 s, and nothing else speaks against it\n" + said
    check(code == 0 and (ready, found) == ("yes", notes), f"{code} {ready} {found}\n{said}\n{log}")
    return said


def for_the_time_of_day(rig):
    _, clock = rig.look()
    return clock["ready"]["time_of_day"], {r["code"]: r["level_time_of_day"] for r in clock["reasons"]}


@case
def sys_steers(rig):
    rig.leader(*RIGHT)
    ptp_sys(rig)
    return settled(rig, {})


@case
def sys_date_not_checked(rig):
    """A right leader, on a computer that did not know the time."""
    rig.leader(*RIGHT)
    ptp_sys(rig, "PRETEND_UNKEPT=1")
    said = settled(rig, {"date_not_checked": "note"})
    check("NOT SETTLED" in said or "on the leader's word alone" in said, said)
    check("date was not checked" in said, said)
    return said


@case
def sys_date_not_checked_and_37_s_off(rig):
    rig.leader("--off", "-37", *RIGHT)
    ptp_sys(rig, "PRETEND_UNKEPT=1")
    code, said, _ = rig.status("--wait", "110")
    check(code == 3 and for_the_time_of_day(rig)[1].get("date_not_checked") == "stops", (code, said))
    return said


@case
def sys_leader_37(rig):
    rig.leader("--off", "-37", *RIGHT)
    ptp_sys(rig)
    code, said, _ = rig.status("--wait", "60")
    check(code == 3 and for_the_time_of_day(rig)[1].get("leader_37") == "stops", (code, said))
    return said


def after_a_wrong_leader(rig, *words):
    """The first leader is refused, and nothing is set by it; the second is
    right, and is not blamed for the first."""
    first = rig.leader(*words)
    ptp_sys(rig)
    time.sleep(12)
    before = text_of(rig)
    first.kill()
    first.wait()
    rig.leader(*RIGHT, clock=2)
    said = settled(rig, {})
    return f"{before}\n--- the right leader now\n{said}"


@case
def sys_a_wrong_leader_then_a_right_one(rig):
    return after_a_wrong_leader(rig, "--off", "-37")


@case
def sys_a_leader_of_1970_then_a_right_one(rig):
    return after_a_wrong_leader(rig, "--year-1970", "--clock-class", "248")


# --------------------------------------------------------------------- the runs


def inside(name, binary):
    rig = Rig(binary)
    try:
        print(CASES[name](rig))
        return 0
    except Wrong as wrong:
        print(f"WRONG: {wrong}")
        return 1
    finally:
        rig.close()


def main():
    if sys.argv[1:2] == ["--leader"]:
        return leader(leader_options(sys.argv[2:]))
    p = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    p.add_argument("--binary", default="target/debug/anyway")
    p.add_argument("--jobs", type=int, default=6)
    p.add_argument("--inside", help=argparse.SUPPRESS)
    p.add_argument("cases", nargs="*", metavar="CASE")
    o = p.parse_args()
    binary = os.path.abspath(o.binary)
    if o.inside:
        return inside(o.inside, binary)
    unknown = [name for name in o.cases if name not in CASES]
    if unknown:
        p.error(f"no such case: {', '.join(unknown)}; there are {', '.join(CASES)}")
    waiting = o.cases or list(CASES)
    print(f"ptp-status-lab: {len(waiting)} cases, {o.jobs} at once")
    running, wrong = {}, []
    while waiting or running:
        while waiting and len(running) < o.jobs:
            name = waiting.pop(0)
            out = tempfile.TemporaryFile("w+")
            words = ["unshare", "-nm" if os.geteuid() == 0 else "-Urnm", sys.executable, "-I", os.path.abspath(__file__)]
            words += ["--binary", binary, "--inside", name]
            running[name] = (subprocess.Popen(words, stdout=out, stderr=out), out, time.monotonic())
        for name, (child, out, began) in list(running.items()):
            if child.poll() is None and time.monotonic() - began < 400:
                continue
            child.kill()
            del running[name]
            out.seek(0)
            good = child.wait() == 0
            print(f"\n== {name}: {'ok' if good else 'WRONG'} ({time.monotonic() - began:.0f} s)\n{out.read().strip()}", flush=True)
            if not good:
                wrong.append(name)
        time.sleep(0.1)
    print(f"\nptp-status-lab: {'all as expected' if not wrong else 'WRONG: ' + ', '.join(wrong)}")
    return 1 if wrong else 0


if __name__ == "__main__":
    sys.exit(main())
