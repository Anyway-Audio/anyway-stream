#!/usr/bin/env python3
# SPDX-License-Identifier: AGPL-3.0-or-later
# Copyright (C) 2026 Chase Fiore
"""One line a second of what the machine is doing, for lining up with a
judge's readings (scripts/ptp-perf-compare.sh --log-machine).

    python3 -I scripts/ptp-machine-log.py [--cpu N] [--phc /dev/ptpN]
        [--interval S] [--count N]

Each line: t (seconds since this program started, CLOCK_MONOTONIC), then
  temp_mC     the first thermal zone
  khz         each cpufreq policy's present clock, comma separated
              (scaling_cur_freq: what the kernel last set)
  governor    each policy's governor
  idle        per CPU, entries into any idle state since the last line
  intr ctxt   interrupts and context switches since the last line
  forks       processes started since the last line
  net_rx      network receive softirqs since the last line
  phc_ppb     with --phc: the frequency adjustment set on that card's
              clock, read and not changed (clock_adjtime with nothing to
              set). If it moves, some program steers the card's clock
A dash is a figure this machine does not give. It reads /proc and /sys
only and starts no process. --cpu N keeps it on one CPU, so that the
programs being measured can be kept off that one.
"""

import argparse
import ctypes
import glob
import os
import sys
import time


def read(path):
    try:
        with open(path, encoding="ascii", errors="replace") as f:
            return f.read().strip()
    except OSError:
        return None


def number(path):
    try:
        return int(read(path))
    except (TypeError, ValueError):
        return None


def counters(idle_files):
    """Totals since boot, by name; those this machine lacks are left out."""
    out = {}
    for line in (read("/proc/stat") or "").splitlines():
        f = line.split()
        if f and f[0] in ("intr", "ctxt", "processes"):
            out[f[0]] = int(f[1])
    for line in (read("/proc/softirqs") or "").splitlines():
        f = line.split()
        if f and f[0] == "NET_RX:":
            out["net_rx"] = sum(int(x) for x in f[1:])
    for cpu, files in idle_files.items():
        v = [number(p) for p in files]
        if v and None not in v:
            out[f"idle{cpu}"] = sum(v)
    return out


class Timex(ctypes.Structure):
    """struct timex, as far as `freq`, with room for the rest."""

    _fields_ = [("modes", ctypes.c_uint), ("offset", ctypes.c_long), ("freq", ctypes.c_long),
                ("rest", ctypes.c_long * 40)]


def frequency_ppb(clock):
    """The adjustment set on a clock now, ppb; None if it cannot be read."""
    t = Timex()  # modes 0: set nothing
    if ctypes.CDLL(None, use_errno=True).clock_adjtime(clock, ctypes.byref(t)) < 0:
        return None
    return t.freq / 65.536


def main():
    p = argparse.ArgumentParser()
    p.add_argument("--phc")
    p.add_argument("--cpu", type=int)
    p.add_argument("--interval", type=float, default=1.0)
    p.add_argument("--count", type=int)
    a = p.parse_args()
    if a.cpu is not None:
        os.sched_setaffinity(0, {a.cpu})
    policies = sorted(glob.glob("/sys/devices/system/cpu/cpufreq/policy[0-9]*"))
    idle_files = {
        c: glob.glob(f"/sys/devices/system/cpu/cpu{c}/cpuidle/state[0-9]*/usage")
        for c in range(os.cpu_count() or 1)
    }
    # FD_TO_CLOCKID (the kernel's Documentation/driver-api/ptp.rst).
    phc = ((~os.open(a.phc, os.O_RDONLY)) << 3) | 3 if a.phc else None
    start = time.monotonic()
    before = counters(idle_files)
    n = 0
    while a.count is None or n < a.count:
        n += 1
        time.sleep(max(0.0, start + n * a.interval - time.monotonic()))
        now = counters(idle_files)

        def since(name):
            return str(now[name] - before[name]) if name in now and name in before else "-"

        temp = number("/sys/class/thermal/thermal_zone0/temp")
        ppb = None if phc is None else frequency_ppb(phc)
        khz = [read(f"{x}/scaling_cur_freq") or "-" for x in policies]
        gov = [read(f"{x}/scaling_governor") or "-" for x in policies]
        print(
            f"t={time.monotonic() - start:.3f} temp_mC={'-' if temp is None else temp} "
            f"khz={','.join(khz) or '-'} governor={','.join(gov) or '-'} "
            f"idle={','.join(since(f'idle{c}') for c in idle_files)} "
            f"intr={since('intr')} ctxt={since('ctxt')} forks={since('processes')} "
            f"net_rx={since('net_rx')} phc_ppb={'-' if ppb is None else f'{ppb:.3f}'}",
            flush=True,
        )
        before = now


if __name__ == "__main__":
    try:
        main()
    except (KeyboardInterrupt, BrokenPipeError):
        sys.exit(0)
