#!/usr/bin/env python3
# SPDX-License-Identifier: AGPL-3.0-or-later
# Copyright (C) 2026 Chase Fiore
"""The keep-alive of unicast streams (AES67-2023 6.3) between real programs,
in network namespaces of their own: receivers killed, closed, restarted, cut
off, firewalled, moved and forged. Nothing leaves the namespaces.

    unshare -Urnm --pid --fork --mount-proc python3 scripts/keepalive-lab.py \\
        target/release/anyway [SCENARIO ...]

Needs ip, nft, tc with sch_netem, and python3. Every scenario has two
computers on a switch of its own; they run side by side, in about 8 minutes.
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
    def __init__(self, name, ping=True):
        self.a, self.b, self.sw = (f"{name}-{x}" for x in ("a", "b", "sw"))
        self.name = name
        self.sdp = os.path.join(tempfile.mkdtemp(), "stream.sdp")
        self.programs = []
        for ns in (self.a, self.b, self.sw):
            sh(f"ip netns add {ns}; ip -n {ns} link set lo up")
        sh(f"ip -n {self.sw} link add sw0 type bridge; ip -n {self.sw} link set sw0 up")
        for ns, port, address in ((self.a, "pa", SENDER), (self.b, "pb", RECEIVER)):
            sh(
                f"ip link add eth0 netns {ns} type veth peer name {port} netns {self.sw};"
                f"ip -n {self.sw} link set {port} master sw0 up;"
                f"ip -n {ns} addr add {address}/24 dev eth0; ip -n {ns} link set eth0 up"
            )
        # A new namespace lets nobody ping: "1 0".
        if ping:
            self.on(self.a, 'sysctl -qw net.ipv4.ping_group_range="0 0"')

    def on(self, ns, command):
        return sh(f"ip netns exec {ns} sh -ec '{command}'")

    def send(self, *more, before=()):
        program = Program(
            self.a, ANYWAY, *before, "--interface", SENDER, "send", "--free-run",
            "--dest", RECEIVER, "--sdp-out", self.sdp, *more,
        )
        self.programs.append(program)
        while not os.path.exists(self.sdp):
            assert program.process.poll() is None, program.lines
            time.sleep(0.05)
        return program

    def receive(self, *more):
        program = Program(
            self.b, ANYWAY, "--interface", RECEIVER, "receive", "--sdp", self.sdp, *more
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
    assert rate < 10, f"{rate:.0f} packets/s while stopped"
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
    for _ in range(8):
        receive = lab.receive()
        time.sleep(6)
        receive.end()
    lab.receive()
    never(send, 60)
    flows(lab)
    return "8 restarts, never stopped"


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
    back = send.wait_for(AGAIN, 20)
    assert back is not None, "not sent again"
    flows(lab)
    sh(f"ip -n {lab.b} link set eth0 down")
    gone = stopped(send, 60)
    return f"program killed: {after} s, back in {back} s; machine gone: {gone} s"


def nobody(lab):
    sh(f"ip -n {lab.b} addr del {RECEIVER}/24 dev eth0")
    send = lab.send()
    after = stopped(send, 60, "nobody on the network has the address")
    rate = quiet(lab)
    time.sleep(10)
    # A machine that answers nothing but ARP comes.
    lab.silence(lab.b)
    sh(f"ip -n {lab.b} addr add {RECEIVER}/24 dev eth0")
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
    send = lab.send()
    lab.receive()
    time.sleep(20)
    lab.silence(lab.b)
    after = stopped(send, 60)
    back = send.wait_for(AGAIN, 330)
    assert back is not None, "cut off for good"
    never(send, 60)
    flows(lab)
    return f"stopped after {after} s, sent again after {back} s for good"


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
        f"ip -n {lab.b} addr del {RECEIVER}/24 dev eth0;"
        f"ip -n {lab.a} neigh flush dev eth0"
    )
    after = stopped(send, 60)
    quiet(lab)
    sh(f"ip -n {lab.b} addr add {RECEIVER}/24 dev eth0")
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
    walled_later, lossy, moved, no_ping, icmp_forged, rtcp_forged,
]


def main():
    sh("mount -t tmpfs none /run; mkdir -p /run/netns")
    names = sys.argv[2:]
    run = [f for f in ALL if not names or f.__name__ in names]
    failed = []

    def one(n, scenario):
        lab = None
        try:
            lab = Lab(f"k{n}", ping=scenario is not no_ping)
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
