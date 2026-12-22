#!/bin/sh
# SPDX-License-Identifier: AGPL-3.0-or-later
# Copyright (C) 2026 Chase Fiore
#
# Makes the "episodes" of docs/phc-perf-protocol.md on purpose, to see
# whether the CPU's clock or its heat is what moves a system clock's rate.
#
#   sudo sh scripts/ptp-episode-test.sh --anyway PATH --phc IFACE|/dev/ptpN
#        [--minutes N] [--out DIR]
#
# Nothing steers the system clock meanwhile. The CPU is held at its lowest
# clock (governor powersave), and every three minutes one of four things is
# done for five seconds, in turn:
#   none    nothing: any episode now is not of this script's making
#   clock   governor performance (highest clock), no added load
#   load    one CPU kept busy at the lowest clock
#   both    one CPU kept busy at the highest clock
# --minutes (default 60) is rounded up to whole rounds of the four (12
# minutes). The governor, and any time daemon stopped, are put back at the
# end, on Ctrl-C too. Report: python3 -I scripts/ptp-episode-report.py DIR
set -eu
die() { echo "ptp-episode-test: $*" >&2; exit 1; }
anyway="" phc="" minutes=60 out=""
while [ $# -gt 0 ]; do
  case "$1" in
    --anyway) anyway=$2; shift 2 ;;
    --phc) phc=$2; shift 2 ;;
    --minutes) minutes=$2; shift 2 ;;
    --out) out=$2; shift 2 ;;
    *) sed -n '5,24p' "$0" | sed 's/^# \{0,1\}//'; exit 2 ;;
  esac
done
cpufreq=${CPUFREQ:-/sys/devices/system/cpu/cpufreq}
[ -x "$anyway" ] || die "--anyway PATH: the anyway binary"
[ -n "$phc" ] || die "--phc: the card"
[ "$(id -u)" -eq 0 ] || die "the governor needs root: run it with sudo"
for p in phc2sys ptp4l ts2phc timemaster; do
  if pgrep -x "$p" >/dev/null; then die "$p is running: stop it first"; fi
done
grep -qw powersave "$cpufreq/policy0/scaling_available_governors" &&
  grep -qw performance "$cpufreq/policy0/scaling_available_governors" ||
  die "needs the governors powersave and performance"
was=$(cat "$cpufreq/policy0/scaling_governor")
out=${out:-episodes-$(date -u +%Y%m%dT%H%M%SZ)}
mkdir -p "$out"
governor() { for p in "$cpufreq"/policy*; do echo "$1" > "$p/scaling_governor"; done; }
now() { cut -d' ' -f1 /proc/uptime; }
pids="" busy="" stopped=""
finish() {
  [ -z "$busy" ] || kill "$busy" 2>/dev/null || true
  for p in $pids; do kill "$p" 2>/dev/null || true; done
  governor "$was"
  for d in $stopped; do systemctl start "$d" || echo "start $d by hand" >&2; done
}
trap finish EXIT
trap 'exit 130' INT
trap 'exit 143' TERM
for d in chrony chronyd ntpd ntpsec systemd-timesyncd; do
  if systemctl is-active --quiet "$d" 2>/dev/null; then
    systemctl stop "$d"
    stopped="$stopped $d"
  fi
done
governor powersave
rounds=$(((minutes + 11) / 12))
seconds=$((rounds * 720 + 120))
echo "governor was $was; $rounds rounds of none, clock, load, both; $seconds s"
now > "$out/start-uptime.txt"
python3 -I "$(dirname "$0")/ptp-machine-log.py" --cpu 3 > "$out/machine.txt" 2>&1 &
pids="$pids $!"
taskset -c 0-1 "$anyway" phc offset --phc "$phc" --samples 24 --brackets \
  --interval 0.25 --count $((seconds * 4)) > "$out/offset.txt" 2> "$out/offset.err" &
reader=$!
pids="$pids $reader"
# Two minutes for the board to come to rest.
sleep "${REST:-120}"
r=0
while [ "$r" -lt "$rounds" ]; do
  for what in none clock load both; do
    kill -0 "$reader" 2>/dev/null || die "the reader stopped: $(cat "$out/offset.err")"
    echo "$(now) $what" >> "$out/events.txt"
    case "$what" in clock|both) governor performance ;; esac
    case "$what" in load|both) taskset -c 2 sh -c 'while :; do :; done' & busy=$! ;; esac
    sleep 5
    if [ -n "$busy" ]; then kill "$busy" 2>/dev/null || true; wait "$busy" 2>/dev/null || true; busy=""; fi
    governor powersave
    sleep "${GAP:-175}"
  done
  r=$((r + 1))
done
echo "files in $out; report: python3 -I scripts/ptp-episode-report.py $out"
