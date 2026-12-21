#!/bin/sh
# SPDX-License-Identifier: AGPL-3.0-or-later
# Copyright (C) 2026 Chase Fiore
#
# Measures how closely `anyway ptp` follows a PTP leader with software
# timestamps and with the network card's hardware timestamps, on one Linux
# machine whose card has a PTP hardware clock (a Raspberry Pi 5, CM4 or
# CM5 built-in port; an Intel i210 or i226).
#
# It follows only (--no-serve): it never serves time, on any domain.
#
#   scripts/ptp-hw-measure.sh --anyway PATH --interface ADDR [--domain N]
#                             [--seconds N] [--settle N] [--steer] [--out DIR]
#
# Runs, one after another, each for --seconds (default 300):
#   software   --ptp-hardware-timestamps off
#   hardware   --ptp-hardware-timestamps required
#   steered    --ptp-hardware-timestamps required --ptp-steer-card-clock
#              (only with --steer; refused while ptp4l or phc2sys runs, as
#              they may be steering the same clock)
# and prints, for each, from the lines after --settle seconds (default 60)
# of being locked: the median and 99th percentile of |offset| (the last
# Sync from the time followed), the path delay's median and spread, the
# jitter's median, and with hardware stamps the card clock's offset from
# the leader at each Sync (what ptp4l reports as "master offset") and the
# stamps that went missing.
#
# It never runs sudo. Before it, the binary needs leave to bind the PTP
# ports and to set the card up to stamp, and this user to read (and with
# --steer, write) the card's clock; the commands are printed with --help.

set -eu

usage() {
  cat <<'EOF'
Usage: scripts/ptp-hw-measure.sh --anyway PATH --interface ADDR [--domain N]
                                 [--seconds N] [--settle N] [--steer] [--out DIR]

Before running (as an administrator; this script never runs sudo):
  ethtool -T IFACE                     # must list a PTP Hardware Clock
  sudo setcap cap_net_bind_service,cap_sys_nice,cap_net_admin+ep PATH
  sudo setfacl -m u:$USER:r /dev/ptpN  # rw with --steer
(cap_net_admin lets the program set the card up to stamp PTP messages;
instead, set it up once with: sudo hwstamp_ctl -i IFACE -t 1 -r 12)
EOF
}

anyway="" interface="" domain=0 seconds=300 settle=60 steer=0 out=""
while [ $# -gt 0 ]; do
  case "$1" in
    --anyway) anyway=$2; shift 2 ;;
    --interface) interface=$2; shift 2 ;;
    --domain) domain=$2; shift 2 ;;
    --seconds) seconds=$2; shift 2 ;;
    --settle) settle=$2; shift 2 ;;
    --steer) steer=1; shift ;;
    --out) out=$2; shift 2 ;;
    -h|--help) usage; exit 0 ;;
    *) echo "unknown argument: $1" >&2; usage >&2; exit 2 ;;
  esac
done
[ -n "$anyway" ] && [ -n "$interface" ] || { usage >&2; exit 2; }
[ -x "$anyway" ] || { echo "$anyway is not an executable" >&2; exit 2; }
[ -n "$out" ] || out=$(mktemp -d "${TMPDIR:-/tmp}/ptp-hw-measure.XXXXXX")
mkdir -p "$out"

run() { # name, flags...
  name=$1; shift
  echo "== $name: $seconds s, logs in $out/$name.log" >&2
  # shellcheck disable=SC2086
  "$anyway" --interface "$interface" --domain "$domain" --no-serve "$@" \
    ptp --measure --seconds "$seconds" >"$out/$name.log" 2>"$out/$name.err" || {
    echo "   $name failed:" >&2; sed 's/^/   /' "$out/$name.err" >&2; return 0; }
  grep '^PTP' "$out/$name.err" | sed 's/^/   /' >&2 || true
  summarise "$name"
}

# Percentiles over the measure lines locked for at least --settle seconds.
summarise() {
  awk -v name="$1" -v settle="$settle" '
    function field(key,   i, kv) {
      for (i = 2; i <= NF; i++) { split($i, kv, "="); if (kv[1] == key) return kv[2] }
      return "-"
    }
    function abs(x) { return x < 0 ? -x : x }
    function pct(a, n, p,   k) { k = int((n - 1) * p + 0.5) + 1; return a[k] }
    function sort(a, n,   i, j, t) {
      for (i = 2; i <= n; i++) { t = a[i]; for (j = i - 1; j >= 1 && a[j] > t; j--) a[j + 1] = a[j]; a[j + 1] = t }
    }
    $1 != "measure" { next }
    field("locked") != "true" { locked = 0; next }
    { locked++ }
    locked <= settle { next }
    {
      stamping = field("stamping")
      v = field("offset_ns"); if (v != "-") off[++n] = abs(v)
      v = field("delay_ns"); if (v != "-") { d[++nd] = v; ds += v; dss += v * v }
      v = field("jitter_ns"); if (v != "-") j[++nj] = v
      v = field("card_offset_ns"); if (v != "-") c[++nc] = abs(v)
      missed = field("tx_missed"); unstamped = field("rx_unstamped"); fallen = field("fallen_back")
    }
    END {
      if (n == 0) { printf "   %s: no locked measurements after %d s\n", name, settle; exit }
      sort(off, n); sort(d, nd); sort(j, nj)
      printf "   %s (%s stamps, %d s): |offset| median %d ns, p99 %d ns", name, stamping, n, pct(off, n, 0.5), pct(off, n, 0.99)
      if (nd > 0) {
        mean = ds / nd; var = dss / nd - mean * mean; sd = sqrt(var > 0 ? var : 0)
        printf "; delay median %d ns, sd %.0f ns", pct(d, nd, 0.5), sd
      } else printf "; no path delay measured"
      if (nj > 0) printf "; jitter median %d ns", pct(j, nj, 0.5)
      printf "\n"
      if (fallen == "true") printf "   %s: the card stopped stamping; fell back to software stamps\n", name
      if (nc > 0) {
        sort(c, nc)
        printf "   %s: card clock |offset from leader| median %d ns, p99 %d ns; tx stamps missed %s, rx unstamped %s\n",
          name, pct(c, nc, 0.5), pct(c, nc, 0.99), missed, unstamped
      }
    }' "$out/$1.log"
}

run software --ptp-hardware-timestamps off
run hardware --ptp-hardware-timestamps required
if [ "$steer" = 1 ]; then
  if pgrep -x ptp4l >/dev/null 2>&1 || pgrep -x phc2sys >/dev/null 2>&1; then
    echo "== steered: skipped, ptp4l or phc2sys is running and may steer this card's clock" >&2
  else
    run steered --ptp-hardware-timestamps required --ptp-steer-card-clock
  fi
fi
echo "logs: $out" >&2
