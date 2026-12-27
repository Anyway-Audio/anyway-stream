#!/usr/bin/env python3
# SPDX-License-Identifier: AGPL-3.0-or-later
# Copyright (C) 2026 Chase Fiore
"""The keep-alive of unicast streams (AES67-2023 6.3) between real programs,
in network namespaces of their own: receivers killed, closed, restarted, cut
off, firewalled, moved and forged. Nothing leaves the namespaces.

    unshare -Urnm --pid --fork --mount-proc python3 scripts/keepalive-lab.py \\
        target/release/anyway [SCENARIO ...]

Beside `anyway` stands examples/unicast_sends (cargo build --release -p
anyway-stream --example unicast_sends), for many streams of one program.

Needs ip, nft, tc with sch_netem, and python3. Every scenario has two
computers on a switch of its own; they run side by side, in about 12 minutes.
Prints one line for each and ends with 1 when one failed.
"""

import os
import re
import signal
import socket
import struct
import subprocess
import sys
import tempfile
import threading
import time
import traceback

ANYWAY = os.path.abspath(sys.argv[1])
SENDER, RECEIVER = "192.0.2.1", "192.0.2.2"


def sh(command, check=True):
    return subprocess.run(
        ["sh", "-ec", command], check=check, capture_output=True, text=True
    ).stdout


class Program:
    """A program in a namespace, its lines kept with when they came."""

    def __init__(self, ns, *args):
        self.lines = []
        self.began = time.monotonic()
        self.process = subprocess.Popen(
            ["ip", "netns", "exec", ns, *args],
            stdout=subprocess.PIPE,
            stderr=subprocess.STDOUT,
            text=True,
            bufsize=1,
        )
        threading.Thread(target=self._read, daemon=True).start()

    def _read(self):
        for line in self.process.stdout:
            self.lines.append((time.monotonic(), line.rstrip()))

    def wait_for(self, text, most, since=None):
        """Seconds from `since` (now) until a line has `text`; None: never."""
        since = time.monotonic() if since is None else since
        while time.monotonic() - since < most:
            for at, line in list(self.lines):
                if at >= since and re.search(text, line):
                    return round(at - since, 1)
            time.sleep(0.05)
        return None

    def said(self, text):
        return any(re.search(text, line) for _, line in self.lines)

    def end(self, how=signal.SIGTERM):
        self.process.send_signal(how)
        self.process.wait(10)


class Lab:
    def __init__(self, name, ping=True, routed=False):
        self.a, self.b, self.sw = (f"{name}-{x}" for x in ("a", "b", "sw"))
        self.name = name
        self.to = "198.51.100.2" if routed else RECEIVER
        self.dir = tempfile.mkdtemp()
        self.sdp = os.path.join(self.dir, "stream.sdp")
        self.programs = []
        for ns in (self.a, self.b, self.sw):
            sh(f"ip netns add {ns}; ip -n {ns} link set lo up")
        if not routed:
            sh(f"ip -n {self.sw} link add sw0 type bridge; ip -n {self.sw} link set sw0 up")
        for ns, port, address in ((self.a, "pa", SENDER), (self.b, "pb", self.to)):
            sh(
                f"ip link add eth0 netns {ns} type veth peer name {port} netns {self.sw};"
                f"ip -n {ns} addr add {address}/24 dev eth0; ip -n {ns} link set eth0 up"
            )
            if routed:
                router = address.rsplit(".", 1)[0] + ".254"
                sh(
                    f"ip -n {self.sw} addr add {router}/24 dev {port};"
                    f"ip -n {self.sw} link set {port} up;"
                    f"ip -n {ns} route add default via {router}"
                )
            else:
                sh(f"ip -n {self.sw} link set {port} master sw0 up")
        if routed:
            self.on(self.sw, "sysctl -qw net.ipv4.ip_forward=1")
        # A new namespace lets nobody ping: "1 0".
        if ping:
            self.on(self.a, 'sysctl -qw net.ipv4.ping_group_range="0 0"')

    def on(self, ns, command):
        return sh(f"ip netns exec {ns} sh -ec '{command}'")

    def send(self, *more, before=(), sdp=None):
        program = Program(
            self.a, ANYWAY, *before, "--interface", SENDER, "send", "--free-run",
            "--dest", self.to, "--sdp-out", sdp or self.sdp, *more,
        )
        self.programs.append(program)
        while not os.path.exists(sdp or self.sdp):
            assert program.process.poll() is None, program.lines
            time.sleep(0.05)
        return program

    def receive(self, *more, sdp=None):
        program = Program(
            self.b, ANYWAY, "--interface", self.to, "receive", "--sdp", sdp or self.sdp, *more
        )
        self.programs.append(program)
        return program

    def rate(self, seconds=4):
        """Packets a second that leave the sender's machine."""

        def count():
            return int(self.on(self.a, "cat /sys/class/net/eth0/statistics/tx_packets"))

        before, at = count(), time.monotonic()
        time.sleep(seconds)
        return (count() - before) / (time.monotonic() - at)

    def sink(self, port=5004):
        """Another program that receives there and says nothing of it."""
        program = Program(
            self.b, sys.executable, "-c",
            "import socket\ns = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)\n"
            f"s.bind(('', {port}))\nwhile True: s.recv(2000)",
        )
        self.programs.append(program)
        return program

    def rates(self, seconds, step=10):
        return [round(self.rate(step)) for _ in range(seconds // step)]

    def silence(self, ns):
        """A firewall that drops everything the machine sends but ARP."""
        self.on(ns, 'nft "add table ip w; add chain ip w o { type filter hook output priority 0; '
                'policy drop; }"')

    def end(self):
        for program in self.programs:
            if program.process.poll() is None:
                program.end(signal.SIGKILL)


STOPPED = "^Stopped: "
AGAIN = "Sending again"


def stopped(send, most, why=""):
    after = send.wait_for(STOPPED + why, most)
    assert after is not None, f"not stopped ({why}) in {most} s"
    return after


def quiet(lab):
    rate = lab.rate()
    assert rate < 25, f"{rate:.0f} packets/s while stopped"
    return rate


def flows(lab):
    rate = lab.rate()
    assert 900 < rate < 1100, f"{rate:.0f} packets/s while sending"


def never(send, seconds):
    after = send.wait_for(STOPPED, seconds)
    assert after is None, f"stopped after {after} s: {send.lines[-3:]}"


def killed(lab):
    send, receive = lab.send(), lab.receive()
    assert send.wait_for("receiver at .* reports", 10) is not None
    never(send, 20)
    receive.end(signal.SIGKILL)
    after = stopped(send, 60)
    rate = quiet(lab)
    time.sleep(20)
    lab.receive()
    back = send.wait_for(AGAIN, 15)
    assert back is not None, "not sent again"
    flows(lab)
    return f"stopped after {after} s, {rate:.1f} packets/s then, back in {back} s"


def closed(lab):
    # Reports are marked as the stream is (AES67-2023 6.2), both ways.
    for ns in (lab.a, lab.b):
        lab.on(
            ns,
            'nft "add table ip m; add chain ip m i { type filter hook input priority 0; }; '
            "add rule ip m i udp length 40-200 ip dscp af41 counter comment marked; "
            'add rule ip m i udp length 40-200 ip dscp != af41 counter comment other"',
        )
    send, receive = lab.send(), lab.receive()
    time.sleep(10)
    for ns in (lab.a, lab.b):
        counts = dict(
            reversed(m) for m in re.findall(
                r'packets (\d+) bytes \d+ comment "(\w+)"', lab.on(ns, "nft list table ip m")
            )
        )
        assert int(counts["marked"]) >= 2 and counts["other"] == "0", counts
    receive.end()
    after = stopped(send, 15, "the receiver at .* said goodbye")
    quiet(lab)
    lab.receive()
    back = send.wait_for(AGAIN, 10)
    assert back is not None, "not sent again"
    return f"stopped after {after} s, back in {back} s"


def restarted(lab):
    send = lab.send()
    for _ in range(24):
        receive = lab.receive()
        time.sleep(6)
        receive.end()
    lab.receive()
    never(send, 60)
    flows(lab)
    assert not send.said(STOPPED), "stopped at a restart"
    assert not send.said("sends no reports"), "a report was missed"
    return "24 restarts, never stopped"


def cut(lab):
    send = lab.send()
    lab.receive()
    time.sleep(10)
    sh(f"ip -n {lab.sw} link set pb down")
    after = stopped(send, 60)
    quiet(lab)
    time.sleep(60)
    sh(f"ip -n {lab.sw} link set pb up")
    back = send.wait_for(AGAIN, 20)
    assert back is not None, "not sent again"
    flows(lab)
    never(send, 60)
    return f"a cut in the network: stopped after {after} s, back in {back} s"


def own_cut(lab):
    send = lab.send()
    lab.receive()
    time.sleep(10)
    sh(f"ip -n {lab.sw} link set pa down")
    time.sleep(90)
    sh(f"ip -n {lab.sw} link set pa up")
    never(send, 60)
    flows(lab)
    return "the sender's own cable out for 90 s: never stopped"


def others(lab):
    """A receiver that sends no RTCP, as other makers' do."""
    send, receive = lab.send(), lab.receive("--rtcp", "off")
    assert send.wait_for("machine at .* answers", 20) is not None
    never(send, 60)
    receive.end(signal.SIGKILL)
    after = stopped(send, 60, "nothing receives on that port")
    quiet(lab)
    lab.receive("--rtcp", "off")
    back = send.wait_for(AGAIN, 25)
    assert back is not None, "not sent again"
    flows(lab)
    sh(f"ip -n {lab.b} link set eth0 down")
    gone = stopped(send, 60)
    return f"program killed: {after} s, back in {back} s; machine gone: {gone} s"


def nobody(lab):
    sh(f"ip -n {lab.b} addr del {lab.to}/24 dev eth0")
    send = lab.send()
    after = stopped(send, 60, "nobody on the network has the address")
    rate = quiet(lab)
    time.sleep(10)
    # A machine that answers nothing but ARP comes.
    lab.silence(lab.b)
    sh(f"ip -n {lab.b} addr add {lab.to}/24 dev eth0")
    back = send.wait_for(AGAIN, 15)
    assert back is not None, "not sent again"
    flows(lab)
    return f"stopped after {after} s, {rate:.1f} packets/s then, back in {back} s"


def walled(lab):
    lab.silence(lab.b)
    send = lab.send()
    lab.receive()
    said = send.wait_for("^Nothing heard from the receiver", 30)
    assert said is not None, "no warning"
    never(send, 240)
    flows(lab)
    return f"warned after {said} s, never stopped in 4 minutes"


def walled_strict(lab):
    lab.silence(lab.b)
    send = lab.send(before=("--conformance", "anyway,aes67=strict,aes67.no-ptp=on"))
    lab.receive()
    after = stopped(send, 60, "nothing was ever heard")
    quiet(lab)
    lab.on(lab.b, "nft delete table ip w")
    back = send.wait_for(AGAIN, 15)
    assert back is not None, "not sent again"
    return f"stopped after {after} s, back in {back} s once it is let through"


def walled_later(lab):
    """ARP still shows the machine: the stream goes on, with the warning."""
    send = lab.send()
    lab.receive()
    time.sleep(20)
    lab.silence(lab.b)
    said = send.wait_for("^Nothing heard from the receiver", 70)
    assert said is not None, "no warning"
    never(send, 240)
    flows(lab)
    return f"warned after {said} s, never stopped"


def walled_later_routed(lab):
    """Behind a router nothing shows it any more: stopped, and it says how."""
    send = lab.send()
    lab.receive()
    time.sleep(20)
    lab.silence(lab.b)
    after = stopped(send, 60, ".* goes on when it is heard .*--keep-alive watch")
    never_again(send, 120)
    lab.on(lab.b, "nft delete table ip w")
    back = send.wait_for(AGAIN, 15)
    assert back is not None, "not sent again"
    flows(lab)
    return f"stopped after {after} s, back in {back} s once it is let through"


def never_again(send, seconds):
    after = send.wait_for(AGAIN, seconds)
    assert after is None, f"sent again after {after} s"


def eight(lab, reports, how, apart=False):
    """Eight streams to one machine, whose refusals they share: none is sent
    to for long once all receivers have ended."""
    # Linux's own limit: one a second for each address.
    lab.on(lab.b, "sysctl -qw net.ipv4.icmp_ratelimit=1000")
    more = () if reports else ("--rtcp", "off")
    names = [f"{lab.dir}/{n}.sdp" for n in range(8)]
    if apart:
        for n, name in enumerate(names):
            lab.send("--port", str(5004 + 2 * n), "--name", f"s{n}", sdp=name)
    else:
        lab.programs.append(Program(
            lab.a, os.path.join(os.path.dirname(ANYWAY), "examples", "unicast_sends"),
            SENDER, lab.to, "8", lab.dir,
        ))
        while not all(os.path.exists(name) for name in names):
            time.sleep(0.05)
    receivers = [lab.receive(*more, sdp=name) for name in names]
    time.sleep(25)
    before = lab.rate(5)
    assert before > 7500, f"{before:.0f} packets/s before"
    for receiver in receivers:
        receiver.process.send_signal(how)
    rates = lab.rates(300)
    head, sent = [
        l.split() for l in lab.on(lab.b, "cat /proc/net/snmp").splitlines() if l.startswith("Icmp:")
    ]
    refusals = sent[head.index("OutDestUnreachs")]
    # The refusals fall to the streams by chance, one a second for all: the
    # last of eight that go by them alone may take more than 60 s. One that
    # started on trial may be on for a second.
    most = 200 if apart else 60
    after = sum(rates[9:]) / len(rates[9:])
    assert after < most, f"{after:.0f} packets/s: {rates}"
    lab.receive(*more, sdp=names[3])
    since = time.monotonic()
    while lab.rate(1) < 800:
        assert time.monotonic() - since < 330, "the one opened again is not sent to"
    back = time.monotonic() - since
    return f"{after:.0f} packets/s from 90 to 300 s ({rates}), {refusals} refusals; one opened again: back in {back:.0f} s"


def eight_closed(lab):
    return eight(lab, True, signal.SIGTERM)


def eight_killed(lab):
    return eight(lab, True, signal.SIGKILL)


def eight_others_killed(lab):
    return eight(lab, False, signal.SIGKILL)


def eight_closed_apart(lab):
    return eight(lab, True, signal.SIGTERM, apart=True)


def eight_others_killed_apart(lab):
    return eight(lab, False, signal.SIGKILL, apart=True)


def closed_then_off(lab, ping=True):
    if not ping:
        lab.on(lab.b, "sysctl -qw net.ipv4.icmp_echo_ignore_all=1")
    send, receive = lab.send(), lab.receive()
    assert send.wait_for("reports", 10) is not None
    time.sleep(8)
    receive.end()
    after = stopped(send, 15)
    time.sleep(14)
    sh(f"ip -n {lab.sw} link set pb down")
    rates = lab.rates(240)
    assert max(rates) < 25, rates
    return f"closed: stopped after {after} s; then switched off: at most {max(rates)} packets/s"


def closed_then_off_silent(lab):
    """No pings on the own network: only ARP shows the machine, and is late to
    forget it. One wrong trial, no more."""
    lab.on(lab.b, "sysctl -qw net.ipv4.icmp_echo_ignore_all=1")
    send, receive = lab.send(), lab.receive()
    assert send.wait_for("reports", 10) is not None
    time.sleep(8)
    receive.end()
    stopped(send, 15)
    time.sleep(14)
    sh(f"ip -n {lab.sw} link set pb down")
    rates = lab.rates(300)
    on = [n for n, rate in enumerate(rates) if rate > 25]
    assert len(on) <= 7 and max(rates[12:]) < 25, rates
    return f"sent to for {len(on) * 10} s at most, by mistake: {rates}"


def late(lab, *more):
    """A receiver without reports opens a minute after the send."""
    send = lab.send(*more)
    after = stopped(send, 60, "nothing receives on that port")
    time.sleep(max(0, 60 - (time.monotonic() - send.began)))
    lab.receive("--rtcp", "off")
    back = send.wait_for(AGAIN, 120)
    assert back is not None, "never sent again"
    never(send, 90)
    flows(lab)
    return f"stopped after {after} s, back {back} s after the receiver opened"


def noping_late(lab):
    return late(lab)


def noping_target(lab):
    lab.on(lab.b, "sysctl -qw net.ipv4.icmp_echo_ignore_all=1")
    return late(lab)


def off_late(lab):
    return late(lab, "--rtcp", "off")


def off_restart(lab):
    send = lab.send("--rtcp", "off")
    receive = lab.receive("--rtcp", "off")
    time.sleep(15)
    receive.end(signal.SIGKILL)
    time.sleep(40)
    lab.receive("--rtcp", "off")
    assert send.said(STOPPED), "not stopped"
    back = send.wait_for(AGAIN, 60)
    assert back is not None, "never sent again"
    never(send, 90)
    flows(lab)
    return f"away for 40 s: back in {back} s"


def off_cable(lab):
    send = lab.send("--rtcp", "off")
    lab.receive("--rtcp", "off")
    time.sleep(15)
    sh(f"ip -n {lab.sw} link set pb down")
    after = stopped(send, 60)
    time.sleep(20)
    sh(f"ip -n {lab.sw} link set pb up")
    back = send.wait_for(AGAIN, 60)
    assert back is not None, "never sent again"
    never(send, 90)
    flows(lab)
    return f"stopped after {after} s, back {back} s after the cable"


def many(lab, count):
    """All ports open all along; one cable fault stops them all."""
    lab.programs.append(Program(
        lab.a, os.path.join(os.path.dirname(ANYWAY), "examples", "unicast_sends"),
        SENDER, lab.to, str(count), lab.dir,
    ))
    lab.programs.append(Program(
        lab.b, sys.executable, "-c",
        "import select, socket\nall = []\n"
        f"for n in range({count}):\n"
        "    s = socket.socket(socket.AF_INET, socket.SOCK_DGRAM); s.setblocking(False)\n"
        "    s.bind((chr(48) + '.0.0.0', 5004 + 2 * n)); all.append(s)\n"
        "while True:\n"
        "    for s in select.select(all, [], [])[0]: s.recv(2000)",
    ))
    time.sleep(20)
    whole = lab.rate(5)
    assert whole > 900 * count, f"{whole:.0f} packets/s"
    sh(f"ip -n {lab.sw} link set pb down")
    time.sleep(90)
    assert lab.rate(5) < 25 + 2 * count, "not stopped"
    sh(f"ip -n {lab.sw} link set pb up")
    began = time.monotonic()
    while lab.rate(1) < 900 * count:
        assert time.monotonic() - began < 60, "not all are sent to again"
    back = time.monotonic() - began
    rates = lab.rates(60)
    assert min(rates) > 900 * count, rates
    return f"all {count} back within {back:.0f} s of the cable"


def sixteen_cable(lab):
    return many(lab, 16)


def one_of_sixteen_restarts(lab, every=35):
    """Sixteen streams, no reports: one receiver is started again now and
    then, and no stream stops for it."""
    lab.on(lab.b, "sysctl -qw net.ipv4.icmp_ratelimit=1000")
    send = Program(
        lab.a, os.path.join(os.path.dirname(ANYWAY), "examples", "unicast_sends"),
        SENDER, lab.to, "16", lab.dir,
    )
    lab.programs.append(send)
    sinks = [lab.sink(5004 + 2 * n) for n in range(16)]
    time.sleep(20)
    for _ in range(10):
        sinks[0].end(signal.SIGKILL)
        time.sleep(2)
        sinks[0] = lab.sink()
        time.sleep(every - 2)
    stops = [line for _, line in send.lines if "stopped" in line]
    assert not stops, stops
    return f"started again 10 times, every {every} s: never stopped"


def one_of_sixteen_restarts_slower(lab):
    return one_of_sixteen_restarts(lab, 60)


def closed_then_off_routed(lab):
    return closed_then_off(lab)


def closed_then_off_routed_no_ping(lab):
    return closed_then_off(lab, ping=False)


def gone_routed(lab):
    send = lab.send()
    lab.receive("--rtcp", "off")
    time.sleep(20)
    sh(f"ip -n {lab.sw} link set pb down")
    after = stopped(send, 60)
    rates = lab.rates(120)
    assert max(rates) < 25, rates
    return f"stopped after {after} s, then at most {max(rates)} packets/s"


def overlap(lab):
    """The second receiver opens before the first closes, as Route has it."""
    send, first = lab.send(), lab.receive()
    assert send.wait_for("reports", 10) is not None
    second = lab.receive()
    time.sleep(4)
    first.end()
    never(send, 90)
    flows(lab)
    second.end()
    after = stopped(send, 15, "the receiver at .* said goodbye")
    return f"never stopped; its own goodbye heard: stopped {after} s after it"


def successor(lab, how, start):
    send, first = lab.send(), lab.receive()
    assert send.wait_for("reports", 10) is not None
    time.sleep(5)
    first.end(how)
    start()
    began, silent = time.monotonic(), 0
    while time.monotonic() - began < 150:
        silent += lab.rate(1) < 500
    flows(lab)
    assert silent <= 20, f"silent for {silent} s"
    return f"silent for {silent} s in all"


def to_old(lab):
    return successor(lab, signal.SIGTERM, lambda: lab.receive("--rtcp", "off"))


def to_other(lab):
    return successor(lab, signal.SIGTERM, lab.sink)


def to_other_late(lab):
    return successor(lab, signal.SIGTERM, lambda: (time.sleep(3), lab.sink()))


def crash_to_old(lab):
    return successor(lab, signal.SIGKILL, lambda: lab.receive("--rtcp", "off"))


def port_beside(lab):
    """A second stream is sent to the port the first one's reports use."""
    send, _ = lab.send(), lab.receive()
    assert send.wait_for("reports", 10) is not None
    second = lab.send("--port", "5005", "--name", "beside", sdp=lab.sdp + "2")
    receive = lab.receive(sdp=lab.sdp + "2")
    never(send, 200)
    assert not second.said(STOPPED), second.lines[-3:]
    assert send.said("reports") and not send.said("sends no reports"), "reports lost"
    receive.end()
    lost = [l for _, l in receive.lines if "lost" in l][-1]
    return f"never stopped, both report ({re.search('[0-9]+ lost', lost).group()} by the second)"


def static_arp(lab):
    """The address is entered by hand on the right card, and asked for in vain
    on another card in the same network."""
    mac = lab.on(lab.b, "cat /sys/class/net/eth0/address").strip()
    sh(
        f"ip -n {lab.a} neigh replace {lab.to} lladdr {mac} dev eth0 nud permanent;"
        f"ip -n {lab.a} link add eth1 type dummy;"
        f"ip -n {lab.a} addr add 192.0.2.77/24 dev eth1 noprefixroute;"
        f"ip -n {lab.a} link set eth1 arp on up"
    )
    send = lab.send()
    lab.receive()
    asker = Program(lab.a, "ping", "-I", "eth1", "-i", "1", lab.to)
    lab.programs.append(asker)
    never(send, 100)
    table = lab.on(lab.a, "cat /proc/net/arp")
    assert re.search("0x0 .*eth1", table), table
    return "never stopped"


def from_elsewhere(lab, count, interval, seconds):
    """A stranger, with an address of its own, sends RTP to the reports' port."""
    ns = f"{lab.name}-c"
    sh(
        f"ip netns add {ns}; ip link add eth0 netns {ns} type veth peer name pc netns {lab.sw};"
        f"ip -n {lab.sw} link set pc master sw0 up; ip -n {ns} addr add 192.0.2.9/24 dev eth0;"
        f"ip -n {ns} link set eth0 up"
    )
    send = lab.send()
    lab.receive()
    assert send.wait_for("reports", 10) is not None
    time.sleep(3)
    lab.programs.append(Program(
        ns, sys.executable, "-c",
        "import socket, time\ns = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)\n"
        f"for n in range({count}):\n"
        f"    s.sendto(bytes([128, 97]) + bytes(300), ('{lab.to}', 5005)); time.sleep({interval})",
    ))
    never(send, seconds)
    flows(lab)
    assert not send.said("sends no reports"), "reports lost"


def forged_rtp(lab):
    from_elsewhere(lab, 4, 0.01, 200)
    return "4 packets: never stopped, still reports"


def forged_rtp_always(lab):
    from_elsewhere(lab, 10**9, 0.005, 200)
    return "200 a second all the time: never stopped, still reports"


def reflected(lab):
    """A report with a forged address, to a receiver whose description names no
    source: what the named address gets."""
    send = lab.send()
    send.end()
    text = open(lab.sdp).read()
    with open(lab.sdp, "w") as sdp:
        sdp.write("".join(l for l in text.splitlines(True) if "source-filter" not in l))
    lab.receive()
    time.sleep(3)
    report = struct.pack("!BBHI", 0x80, 200, 6, 9) + bytes(range(20)) + struct.pack(
        "!BBHIBB", 0x81, 202, 9, 9, 1, 28) + b"f" * 28 + bytes(2)
    got = []
    with open("/proc/self/ns/net") as home, open(f"/run/netns/{lab.a}") as ns:
        os.setns(ns.fileno(), os.CLONE_NEWNET)
        named = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
        os.setns(home.fileno(), os.CLONE_NEWNET)
    named.bind((SENDER, 7000))
    named.sendto(report, (lab.to, 5005))
    named.settimeout(1)
    began = time.monotonic()
    while time.monotonic() - began < 90:
        try:
            got.append(len(named.recv(2000)))
        except socket.timeout:
            pass
    assert len(got) == 1 and got[0] <= len(report), f"{got} for {len(report)}"
    return f"{len(report)} bytes in, {got[0]} back, once"


def frozen(lab):
    send = lab.send()
    lab.receive()
    assert send.wait_for("reports", 10) is not None
    send.process.send_signal(signal.SIGSTOP)
    time.sleep(60)
    send.process.send_signal(signal.SIGCONT)
    never(send, 60)
    flows(lab)
    return "the sender stood still for 60 s: never stopped"


def lossy(lab):
    for ns in (lab.a, lab.b):
        lab.on(ns, "tc qdisc add dev eth0 root netem limit 100000 loss 30%")
    send = lab.send()
    lab.receive()
    never(send, 300)
    return "30 % lost each way for 5 minutes: never stopped"


def moved(lab):
    send = lab.send()
    lab.receive()
    time.sleep(10)
    sh(
        f"ip -n {lab.b} addr add 192.0.2.3/24 dev eth0;"
        f"ip -n {lab.b} addr del {lab.to}/24 dev eth0;"
        f"ip -n {lab.a} neigh flush dev eth0"
    )
    after = stopped(send, 60)
    quiet(lab)
    sh(f"ip -n {lab.b} addr add {lab.to}/24 dev eth0")
    back = send.wait_for(AGAIN, 20)
    assert back is not None, "not sent again"
    # The sender's own address goes and comes, as DHCP may have it.
    sh(f"ip -n {lab.a} addr del {SENDER}/24 dev eth0")
    time.sleep(60)
    sh(f"ip -n {lab.a} addr add {SENDER}/24 dev eth0")
    since = time.monotonic()
    while lab.rate(1) < 900:
        assert time.monotonic() - since < 15, "not sent again"
    never(send, 60)
    flows(lab)
    return f"the receiver's address gone: {after} s, back in {back} s; the sender's: goes on"


def no_ping(lab):
    send, receive = lab.send(), lab.receive("--rtcp", "off")
    assert send.wait_for("lets no ordinary program ping", 10, send.began) is not None
    never(send, 60)
    flows(lab)
    receive.end(signal.SIGKILL)
    after = stopped(send, 60)
    return f"no ping allowed: goes on; program killed: {after} s"


def icmp_forged(lab):
    """Port unreachable, forged as the receiver's, 200 a second."""
    send, receive = lab.send(), lab.receive()
    assert send.wait_for("reports", 10) is not None
    end = threading.Event()

    def forge():
        with open(f"/run/netns/{lab.b}") as ns:
            os.setns(ns.fileno(), os.CLONE_NEWNET)
        heard = socket.socket(socket.AF_INET, socket.SOCK_RAW, socket.IPPROTO_UDP)
        icmp = socket.socket(socket.AF_INET, socket.SOCK_RAW, socket.IPPROTO_ICMP)
        while not end.is_set():
            packet = heard.recv(2000)
            if struct.unpack("!H", packet[22:24])[0] != 5004:
                continue
            body = struct.pack("!BBHI", 3, 3, 0, 0) + packet[:60]
            total = sum(struct.unpack(f"!{len(body) // 2}H", body))
            while total >> 16:
                total = (total & 0xFFFF) + (total >> 16)
            icmp.sendto(body[:2] + struct.pack("!H", ~total & 0xFFFF) + body[4:], (SENDER, 0))
            end.wait(0.005)

    forger = threading.Thread(target=forge)
    forger.start()
    try:
        never(send, 90)
        flows(lab)
    finally:
        end.set()
        forger.join()
    errors = lab.on(lab.a, "cat /proc/net/snmp")
    head, values = [l.split() for l in errors.splitlines() if l.startswith("Icmp:")]
    came = int(values[head.index("InDestUnreachs")])
    assert came > 5000, f"only {came} came"
    receive.end()
    send.end()
    lost = [l for _, l in receive.lines if "lost" in l][-1]
    assert re.search(r"\b0 lost", lost), lost
    return f"{came} came, no packet lost, never stopped"


def rtcp_forged(lab):
    """Reports with the receiver's address that prove nothing, 2000 a second."""
    send, receive = lab.send(), lab.receive()
    assert send.wait_for("reports", 10) is not None
    end = threading.Event()
    count = [0]

    def forge():
        with open(f"/run/netns/{lab.b}") as ns:
            os.setns(ns.fileno(), os.CLONE_NEWNET)
        heard = socket.socket(socket.AF_INET, socket.SOCK_RAW, socket.IPPROTO_UDP)
        raw = socket.socket(socket.AF_INET, socket.SOCK_RAW, socket.IPPROTO_UDP)
        port = ssrc = None
        heard.settimeout(0.5)
        while not end.is_set() and (port is None or ssrc is None):
            packet = heard.recv(2000)
            if struct.unpack("!H", packet[22:24])[0] == 5005:
                port = struct.unpack("!H", packet[20:22])[0]
                ssrc = packet[32:36]
        report = struct.pack("!BBHI", 0x81, 201, 7, 9) + ssrc + bytes(20)
        goodbye = struct.pack("!BBHI", 0x81, 203, 1, 9)
        body = report + goodbye
        while not end.is_set():
            for _ in range(20):
                raw.sendto(struct.pack("!HHHH", 5005, port, 8 + len(body), 0) + body, (SENDER, 0))
                count[0] += 1
            end.wait(0.01)

    forger = threading.Thread(target=forge)
    forger.start()
    try:
        never(send, 60)
        receive.end(signal.SIGKILL)
        after = stopped(send, 60)
        rate = quiet(lab)
        time.sleep(30)
        assert send.wait_for(AGAIN, 1, send.began) is None, "a forged report started it"
    finally:
        end.set()
        forger.join()
    return (
        f"{count[0]} forged: did not stop it, did not keep it (stopped after {after} s), "
        f"{rate:.1f} packets/s then"
    )


ALL = [
    killed, closed, restarted, cut, own_cut, others, nobody, walled, walled_strict,
    walled_later, walled_later_routed, lossy, moved, no_ping, icmp_forged, rtcp_forged,
    eight_closed, eight_killed, eight_others_killed, eight_closed_apart,
    eight_others_killed_apart, closed_then_off, closed_then_off_routed,
    closed_then_off_routed_no_ping, gone_routed, overlap, to_old, to_other, to_other_late,
    crash_to_old, port_beside, static_arp, forged_rtp, forged_rtp_always, reflected, frozen,
    closed_then_off_silent, noping_late, noping_target, off_late, off_restart, off_cable,
    sixteen_cable, one_of_sixteen_restarts, one_of_sixteen_restarts_slower,
]


def main():
    sh("mount -t tmpfs none /run; mkdir -p /run/netns")
    names = sys.argv[2:]
    run = [f for f in ALL if not names or f.__name__ in names]
    failed = []

    def one(n, scenario):
        lab = None
        try:
            lab = Lab(
                f"k{n}",
                ping=scenario not in (no_ping, noping_late),
                routed="routed" in scenario.__name__,
            )
            print(f"ok    {scenario.__name__}: {scenario(lab)}", flush=True)
        except BaseException as error:
            failed.append(scenario.__name__)
            why = getattr(error, "stderr", "") or ""
            print(f"FAIL  {scenario.__name__}: {error} {why}", flush=True)
            if not isinstance(error, AssertionError):
                traceback.print_exc()
            for program in lab.programs if lab else []:
                for at, line in program.lines[-12:]:
                    print(f"        {at - program.began:6.1f} {line}")
        finally:
            if lab:
                lab.end()

    threads = [threading.Thread(target=one, args=pair) for pair in enumerate(run)]
    for thread in threads:
        thread.start()
        time.sleep(0.3)
    for thread in threads:
        thread.join()
    print(f"{len(run) - len(failed)} of {len(run)} as wanted")
    return bool(failed)


if __name__ == "__main__":
    sys.exit(main())
