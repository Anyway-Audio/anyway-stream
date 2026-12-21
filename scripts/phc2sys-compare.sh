#!/bin/sh
# SPDX-License-Identifier: AGPL-3.0-or-later
# Copyright (C) 2026 Chase Fiore
#
# Compares `anyway phc sys` with linuxptp's phc2sys at keeping the system
# clock (CLOCK_REALTIME) in step with a network card's PTP hardware clock,
# on one Linux machine whose card has one (an Intel i210/i226, a Raspberry
# Pi 5 built-in port).
#
#   sudo scripts/phc2sys-compare.sh --anyway PATH --phc /dev/ptpN|IFACE
#        [--seconds N] [--settle N] [--servo kalman|pi] [--samples N]
#        [--utc-offset S] [--aba] [--stop-time-daemons] [--force] [--out DIR]
#
# Each run steers the system clock for --seconds (default 600) while
# `anyway phc offset`, which changes nothing, measures the system clock
# against the card's clock once a second; the same measure judges both
# programs. Runs, one after another:
#   A  anyway phc sys --phc PHC --samples N --servo SERVO --utc-offset S
#   B  phc2sys -s PHC -c CLOCK_REALTIME -O -S -R 1 -N N -m -q  (-O: minus S)
#   A  again, with --aba (so that a drift of the card's clock over the
#      half hour shows)
# and prints, for each, the median and 99th percentile of |offset| after
# --settle seconds (default 60), over the whole run, and as the program
# reported it itself.
#
# Steering the system clock needs root: run it with sudo. It refuses while
# chronyd, ntpd or systemd-timesyncd runs, as both programs would fight
# them; with --stop-time-daemons it stops those that run (systemctl) and
# starts them again when it ends, even on Ctrl-C. It also refuses when the
# card's clock is more than a second from the system clock (on TAI − UTC
# S), as following it would put the system clock that far wrong;
# --force runs anyway. No PTP is sent.

set -eu

usage() {
  sed -n '5,32p' "$0" | sed 's/^# \{0,1\}//'
}

anyway="" phc="" seconds=600 settle=60 servo=kalman samples=5 utc=37
aba=0 stop_daemons=0 force=0 out=""
while [ $# -gt 0 ]; do
  case "$1" in
    --anyway) anyway=$2; shift 2 ;;
    --phc) phc=$2; shift 2 ;;
    --seconds) seconds=$2; shift 2 ;;
    --settle) settle=$2; shift 2 ;;
    --servo) servo=$2; shift 2 ;;
    --samples) samples=$2; shift 2 ;;
    --utc-offset) utc=$2; shift 2 ;;
    --aba) aba=1; shift ;;
    --stop-time-daemons) stop_daemons=1; shift ;;
    --force) force=1; shift ;;
    --out) out=$2; shift 2 ;;
    -h|--help) usage; exit 0 ;;
    *) echo "unknown argument: $1" >&2; usage >&2; exit 2 ;;
  esac
done

die() { echo "phc2sys-compare: $*" >&2; exit 1; }

[ -n "$anyway" ] && [ -x "$anyway" ] || die "--anyway PATH: the anyway binary"
[ -n "$phc" ] || die "--phc /dev/ptpN or the card's interface"
command -v phc2sys >/dev/null || die "phc2sys (linuxptp) is not installed"
[ "$(id -u)" -eq 0 ] || die "steering the system clock needs root: run it with sudo"
[ "$settle" -lt "$seconds" ] || die "--settle must be shorter than --seconds"
case "$servo" in kalman|pi) ;; *) die "--servo kalman or pi" ;; esac

out=${out:-phc2sys-compare-$(date -u +%Y%m%dT%H%M%SZ)}
mkdir -p "$out"

# Programs that steer the system clock.
daemons="chrony chronyd ntp ntpd ntpsec systemd-timesyncd"
stopped=""
# The run in the background, if any: stopped on any way out.
pid=""
stop_run() {
  [ -n "$pid" ] || return 0
  # TERM, not INT: a background job of a non-interactive shell ignores
  # SIGINT. Both programs stop cleanly on TERM.
  kill -TERM "$pid" 2>/dev/null || true
  n=0
  while kill -0 "$pid" 2>/dev/null && [ "$n" -lt 50 ]; do
    sleep 0.1
    n=$((n + 1))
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

# The card's clock must already be about right.
first=$("$anyway" phc offset --phc "$phc" --samples "$samples" --count 1 --utc-offset "$utc" 2>/dev/null |
  sed -n 's/.*offset_ns=\(-\{0,1\}[0-9]*\).*/\1/p')
[ -n "$first" ] || die "could not read $phc against the system clock"
abs_first=${first#-}
if [ "$abs_first" -gt 1000000000 ] && [ "$force" -eq 0 ]; then
  die "the system clock is $first ns from $phc (TAI - UTC $utc s): following it would move the system clock that far; set the card's clock first, or pass --force"
fi

{
  echo "date: $(date -u +%Y-%m-%dT%H:%M:%SZ)"
  echo "kernel: $(uname -r)"
  echo "anyway: $("$anyway" --version 2>&1)"
  echo "phc2sys: $(phc2sys -v 2>&1)"
  echo "phc: $phc; samples: $samples; servo: $servo; TAI-UTC: $utc s"
  echo "seconds: $seconds; settle: $settle; start offset: $first ns"
} > "$out/about.txt"
cat "$out/about.txt"

# run NAME: one run of NAME (anyway or phc2sys), judged.
run() {
  name=$1 tag=$2
  echo "run $tag: $name, $seconds s"
  case "$name" in
    anyway)
      "$anyway" phc sys --phc "$phc" --samples "$samples" --servo "$servo" \
        --utc-offset "$utc" > "$out/$tag.self.txt" 2>&1 &
      ;;
    phc2sys)
      phc2sys -s "$phc" -c CLOCK_REALTIME -O "-$utc" -R 1 -N "$samples" -m -q \
        > "$out/$tag.self.txt" 2>&1 &
      ;;
  esac
  pid=$!
  "$anyway" phc offset --phc "$phc" --samples "$samples" --utc-offset "$utc" \
    --count "$seconds" > "$out/$tag.judge.txt" 2>/dev/null || true
  stop_run
  sleep 5
}

# stats FILE SKIP: "median p99 n" of |offset_ns| after SKIP lines.
stats() {
  sed -n 's/.*offset_ns=\(-\{0,1\}[0-9][0-9]*\).*/\1/p' "$1" | tail -n "+$(( $2 + 1 ))" |
    tr -d '-' | sort -n | awk '{ v[NR] = $1 }
      END {
        if (NR == 0) { print "- - 0"; exit }
        m = (NR % 2) ? v[(NR + 1) / 2] : (v[NR / 2] + v[NR / 2 + 1]) / 2
        i = int(NR * 0.99 + 0.999999); if (i < 1) i = 1; if (i > NR) i = NR
        print m, v[i], NR
      }'
}

# self_stats FILE NAME: the program's own |offset| figures, after settle.
self_stats() {
  case "$2" in
    anyway)
      sed -n 's/^t=.* offset_ns=\(-\{0,1\}[0-9][0-9]*\).*/offset_ns=\1/p' "$1" > "$1.offsets" ;;
    phc2sys)
      sed -n 's/.* offset *\(-\{0,1\}[0-9][0-9]*\) s[0-9].*/offset_ns=\1/p' "$1" > "$1.offsets" ;;
  esac
  stats "$1.offsets" "$settle"
}

run anyway A1
run phc2sys B
[ "$aba" -eq 1 ] && run anyway A2

restore

printf '\n%-4s %-8s %22s %22s %22s\n' run program "judge after settle" "judge, whole run" "self after settle"
printf '%-4s %-8s %22s %22s %22s\n' "" "" "median/p99 ns (n)" "median/p99 ns (n)" "median/p99 ns (n)"
for tag in A1 B A2; do
  [ -f "$out/$tag.judge.txt" ] || continue
  case "$tag" in B) name=phc2sys ;; *) name=anyway ;; esac
  set -- $(stats "$out/$tag.judge.txt" "$settle"); a="$1/$2 ($3)"
  set -- $(stats "$out/$tag.judge.txt" 0); w="$1/$2 ($3)"
  set -- $(self_stats "$out/$tag.self.txt" "$name"); s="$1/$2 ($3)"
  printf '%-4s %-8s %22s %22s %22s\n' "$tag" "$name" "$a" "$w" "$s" | tee -a "$out/summary.txt"
done
grep -m1 -o 'method=[a-z]*' "$out/A1.judge.txt" | sed 's/^/judge read by /' || true
echo "files in $out"
