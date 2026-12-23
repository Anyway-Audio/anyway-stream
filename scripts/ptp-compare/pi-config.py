#!/usr/bin/env python3
# SPDX-License-Identifier: AGPL-3.0-or-later
# Copyright (C) 2026 Chase Fiore
"""Small jobs for pi.sh, on the Pi itself.

    pi-config.py perturb            the system clock 50 us ahead, adjustment 0
    pi-config.py mark WHAT          a line: WHAT and CLOCK_MONOTONIC_RAW
    pi-config.py stamp COMMAND...   runs it, each line with that clock before it
    pi-config.py others ADDRESS DOMAIN SECONDS [IDENTITY]
                                    the clocks that announce on the domain, one a
                                    line, but not IDENTITY; ends at the first if
                                    one is given
    pi-config.py CONFIG IFACE ADDRESS DOMAIN TOOLS DIR
                                    writes the program's settings into DIR and
                                    prints its command, an argument a line
"""
import ctypes
import os
import signal
import socket
import subprocess
import sys
import time


def raw():
    return time.clock_gettime(time.CLOCK_MONOTONIC_RAW)


def perturb():
    class Timex(ctypes.Structure):
        _fields_ = [("modes", ctypes.c_uint), ("offset", ctypes.c_long), ("freq", ctypes.c_long),
                    ("maxerror", ctypes.c_long), ("esterror", ctypes.c_long),
                    ("status", ctypes.c_int), ("constant", ctypes.c_long),
                    ("precision", ctypes.c_long), ("tolerance", ctypes.c_long),
                    ("tv_sec", ctypes.c_long), ("tv_usec", ctypes.c_long),
                    ("rest", ctypes.c_long * 16)]
    libc = ctypes.CDLL(None, use_errno=True)
    for t in (Timex(modes=0x0002, freq=0), Timex(modes=0x0100 | 0x2000, tv_usec=50_000)):
        if libc.clock_adjtime(0, ctypes.byref(t)) < 0:
            sys.exit(f"clock_adjtime: {os.strerror(ctypes.get_errno())}")


def stamp(argv):
    p = subprocess.Popen(argv, stdout=subprocess.PIPE, stderr=subprocess.STDOUT, text=True)
    signal.signal(signal.SIGTERM, lambda *_: p.terminate())
    for line in p.stdout:
        print(f"{raw():.6f} {line}", end="", flush=True)


def others(address, domain, seconds, but=None):
    s = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
    s.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
    s.bind(("", 320))
    s.setsockopt(socket.IPPROTO_IP, socket.IP_ADD_MEMBERSHIP,
                 socket.inet_aton("224.0.1.129") + socket.inet_aton(address))
    end, seen = raw() + float(seconds), set()
    while raw() < end:
        s.settimeout(max(0.01, end - raw()))
        try:
            m = s.recv(2048)
        except TimeoutError:
            break
        # An Announce of the domain: its sender's clock identity.
        if len(m) >= 64 and m[0] & 15 == 11 and m[4] == int(domain):
            who = m[20:28].hex()
            if who != but and who not in seen:
                seen.add(who)
                print(who, flush=True)
                if but:
                    return


def settings(config, iface, address, domain, tools, directory):
    path = os.path.join(directory, "test.conf")
    hardware = config.endswith("h")
    if config in ("sh", "ss"):
        text = f"""domain = {domain}
slave-only = true
loglevel = "warn"
[[port]]
interface = "{iface}"
network-mode = "ipv4"
hardware-clock = "{'required' if hardware else 'none'}"
announce-interval = 1
sync-interval = -3
delay-interval = 0
"""
        argv = [f"{tools}/statime", "-c", path]
    elif config == "fh":
        text = f"""[general]
sync_module ptp ptp1
state_path {directory}/state
control_path {directory}/control.sock
run_dir {directory}
message_log stderr
stats_log stdout
non_solarflare_nics on
lock off
clock_control slew-and-step
persistent_clock_correction off
[ptp]
interface {iface}
[ptp1]
ptp_mode slave
ptp_domain {domain}
ptp_delay_mechanism end-to-end
ptp_delayreq_interval 0
ptp_sync_pkt_interval -3
ptp_announce_interval 1
"""
        os.makedirs(os.path.join(directory, "state"), exist_ok=True)
        argv = [f"{tools}/sfptpd", "--no-daemon", "-f", path]
    elif config == "pd":
        text = f"""ptpengine:interface={iface}
ptpengine:preset=slaveonly
ptpengine:domain={domain}
ptpengine:ip_mode=multicast
ptpengine:use_libpcap=n
ptpengine:log_delayreq_interval=0
clock:drift_handling=reset
clock:step_startup=y
global:foreground=Y
global:lock_directory={directory}
"""
        argv = [f"{tools}/ptpd", "-c", path]
    elif config == "pp":
        text = f"""clock-class 248
domain-number {domain}
port eth
iface {iface}
proto udp
"""
        argv = [f"{tools}/ppsi", "-f", path, "-g"]
    else:
        sys.exit(f"unknown configuration {config}")
    with open(path, "w") as f:
        f.write(text)
    print("\n".join(argv))


if __name__ == "__main__":
    what, *rest = sys.argv[1:]
    if what == "perturb":
        perturb()
    elif what == "mark":
        print(rest[0], f"{raw():.6f}")
    elif what == "stamp":
        stamp(rest)
    elif what == "others":
        others(*rest)
    else:
        settings(what, *rest)
