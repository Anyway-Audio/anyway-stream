#!/bin/sh
# SPDX-License-Identifier: AGPL-3.0-or-later
# Copyright (C) 2026 Chase Fiore
#
# Interleaved runs of `anyway phc sys` and linuxptp's phc2sys keeping the
# system clock on a card's PTP hardware clock, on one Linux machine, each
# judged by the same read-only measure. The protocol is
# docs/phc-perf-protocol.md; the report is scripts/ptp-perf-report.py.
#
#   sudo sh scripts/ptp-perf-compare.sh --anyway PATH --phc /dev/ptpN|IFACE
#        [--configs l1,a1,l8,a8,a8m] [--rounds N] [--seconds N]
#        [--utc-offset S] [--no-perturb] [--rt] [--second-judge basic|extended]
#        [--log-machine CPU] [--stop-time-daemons]
#        [--force] [--out DIR]
#
# Configurations (--configs, any order; each round runs them all, in an
# order rotated by one each round so that none always goes first):
#   l1   phc2sys -R 1 -N 5 (its defaults)
#   l8   phc2sys -R 8 -N 5
#   (a1, a8 and a8m need a build that has --servo adaptive: pull request 155)
#   a1   anyway phc sys --servo adaptive (1 s, 5 samples)
#   a8   anyway phc sys --servo adaptive --interval 0.125
#   a8m  anyway phc sys --servo adaptive --interval 0.125 --samples 24 --estimator mean
#   k1   anyway phc sys (its defaults: Kalman servo, 1 s, 5 samples)
#   p1   anyway phc sys --servo pi (should match l1: a check of the bench)
# Default: l1,k1; 3 rounds of 900 s each (1 h 30 min).
#
# Before each run, unless --no-perturb, the system clock is put 50 us
# ahead and its frequency adjustment to 0 (clock_adjtime, through
# python3), so every run starts from the same place: both programs step
# on their first update and must learn the frequency (on a Pi 5, about
# 22 ppm). --rt runs both programs under `chrt -f 50` (the same for
# both). During each run `anyway phc offset --samples 24 --brackets`
# measures the system clock against the card once a second; its brackets
# let the report estimate the measure's own noise. --second-judge basic
# runs a second judge 0.56 s out of phase with the first (clear of a
# servo that reads 8 times a second on the first's grid), reading
# by another ioctl (PTP_SYS_OFFSET, the kernel's bracket; `extended` is
# PTP_SYS_OFFSET_EXTENDED), into rN-CONFIG.judge2.txt: a measure whose
# systematic errors are not those of the servos' own reading.
#
# --log-machine CPU writes the temperature, the CPU clocks, the governor
# and activity counts once a second to rN-CONFIG.machine.txt
# (scripts/ptp-machine-log.py). The logger runs on that CPU only (3, say),
# and the programs measured and the judges on all the others, the same
# for every configuration: so runs with it and without it are not to be
# pooled. Interrupts are not moved.
#
# Needs root (steering the system clock). Refuses while chronyd, ntpd or
# systemd-timesyncd runs unless --stop-time-daemons (they are started
# again at the end, even on Ctrl-C), and while phc2sys, timemaster or
# ts2phc run. It refuses when the card's clock is more than 1 s from the
# system clock (on TAI - UTC): with --force it runs anyway, for a card
# that follows an untraceable leader (the system clock is put on the
# card's time for the runs; the protocol, "Step 0", says when that is
# fine). Exits non-zero unless every configuration of every round ran
# and was judged. No PTP is sent.

set -eu

usage() {
  sed -n '5,57p' "$0" | sed 's/^# \{0,1\}//'
}

anyway="" phc="" configs=l1,k1 rounds=3 seconds=900 utc=37
perturb=1 rt=0 stop_daemons=0 force=0 out="" judge2="" logcpu=""
while [ $# -gt 0 ]; do
  case "$1" in
    --anyway) anyway=$2; shift 2 ;;
    --phc) phc=$2; shift 2 ;;
    --configs) configs=$2; shift 2 ;;
    --rounds) rounds=$2; shift 2 ;;
    --seconds) seconds=$2; shift 2 ;;
    --utc-offset) utc=$2; shift 2 ;;
    --no-perturb) perturb=0; shift ;;
    --rt) rt=1; shift ;;
    --second-judge) judge2=$2; shift 2 ;;
    --log-machine) logcpu=$2; shift 2 ;;
    --stop-time-daemons) stop_daemons=1; shift ;;
    --force) force=1; shift ;;
    --out) out=$2; shift 2 ;;
    -h|--help) usage; exit 0 ;;
    *) echo "unknown argument: $1" >&2; usage >&2; exit 2 ;;
  esac
done

die() { echo "ptp-perf-compare: $*" >&2; exit 1; }

[ -n "$anyway" ] && [ -x "$anyway" ] || die "--anyway PATH: the anyway binary"
[ -n "$phc" ] || die "--phc /dev/ptpN or the card's interface"
[ "$(id -u)" -eq 0 ] || die "steering the system clock needs root: run it with sudo"
configs=$(echo "$configs" | tr ',' ' ')
for c in $configs; do
  case "$c" in
    l1|l8) command -v phc2sys >/dev/null || die "$c needs phc2sys (linuxptp)" ;;
    a1|a8|a8m) "$anyway" phc sys --help 2>/dev/null | grep -q adaptive ||
      die "$c needs an anyway with --servo adaptive (pull request 155); this one has none: k1 and p1 are its own" ;;
    k1|p1) ;;
    *) die "unknown configuration $c" ;;
  esac
done
[ "$perturb" -eq 0 ] || command -v python3 >/dev/null || die "--perturb needs python3 (or pass --no-perturb)"
[ "$rt" -eq 0 ] || command -v chrt >/dev/null || die "--rt needs chrt (util-linux)"
others=""
if [ -n "$logcpu" ]; then
  command -v python3 >/dev/null && command -v taskset >/dev/null ||
    die "--log-machine needs python3 and taskset (util-linux)"
  logger=$(dirname "$0")/ptp-machine-log.py
  [ -r "$logger" ] || die "--log-machine: $logger is missing"
  others=$(python3 -I -c 'import os, sys
c = os.sched_getaffinity(0); n = int(sys.argv[1])
print(",".join(map(str, sorted(c - {n}))) if n in c and len(c) > 1 else "")' "$logcpu" 2>/dev/null) || others=""
  [ -n "$others" ] || die "--log-machine CPU: one of this machine's CPUs, with another left over"
fi
case "$judge2" in ""|basic|extended) ;; *) die "--second-judge basic or extended" ;; esac

out=${out:-ptp-perf-$(date -u +%Y%m%dT%H%M%SZ)}
mkdir -p "$out"

daemons="chrony chronyd ntp ntpd ntpsec systemd-timesyncd"
stopped=""
pid=""
lpid=""
stop_run() {
  if [ -n "$lpid" ]; then
    kill -TERM "$lpid" 2>/dev/null || true
    wait "$lpid" 2>/dev/null || true
    lpid=""
  fi
  [ -n "$pid" ] || return 0
  kill -TERM "$pid" 2>/dev/null || true
  # Its own counter: a shared name once ended each round after its
  # first run.
  waited=0
  while kill -0 "$pid" 2>/dev/null && [ "$waited" -lt 50 ]; do
    sleep 0.1
    waited=$((waited + 1))
  done
  kill -KILL "$pid" 2>/dev/null || true
  wait "$pid" 2>/dev/null || true
  pid=""
}
restore() {
  stop_run
  for d in $stopped; do
    systemctl start "$d" || echo "could not start $d again: start it by hand" >&2
  done
  stopped=""
}
trap 'restore' EXIT
trap 'exit 130' INT
trap 'exit 143' TERM
trap 'exit 129' HUP

running=""
for d in $daemons; do
  if systemctl is-active --quiet "$d" 2>/dev/null; then running="$running $d"; fi
done
for p in phc2sys timemaster ts2phc; do
  if pgrep -x "$p" >/dev/null; then die "$p is running: stop it first"; fi
done
if [ -n "$running" ]; then
  [ "$stop_daemons" -eq 1 ] || die "steering the system clock already:$running; stop them, or pass --stop-time-daemons"
  for d in $running; do
    systemctl stop "$d"
    stopped="$stopped $d"
  done
  echo "stopped:$stopped (started again at the end)"
fi

first=$("$anyway" phc offset --phc "$phc" --count 1 --utc-offset "$utc" 2>/dev/null |
  sed -n 's/.*offset_ns=\(-\{0,1\}[0-9]*\).*/\1/p')
[ -n "$first" ] || die "could not read $phc against the system clock"
abs_first=${first#-}
if [ "$abs_first" -gt 1000000000 ] && [ "$force" -eq 0 ]; then
  die "the system clock is $first ns from $phc (TAI - UTC $utc s): set the card's clock first, or pass --force"
fi

# The perturbation: clock 50 us ahead, frequency adjustment 0.
cat > "$out/perturb.py" <<'EOF'
import ctypes, ctypes.util, sys
class timeval(ctypes.Structure):
    _fields_ = [("tv_sec", ctypes.c_long), ("tv_usec", ctypes.c_long)]
class timex(ctypes.Structure):
    _fields_ = [("modes", ctypes.c_uint), ("offset", ctypes.c_long), ("freq", ctypes.c_long),
                ("maxerror", ctypes.c_long), ("esterror", ctypes.c_long), ("status", ctypes.c_int),
                ("constant", ctypes.c_long), ("precision", ctypes.c_long), ("tolerance", ctypes.c_long),
                ("time", timeval), ("tick", ctypes.c_long), ("ppsfreq", ctypes.c_long),
                ("jitter", ctypes.c_long), ("shift", ctypes.c_int), ("stabil", ctypes.c_long),
                ("jitcnt", ctypes.c_long), ("calcnt", ctypes.c_long), ("errcnt", ctypes.c_long),
                ("stbcnt", ctypes.c_long), ("tai", ctypes.c_int), ("pad", ctypes.c_int * 11)]
libc = ctypes.CDLL(ctypes.util.find_library("c"), use_errno=True)
CLOCK_REALTIME, ADJ_FREQUENCY, ADJ_SETOFFSET, ADJ_NANO = 0, 0x0002, 0x0100, 0x2000
t = timex(modes=ADJ_FREQUENCY, freq=0)
if libc.clock_adjtime(CLOCK_REALTIME, ctypes.byref(t)) < 0:
    sys.exit("clock_adjtime(ADJ_FREQUENCY): errno %d" % ctypes.get_errno())
t = timex(modes=ADJ_SETOFFSET | ADJ_NANO, time=timeval(0, int(sys.argv[1])))
if libc.clock_adjtime(CLOCK_REALTIME, ctypes.byref(t)) < 0:
    sys.exit("clock_adjtime(ADJ_SETOFFSET): errno %d" % ctypes.get_errno())
EOF

{
  echo "date: $(date -u +%Y-%m-%dT%H:%M:%SZ)"
  echo "kernel: $(uname -r)"
  echo "model: $(tr -d '\0' < /proc/device-tree/model 2>/dev/null || echo unknown)"
  echo "anyway: $("$anyway" --version 2>&1)"
  echo "phc2sys: $(phc2sys -v 2>&1 || echo none)"
  echo "phc: $phc; TAI-UTC: $utc s; configs: $configs; rounds: $rounds; seconds: $seconds"
  echo "perturb: $perturb; rt: $rt; second judge: ${judge2:-none}; start offset: $first ns"
  echo "machine log on CPU: ${logcpu:-none}; the programs on: ${others:-all}"
  echo "pcie_aspm: $(cat /sys/module/pcie_aspm/parameters/policy 2>/dev/null || echo unknown)"
  echo "governor: $(cat /sys/devices/system/cpu/cpu0/cpufreq/scaling_governor 2>/dev/null || echo unknown)"
  echo "temp_mC: $(cat /sys/class/thermal/thermal_zone0/temp 2>/dev/null || echo unknown)"
} > "$out/about.txt"
cat "$out/about.txt"

prefix=""
[ "$rt" -eq 0 ] || prefix="chrt -f 50"
pin=""
[ -z "$logcpu" ] || pin="taskset -c $others"
prefix="$pin $prefix"
# The card's clock as a device, for the log of its frequency.
case "$phc" in
  /dev/*) phcdev=$phc ;;
  *) phcdev=$(ls -d "/sys/class/net/$phc/device/ptp/"ptp* 2>/dev/null | head -n 1)
     phcdev=${phcdev:+/dev/${phcdev##*/}} ;;
esac

# run ROUND CONFIG
run() {
  tag="r$1-$2"
  echo "run $tag: $seconds s ($(date -u +%H:%M:%S))"
  [ "$perturb" -eq 0 ] || python3 -I "$out/perturb.py" 50000
  case "$2" in
    l1) $prefix phc2sys -s "$phc" -c CLOCK_REALTIME -O "-$utc" -R 1 -N 5 -m -q > "$out/$tag.self.txt" 2>&1 & ;;
    l8) $prefix phc2sys -s "$phc" -c CLOCK_REALTIME -O "-$utc" -R 8 -N 5 -m -q > "$out/$tag.self.txt" 2>&1 & ;;
    a1) $prefix "$anyway" phc sys --servo adaptive --phc "$phc" --utc-offset "$utc" > "$out/$tag.self.txt" 2>&1 & ;;
    a8) $prefix "$anyway" phc sys --servo adaptive --phc "$phc" --utc-offset "$utc" --interval 0.125 > "$out/$tag.self.txt" 2>&1 & ;;
    a8m) $prefix "$anyway" phc sys --servo adaptive --phc "$phc" --utc-offset "$utc" --interval 0.125 \
           --samples 24 --estimator mean > "$out/$tag.self.txt" 2>&1 & ;;
    k1) $prefix "$anyway" phc sys --phc "$phc" --utc-offset "$utc" --servo kalman > "$out/$tag.self.txt" 2>&1 & ;;
    p1) $prefix "$anyway" phc sys --phc "$phc" --utc-offset "$utc" --servo pi > "$out/$tag.self.txt" 2>&1 & ;;
  esac
  pid=$!
  if [ -n "$logcpu" ]; then
    python3 -I "$logger" --cpu "$logcpu" ${phcdev:+--phc "$phcdev"} > "$out/$tag.machine.txt" 2>&1 &
    lpid=$!
  fi
  jpid=""
  if [ -n "$judge2" ]; then
    (sleep 0.56; exec $pin "$anyway" phc offset --phc "$phc" --samples 24 --brackets --method "$judge2" \
      --utc-offset "$utc" --count "$((seconds - 1))" > "$out/$tag.judge2.txt" 2>/dev/null) &
    jpid=$!
  fi
  $pin "$anyway" phc offset --phc "$phc" --samples 24 --brackets --utc-offset "$utc" \
    --count "$seconds" > "$out/$tag.judge.txt" 2>/dev/null || true
  [ -z "$jpid" ] || wait "$jpid" || true
  stop_run
  echo "temp_mC $(cat /sys/class/thermal/thermal_zone0/temp 2>/dev/null || echo -)" >> "$out/$tag.judge.txt"
  sleep 5
}

set -- $configs
nconfigs=$#
ran=0
r=1
while [ "$r" -le "$rounds" ]; do
  # Rotate the order by one each round.
  i=0
  while [ "$i" -lt "$nconfigs" ]; do
    k=$(( (i + r - 1) % nconfigs + 1 ))
    eval "c=\${$k}"
    run "$r" "$c"
    ran=$((ran + 1))
    i=$((i + 1))
  done
  r=$((r + 1))
done

# Every configuration of every round must have run and been judged.
missing=""
r=1
while [ "$r" -le "$rounds" ]; do
  for c in $configs; do
    [ -s "$out/r$r-$c.judge.txt" ] || missing="$missing r$r-$c"
    [ -z "$judge2" ] || [ -s "$out/r$r-$c.judge2.txt" ] || missing="$missing r$r-$c(judge2)"
    [ -z "$logcpu" ] || [ -s "$out/r$r-$c.machine.txt" ] || missing="$missing r$r-$c(machine)"
  done
  r=$((r + 1))
done
restore
if [ -n "$missing" ] || [ "$ran" -ne $((rounds * nconfigs)) ]; then
  echo "ptp-perf-compare: $ran of $((rounds * nconfigs)) runs made; missing or empty:$missing" >&2
  exit 1
fi
echo "files in $out; report: python3 -I scripts/ptp-perf-report.py $out"
