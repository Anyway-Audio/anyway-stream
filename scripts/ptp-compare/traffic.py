#!/usr/bin/env python3
# SPDX-License-Identifier: AGPL-3.0-or-later
# Copyright (C) 2026 Chase Fiore
"""Traffic for the comparison's cells; run by cell.py in a namespace.

    traffic.py bursts IP MBIT             cross traffic in random bursts
    traffic.py crowd IP DOMAIN            Delay_Reqs of 100, 1000, 5000 followers
    traffic.py hostile IP DOMAIN LEADER CORPUS   malformed and forged messages

It refuses to run on anything but the cells' own network, 192.0.2.0/24.
"""
import glob
import os
import random
import select
import socket
import struct
import subprocess
import sys
import time

GROUP = "224.0.1.129"
SYNC, DREQ, FUP, DRESP, ANNOUNCE = 0x0, 0x1, 0x8, 0x9, 0xB


def raw():
    return time.clock_gettime(time.CLOCK_MONOTONIC_RAW)


def sock(ip, port=0, join=False):
    s = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
    s.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
    s.setsockopt(socket.IPPROTO_IP, socket.IP_MULTICAST_IF, socket.inet_aton(ip))
    s.setsockopt(socket.IPPROTO_IP, socket.IP_MULTICAST_LOOP, 0)
    s.bind(("" if join else ip, port))
    if join:
        s.setsockopt(socket.IPPROTO_IP, socket.IP_ADD_MEMBERSHIP,
                     socket.inet_aton(GROUP) + socket.inet_aton(ip))
    return s


def message(kind, domain, source, port, seq, body, flags=0, correction=0, interval=0,
            length=None, version=0x12):
    n = 34 + len(body) if length is None else length
    return struct.pack(">BBHBBHqI8sHHBb", kind, version, n, domain, 0, flags, correction, 0,
                       source, port, seq, 0, interval) + body


def stamp(ns):
    s = ns // 10**9
    return struct.pack(">HII", (s >> 32) & 0xFFFF, s & 0xFFFFFFFF, ns % 10**9)


def announce(domain, source, p1, seq, steps=0, cls=6, **kw):
    body = stamp(0) + struct.pack(">hBBBBHB8sHB", 37, 0, p1, cls, 0x21, 0x4E5D, 128, source,
                                  steps, 0x20)
    return message(ANNOUNCE, domain, source, 1, seq, body, interval=1, **kw)


def bursts(ip, mbit):
    s, rng = sock(ip), random.Random(1)
    size = 1400
    per_s = mbit * 1e6 / 8 / (size + 46)
    data = bytes(size)
    while True:
        n = rng.randint(1, 20)
        for _ in range(n):
            s.sendto(data, ("239.77.0.1", 5004))
        time.sleep(rng.expovariate(per_s / n))


def crowd(ip, domain):
    gen = sock(ip, 320, join=True)
    # As many followers' machines as fit the network, 200 addresses: a
    # leader may well bound what it answers to one address.
    senders = []
    for i in range(50, 250):
        subprocess.run(["ip", "addr", "add", f"192.0.2.{i}/24", "dev", "eth0"], check=True)
        senders.append(sock(f"192.0.2.{i}"))
    for n in (100, 1000, 5000):
        sent, waits, got = 0, [], 0
        when = {}
        start = raw()
        seq = 0
        while raw() - start < 30:
            due = int((raw() - start) * n)
            for _ in range(min(due - sent, 200)):
                i = sent % n
                seq = (sent // n) & 0xFFFF
                src = b"\x02\x00" + struct.pack(">I", i) + b"\x00\x01"
                senders[i % len(senders)].sendto(
                    message(DREQ, domain, src, 1, seq, stamp(0), interval=0x7F), (GROUP, 319))
                when[(src, seq)] = raw()
                sent += 1
            while select.select([gen], [], [], 0.0005)[0]:
                m = gen.recv(2048)
                if len(m) >= 54 and m[0] & 0xF == DRESP:
                    t = when.pop((m[44:52], struct.unpack(">H", m[30:32])[0]), None)
                    if t is not None:
                        got += 1
                        waits.append(raw() - t)
        waits.sort()
        q = (lambda p: waits[min(len(waits) - 1, int(p * len(waits)))] * 1e6) if waits else \
            (lambda p: float("nan"))
        print(f"followers={n} sent={sent} answered={got} "
              f"p50_us={q(.5):.0f} p99_us={q(.99):.0f} max_us={q(1):.0f}", flush=True)
        time.sleep(3)


def hostile(ip, domain, leader, corpus):
    ev, gen, rng = sock(ip, 319), sock(ip, 320), random.Random(7)
    leader = bytes.fromhex(leader)
    evil = bytes.fromhex("00005efffe0053f0")
    seeds = []
    for d in sorted(glob.glob(os.path.join(corpus, "ptp*"))):
        for f in sorted(glob.glob(os.path.join(d, "*"))):
            with open(f, "rb") as h:
                seeds.append(h.read(1400))
    print(f"corpus {len(seeds)} messages", flush=True)

    def both(m):
        for s, p in ((ev, 319), (gen, 320)):
            s.sendto(m, (GROUP, p))

    def now_ptp():
        return time.time_ns()

    valid = [message(SYNC, domain, leader, 1, 1, stamp(0), flags=0x0200, interval=-3),
             message(FUP, domain, leader, 1, 1, stamp(now_ptp()), interval=-3),
             message(DRESP, domain, leader, 1, 1, stamp(0) + bytes(10)),
             announce(domain, evil, 1, 1)]

    def fuzz(i):
        both(seeds[i % len(seeds)] if seeds else b"")

    def fuzz_domain(i):
        m = bytearray(seeds[i % len(seeds)] if seeds else b"")
        if len(m) > 34:
            m[4] = domain
        both(bytes(m))

    def mutate(i):
        m = bytearray(rng.choice(valid))
        for _ in range(rng.randint(1, 6)):
            m[rng.randrange(len(m))] = rng.randrange(256)
        # A mutation that is by chance a whole, well-formed message of the
        # leader's is a forgery, not a malformed one: break its length.
        m[2:4] = struct.pack(">H", rng.choice([0, 33, 43, len(m) + 1, 65535]))
        both(bytes(m))

    def cut(i):
        m = rng.choice(valid)
        both(m[:rng.randrange(len(m))])

    def tlvs(i):
        both(announce(domain, evil, 200, i & 0xFFFF) + b"\x00\x08\xff\xff" + bytes(40))

    phases = [
        ("corpus", 200, fuzz),
        ("corpus-our-domain", 200, fuzz_domain),
        ("mutated", 200, mutate),
        ("truncated", 200, cut),
        ("bad-tlv-length", 50, tlvs),
        ("steps-removed-255", 2, lambda i: gen.sendto(
            announce(domain, evil, 1, i, steps=255), (GROUP, 320))),
        ("one-better-announce", 1 / 14, lambda i: gen.sendto(
            announce(domain, evil, 1, i), (GROUP, 320))),
        ("other-domain-flood", 2000, lambda i: both(
            message(SYNC, (domain + 1) % 128, evil, 1, i & 0xFFFF, stamp(0)))),
        ("silent-better-leader", 1, lambda i: gen.sendto(
            announce(domain, evil, 1, i), (GROUP, 320))),
        ("forged-delay-resp-interval", 5, lambda i: gen.sendto(
            message(DRESP, domain, leader, 1, i & 0xFFFF, stamp(0) + evil + b"\0\1",
                    interval=rng.choice([127, -128, 30])), (GROUP, 320))),
    ]
    for name, rate, send in phases:
        print(f"begin {name} {raw():.3f}", flush=True)
        start, i = raw(), 0
        while raw() - start < 15:
            if i <= (raw() - start) * rate:
                try:
                    send(i)
                except OSError as e:
                    print(f"send: {e}", flush=True)
                i += 1
            else:
                time.sleep(min(0.0005, 1 / rate))
        print(f"end {name} {raw():.3f} sent={i}", flush=True)
        time.sleep(12)


if __name__ == "__main__":
    mode, ip, *rest = sys.argv[1:]
    if not ip.startswith("192.0.2."):
        sys.exit("only on a cell's own network")
    if mode == "bursts":
        bursts(ip, float(rest[0]))
    elif mode == "crowd":
        crowd(ip, int(rest[0]))
    elif mode == "hostile":
        hostile(ip, int(rest[0]), rest[1], rest[2])
    else:
        sys.exit(__doc__)
