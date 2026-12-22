#!/bin/sh
# SPDX-License-Identifier: AGPL-3.0-or-later
# Copyright (C) 2026 Chase Fiore
#
# Checks on real hardware how `anyway ptp` stamps what it sends, on one
# Linux machine whose card has a PTP hardware clock (a Raspberry Pi 5's
# built-in port), and says PASS or FAIL for each part.
#
#   sudo sh scripts/ptp-tx-stamps-check.sh --anyway PATH --interface IFACE
#        [--domain 110] [--seconds 120] [--parts abcd] [--out DIR]
#
#   a  on IFACE, card stamps off: this clock serves on a P2P port, so Syncs
#      and Pdelay_Reqs go out. Every one stamped by the kernel.
#   b  the same with card stamps required. Every one stamped by the card.
#   c  over a veth pair in a namespace of its own (nothing on the network):
#      ptp4l leads, this clock follows by Delay_Req. Locked, a path delay
#      above 0, none measured below 0.
#   d  the same with peer delay on both sides (ptp4l -P): each measures the
#      link above 0 and steadily, none below 0.
#   e  only when asked for (--parts e): on IFACE, card stamps required,
#      following a ptp4l -P that is already leading on another machine:
#        sudo ptp4l -i IFACE -4 -H -P -m --domainNumber 110
#             --serverOnly 1 --free_running 1
#
# In c and d ptp4l's time is this machine's system clock. While something
# slews that clock (a time daemon, or the rest of its last correction, which
# the kernel works off for minutes after the daemon stopped) the leader's
# rate changes and the delays say nothing. The clock's rate is read against
# the raw one before each of them and every second during it: a change of
# over 1 ppm makes the part INVALID, and before it the part is not run.
# Stop the time daemon first (systemctl stop systemd-timesyncd, or chrony).
# Exit: 0 all passed, 1 a part failed, 3 none failed but one was INVALID.
#
# Parts a, b and e send PTP on the network, on --domain only; domain 0 is
# refused. No clock is set or steered: ptp4l runs with free_running, and
# anyway ptp without --ptp-steer-card-clock. Needs root (ports 319 and
# 320, the card's setting, the namespace), linuxptp for c, d and e,
# python3 for c and d, and nothing else on those ports.
set -eu
die() { echo "ptp-tx-stamps-check: $*" >&2; exit 2; }
anyway="" iface="" domain=110 seconds=120 parts=abcd out=""
while [ $# -gt 0 ]; do
  case "$1" in
    --anyway) anyway=$2; shift 2 ;;
    --interface) iface=$2; shift 2 ;;
    --domain) domain=$2; shift 2 ;;
    --seconds) seconds=$2; shift 2 ;;
    --parts) parts=$2; shift 2 ;;
    --out) out=$2; shift 2 ;;
    *) sed -n '5,38p' "$0" | sed 's/^# \{0,1\}//'; exit 2 ;;
  esac
done
[ -x "$anyway" ] || die "--anyway PATH: the anyway binary"
case "$anyway" in */*) ;; *) anyway=./$anyway ;; esac
[ "$domain" -ge 1 ] && [ "$domain" -le 127 ] || die "--domain 1 to 127, never 0"
[ "$seconds" -ge 40 ] || die "--seconds 40 or more"
[ "$(id -u)" -eq 0 ] || die "run it with sudo"
if ss -Hlun 2>/dev/null | awk '{print $4}' | grep -qE ':(319|320)$'; then
  die "something else is on PTP's ports (ss -lunp shows it): stop it first"
fi
address=""
case "$parts" in *[abe]*)
  [ -n "$iface" ] || die "--interface: the card's"
  address=$(ip -4 -o addr show dev "$iface" scope global | awk '{sub("/.*", "", $4); print $4; exit}')
  [ -n "$address" ] || die "$iface has no IPv4 address"
esac
out=${out:-tx-stamps-$(date -u +%Y%m%dT%H%M%SZ)}
mkdir -p "$out"
ns=anyway-tx-$$
ptp4l_pid=""
clean() {
  [ -z "${clock_pid:-}" ] || { kill "$clock_pid" 2>/dev/null || true; clock_pid=""; }
  [ -z "$ptp4l_pid" ] || { kill "$ptp4l_pid" 2>/dev/null || true; wait "$ptp4l_pid" 2>/dev/null || true; ptp4l_pid=""; }
  ip netns del "$ns" 2>/dev/null || true
  ip link del anywaytx0 2>/dev/null || true
}
trap clean EXIT
trap 'exit 130' INT
trap 'exit 143' TERM

ours() { # part address flags...
  part=$1 at=$2; shift 2
  "$anyway" --interface "$at" --domain "$domain" "$@" ptp --measure \
    --seconds "$seconds" > "$out/$part.log" 2> "$out/$part.err" ||
    { echo "part $part: anyway ptp failed:"; tail -n 5 "$out/$part.err"; }
}

pair() { # ptp4l's flags: a veth pair, ptp4l leading at the far end
  ip netns add "$ns"
  ip link add anywaytx0 type veth peer name anywaytx1 netns "$ns"
  ip addr add 198.51.100.1/24 dev anywaytx0
  ip netns exec "$ns" ip addr add 198.51.100.2/24 dev anywaytx1
  ip link set anywaytx0 up
  ip netns exec "$ns" ip link set anywaytx1 up
  ip netns exec "$ns" ptp4l -i anywaytx1 -4 -S -m "$@" --domainNumber "$domain" \
    --serverOnly 1 --priority1 100 --free_running 1 --summary_interval 0 \
    --uds_address="$(cd "$out" && pwd)/ptp4l" \
    --uds_ro_address="$(cd "$out" && pwd)/ptp4lro" > "$out/ptp4l.log" 2>&1 &
  ptp4l_pid=$!
  sleep 1
}

# The system clock's rate, read only: nothing is set.
cat > "$out/clock.py" <<'PY'
import ctypes, ctypes.util, sys, time


class Timex(ctypes.Structure):
    _fields_ = [("modes", ctypes.c_uint), ("offset", ctypes.c_long), ("freq", ctypes.c_long),
                ("maxerror", ctypes.c_long), ("esterror", ctypes.c_long), ("status", ctypes.c_int),
                ("rest", ctypes.c_long * 40)]


LIMIT_PPM = 1.0
SPAN = 10  # readings, one a second, that a rate is measured over


def record(seconds, path):
    libc = ctypes.CDLL(ctypes.util.find_library("c") or "libc.so.6", use_errno=True)
    raw, real = time.CLOCK_MONOTONIC_RAW, time.CLOCK_REALTIME
    end = time.monotonic() + seconds
    with open(path, "w", encoding="ascii") as f:
        while True:
            best = None
            for _ in range(9):
                a = time.clock_gettime_ns(raw)
                b = time.clock_gettime_ns(real)
                c = time.clock_gettime_ns(raw)
                if best is None or c - a < best[0]:
                    best = (c - a, a + (c - a) // 2, b)
            t = Timex(modes=0)
            if libc.adjtimex(ctypes.byref(t)) < 0:
                sys.exit("adjtimex: errno %d" % ctypes.get_errno())
            left = t.offset if t.status & 0x2000 else t.offset * 1000
            f.write("%d %d %.3f %d\n" % (best[1], best[2], t.freq / 65536, left))
            f.flush()
            if time.monotonic() >= end:
                return
            time.sleep(1)


def judge(path):
    rows = [[float(x) if "." in x else int(x) for x in line.split()] for line in open(path)]
    if len(rows) <= SPAN:
        print("the system clock was read only %d times" % len(rows))
        return 3
    rates = [((b[1] - a[1]) - (b[0] - a[0])) / (b[0] - a[0]) * 1e6 for a, b in zip(rows, rows[SPAN:])]
    move = max(rates) - min(rates)
    print("the system clock's rate moved by %.2f ppm (%.2f to %.2f); up to %.3f ms were left to slew"
          % (move, min(rates), max(rates), max(abs(x[3]) for x in rows) / 1e6))
    return 3 if move > LIMIT_PPM else 0


if sys.argv[1] == "record":
    record(float(sys.argv[2]), sys.argv[3])
else:
    sys.exit(judge(sys.argv[2]))
PY
invalid=0
clock_pid=""
# Whether the system clock is left alone now; else part $1 is not run.
clock_ready() {
  python3 -I "$out/clock.py" record 20 "$out/$1.clock-before.txt"
  if said=$(python3 -I "$out/clock.py" judge "$out/$1.clock-before.txt"); then return 0; fi
  echo "part $1: INVALID, not run: $said" | tee -a "$out/result.txt"
  invalid=1
  return 1
}
clock_watch() { python3 -I "$out/clock.py" record "$seconds" "$out/$1.clock.txt" & clock_pid=$!; }
# Whether it was left alone during part $1; else nothing is judged of it.
clock_was_steady() {
  wait "$clock_pid" 2>/dev/null || true
  clock_pid=""
  if said=$(python3 -I "$out/clock.py" judge "$out/$1.clock.txt"); then echo "part $1: $said" | tee -a "$out/result.txt"; return 0; fi
  echo "part $1: INVALID: $said" | tee -a "$out/result.txt"
  invalid=1
  return 1
}

failed=0
# judge PART MODE: the conditions on the log's `measure` lines, the first
# 20 s left out (the start, and the lock).
judge() {
  awk -v part="$1" -v mode="$2" '
    function num(name,   i, kv) {
      for (i = 2; i <= NF; i++) { split($i, kv, "="); if (kv[1] == name) return kv[2] }
      return "none"
    }
    function check(ok, text) { printf "  %s  %s\n", ok ? "ok  " : "FAIL", text; if (!ok) bad = 1 }
    function sort(a, n,   i, j, t) {
      for (i = 2; i <= n; i++) { t = a[i]; for (j = i - 1; j >= 1 && a[j] > t; j--) a[j + 1] = a[j]; a[j + 1] = t }
    }
    /^measure / {
      n++; if (n <= 20) next
      m++
      card = num("tx_card"); kernel = num("tx_kernel"); middle = num("tx_middle")
      dropped = num("tx_dropped"); missed = num("tx_missed")
      if (m == 1) { card0 = card; kernel0 = kernel }
      neg = num("negative_delays"); nlink = num("negative_link_delays")
      if (num("locked") == "true") locked++
      d = num(mode ~ /peer/ ? "link_delay_ns" : "delay_ns")
      if (d ~ /^-?[0-9]+$/) v[++k] = d + 0
    }
    END {
      print "part " part ":"
      check(m >= 15, m " measurements after the first 20 s")
      # Serving: eight Syncs and a Pdelay_Req a second. Fewer: it does not
      # serve (a better clock on the domain, or a link it refuses).
      least = mode ~ /serve/ ? 5 * m : m / 2
      if (mode ~ /card/) {
        check(card - card0 >= least, "the card stamped " card - card0 " (tx_card rising)")
        check(missed == 0, "tx_missed " missed)
        check(kernel == 0, "tx_kernel " kernel)
      } else {
        check(kernel - kernel0 >= least, "the kernel stamped " kernel - kernel0 " (tx_kernel rising)")
        check(card == 0, "tx_card " card)
      }
      check(middle == 0, "tx_middle " middle)
      check(dropped == 0, "tx_dropped " dropped)
      if (mode ~ /follow/) {
        check(locked >= 0.9 * m, "locked in " locked + 0 " of " m)
        if (mode ~ /peer/) check(nlink == 0, "negative_link_delays " nlink)
        else check(neg == 0, "negative_delays " neg)
        sort(v, k)
        lo = v[int(k * 0.05) + 1]; mid = v[int(k / 2) + 1]; hi = v[int(k * 0.95) + (k * 0.95 == int(k * 0.95) ? 0 : 1)]
        check(k > 0 && v[1] > 0, "delay above 0: least " v[1] ", median " mid ", most " v[k] " ns")
        check(k > 0 && hi - lo <= (mid > 2000 ? mid : 2000), "steady: 5 % to 95 % within " hi - lo " ns")
      }
      print "part " part ": " (bad ? "FAIL" : "PASS")
      exit bad
    }' "$out/$1.log" | tee -a "$out/result.txt"
  grep -q "^part $1: PASS" "$out/result.txt" || failed=1
}

{ date -u; uname -r; "$anyway" --version; ptp4l -v 2>&1 || true
  [ -z "$iface" ] || ethtool -T "$iface" 2>/dev/null || true; } > "$out/about.txt"
: > "$out/result.txt"
serve="--grandmaster --priority1 100 --ptp-delay-mechanism p2p"
case "$parts" in *a*)
  # shellcheck disable=SC2086
  ours a "$address" $serve --ptp-hardware-timestamps off
  judge a kernel-serve ;;
esac
case "$parts" in *b*)
  # shellcheck disable=SC2086
  ours b "$address" $serve --ptp-hardware-timestamps required
  judge b card-serve ;;
esac
case "$parts" in *c*)
  if clock_ready c; then
    pair -E
    clock_watch c
    ours c 198.51.100.1 --no-serve
    steady=0
    clock_was_steady c || steady=1
    cp "$out/ptp4l.log" "$out/c.ptp4l.log"; clean
    [ "$steady" -ne 0 ] || judge c kernel-follow
  fi ;;
esac
case "$parts" in *d*)
  if clock_ready d; then
    pair -P
    clock_watch d
    ours d 198.51.100.1 --no-serve --ptp-delay-mechanism p2p &
    ours_pid=$!
    sleep $((seconds - 10))
    # ptp4l's own view of the link, from this clock's answers.
    : > "$out/d.ptp4l-delay.txt"
    i=0
    while [ "$i" -lt 5 ]; do
      ip netns exec "$ns" pmc -u -b 0 -d "$domain" -s "$(cd "$out" && pwd)/ptp4l" "GET PORT_DATA_SET" 2>/dev/null |
        awk '$1 == "peerMeanPathDelay" {print $2; exit}' >> "$out/d.ptp4l-delay.txt"
      i=$((i + 1)); sleep 1
    done
    wait "$ours_pid"
    steady=0
    clock_was_steady d || steady=1
    cp "$out/ptp4l.log" "$out/d.ptp4l.log"; clean
    if [ "$steady" -eq 0 ]; then
      judge d kernel-follow-peer
      theirs=$(sort -n "$out/d.ptp4l-delay.txt" | sed -n 1p)
      if [ -n "$theirs" ] && [ "$theirs" -gt 0 ]; then said="part d: ptp4l measures the link at $theirs ns or more: PASS"
      else said="part d: ptp4l measures the link at ${theirs:-nothing}: FAIL"; failed=1; fi
      echo "$said" | tee -a "$out/result.txt"
    fi
  fi ;;
esac
case "$parts" in *e*)
  ours e "$address" --no-serve --ptp-delay-mechanism p2p --ptp-hardware-timestamps required
  judge e card-follow-peer ;;
esac
if [ "$failed" -ne 0 ]; then echo "FAILED (files in $out)"; exit 1; fi
if [ "$invalid" -ne 0 ]; then echo "INVALID in part, nothing failed (files in $out)"; exit 3; fi
echo "ALL PASS (files in $out)"
