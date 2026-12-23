#!/bin/sh
# SPDX-License-Identifier: AGPL-3.0-or-later
# Copyright (C) 2026 Chase Fiore
#
# Two or three builds of `anyway` following one leader at the same time, on the same
# packets, with software stamps, judged by the cards' stamps: which reads the
# leader's time better. Run as root on two machines whose cards have a PTP
# hardware clock (Raspberry Pi 5).
#
#   pi-side.sh leader --iface eth0                              on the first
#   pi-side.sh quiet  --iface eth0 --a PATH --b PATH --out DIR  on the second
#         [--c PATH] [--seconds 3600]
#   pi-side.sh load   ... --nothing-is-recorded yes             the same with
#         traffic, for which it prints two commands to run elsewhere
#
# All on one domain, 110 or --domain (never 0), and it ends if any other
# clock announces there. NO CLOCK IS SET OR STEERED, neither machine's nor a
# card's: the leader hands out its card's time as it is, both builds run as
# `anyway ptp sys --observe`, and the judges only read. A time daemon may go
# on running, but not one that uses the card's stamps. What is changed is the
# card's stamping mode, by ptp4l; it is put back at the end, however that
# comes (not after kill -9 or a power cut: then a restart does it).
set -eu

die() { echo "pi-side.sh: $*" >&2; exit 1; }
usage() { sed -n '5,23p' "$0" >&2; exit 2; }
role=${1:-}
case "$role" in leader|quiet|load) shift ;; *) usage ;; esac
iface=eth0 domain=110 a="" b="" c="" arms="a b" seconds=3600 out="" unrecorded=no
while [ $# -gt 0 ]; do
  case "$1" in
    --iface) iface=$2; shift 2 ;;
    --domain) domain=$2; shift 2 ;;
    --a) a=$2; shift 2 ;;
    --b) b=$2; shift 2 ;;
    --c) c=$2 arms="a b c"; shift 2 ;;
    --seconds) seconds=$2; shift 2 ;;
    --out) out=$2; shift 2 ;;
    --nothing-is-recorded) unrecorded=$2; shift 2 ;;
    *) usage ;;
  esac
done
[ "$(id -u)" -eq 0 ] || die "needs root"
[ "$domain" -gt 0 ] && [ "$domain" -le 127 ] || die "domain 1 to 127"
for tool in ptp4l hwstamp_ctl python3 ethtool; do
  command -v $tool >/dev/null || die "install $tool"
done
pgrep -x ptp4l >/dev/null && die "a ptp4l runs already: stop it first"
address=$(ip -4 -o addr show dev "$iface" | awk '{sub("/.*", "", $4); print $4; exit}')
[ -n "$address" ] || die "$iface has no IPv4 address"
here=$(cd "$(dirname "$0")" && pwd)
tool() { python3 -I "$here/pi-config.py" "$@"; }

if [ "$role" = leader ]; then
  out=$(mktemp -d /run/pi-side.XXXXXX)
else
  [ -x "$a" ] && [ -x "$b" ] || die "--a PATH --b PATH: the anyway binaries"
  [ -z "$c" ] || [ -x "$c" ] || die "--c PATH: the third anyway binary"
  [ -n "$out" ] || die "--out DIR"
  [ -e "$out" ] && die "$out is there already"
  if [ "$role" = load ]; then
    [ "$unrecorded" = yes ] || die "traffic on the network's switch: --nothing-is-recorded yes"
    command -v iperf3 >/dev/null || die "install iperf3"
  fi
  mkdir -p "$out"
  out=$(cd "$out" && pwd)
fi

# The card's stamping mode, "tx_type N" and "rx_filter N", as it is now.
mode() { hwstamp_ctl -i "$iface" 2>/dev/null | awk '$1 == "tx_type" { t = $2 } $1 == "rx_filter" { r = $2 } END { if (t != "" && r != "") print t, r }'; }
before=$(mode)
pids=""
end_all() {
  trap '' INT TERM HUP
  for p in $pids; do kill "$p" 2>/dev/null || true; done
  sleep 2
  for p in $pids; do kill -9 "$p" 2>/dev/null || true; done
  pids=""
}
put_back() {
  end_all
  if [ -n "$before" ] && [ "$(mode)" != "$before" ]; then
    hwstamp_ctl -i "$iface" -t "${before% *}" -r "${before#* }" >/dev/null 2>&1 || true
  fi
  if [ "$(mode)" = "$before" ]; then
    echo "the card's stamping mode is as it was (${before:-not readable})"
  else
    echo "the card's stamping mode was $before and is $(mode)" >&2
  fi
  if [ "$role" = leader ]; then rm -r "$out"; fi
}
trap put_back EXIT
trap 'exit 130' INT TERM HUP

conf() { # priority1, a line more
  printf '[global]\ndomainNumber %s\npriority1 %s\n%s\nfree_running 1\n' "$domain" "$1" "${2:-}"
  printf 'logAnnounceInterval 1\nlogSyncInterval -3\nlogMinDelayReqInterval 0\n'
  # Without freq_est_interval a free-running ptp4l prints an offset every 2 s.
  printf 'time_stamping hardware\nsummary_interval -3\nfreq_est_interval -3\n'
  printf 'uds_address %s/uds\nuds_ro_address %s/uds-ro\n[%s]\n' "$out" "$out" "$iface"
}

if [ "$role" = leader ]; then
  echo "listening 10 s for other clocks on domain $domain"
  other=$(tool others "$address" "$domain" 10)
  [ -z "$other" ] || die "another clock leads on domain $domain: $other"
  conf 10 > "$out/leader.conf"
  ptp4l -f "$out/leader.conf" -m -q > "$out/leader.log" 2>&1 &
  pids=$!
  sleep 15
  grep -q "assuming the grand master role" "$out/leader.log" ||
    die "does not lead: $(tail -1 "$out/leader.log")"
  own=$(sed -n 's/.*selected local clock \([0-9a-f.]*\) .*/\1/p' "$out/leader.log" | tail -1 | tr -d .)
  echo "leading on domain $domain as $own; Ctrl-C ends it"
  # Ends, too, if another clock comes.
  tool others "$address" "$domain" 1000000 "$own" > "$out/others" &
  pids="$pids $!"
  while kill -0 "${pids%% *}" 2>/dev/null; do
    [ -s "$out/others" ] && die "another clock came to domain $domain: $(cat "$out/others")"
    sleep 1
  done
  die "ptp4l ended: $(tail -1 "$out/leader.log")"
fi

bg() { # log, command...
  log=$1; shift
  tool stamp "$@" > "$out/$log" 2>&1 &
  pids="$pids $!"
}
carried() { # bytes in and out of the interface so far
  awk -v i="$iface:" '{ sub(":", ": ") } $1 == i { print $2 ":" $10 }' /proc/net/dev
}

{ date -u; uname -r; for x in $arms; do eval "\"\$$x\" --version; sha256sum \"\$$x\""; done; ptp4l -v; ethtool "$iface" | grep -i speed
  echo "$role, $seconds s"
  cat /sys/devices/system/cpu/cpu0/cpufreq/scaling_governor 2>/dev/null || true
} > "$out/about.txt" 2>&1

echo "listening 10 s for the leader on domain $domain"
leader=$(tool others "$address" "$domain" 10)
[ "$(echo "$leader" | wc -w)" -eq 1 ] || die "one leader wanted on domain $domain, heard: ${leader:-none}"
echo "the leader is $leader"
tool others "$address" "$domain" 1000000 "$leader" > "$out/others" &
pids="$pids $!"
case $(ptp4l -v) in [0-3].*) only="slaveOnly 1" ;; *) only="clientOnly 1" ;; esac
conf 255 "$only" > "$out/judge.conf"
bg judge-net.log ptp4l -f "$out/judge.conf" -m -q
bg judge-sys.log "$b" phc offset --phc "$iface" --samples 24 --interval 0.125 --utc-offset 37
if [ "$role" = load ]; then
  for port in 5201 5202; do
    iperf3 -s -p $port > "$out/iperf-$port.log" 2>&1 &
    pids="$pids $!"
  done
  echo "start the traffic now, the first on the leader, the second on a third machine:"
  echo "  iperf3 -c $address -p 5201 -u -b 400M -l 1400 -t $((seconds + 60)) --bidir"
  echo "  iperf3 -c $address -p 5202 -u -b 400M -l 1400 -t $((seconds + 60)) --bidir"
fi
sleep 20
grep -q "master offset" "$out/judge-net.log" ||
  die "the judge does not follow the leader: $(tail -1 "$out/judge-net.log")"
grep -q "offset_ns=" "$out/judge-sys.log" ||
  die "the card's clock is not read: $(tail -1 "$out/judge-sys.log")"
echo "both judges work"
for x in $arms; do
  eval "program=\$$x"
  bg "$x.log" "$program" --interface "$address" --domain "$domain" \
    --ptp-hardware-timestamps off ptp sys --observe --untraceable \
    --untraceable-limit-ms 0 --utc-offset 37
done
echo "all builds follow; $seconds s from $(date -u +%H:%M:%S) UTC"
i=0
while [ "$i" -lt "$seconds" ]; do
  tool mark "$(carried)" >> "$out/bytes.txt"
  [ -s "$out/others" ] && die "another clock came to domain $domain: $(cat "$out/others")"
  [ "$i" -ne 30 ] || for x in $arms; do
    grep -q "follower=locked" "$out/$x.log" || die "$x has no lock after 30 s: $(tail -1 "$out/$x.log")"
  done
  sleep 10
  i=$((i + 10))
done
# Processor time of the two, clock ticks: the programs are the stampers' children.
for x in $arms; do
  eval "program=\$$x"
  for p in $(pgrep -f "^$program .*--observe"); do
    [ "$(readlink "/proc/$p/exe")" = "$(readlink -f "$program")" ] &&
      echo "$x $(awk '{print $14 + $15}' "/proc/$p/stat") $(getconf CLK_TCK)" >> "$out/cpu.txt"
  done
done
end_all
python3 -I "$here/pi-side-report.py" "$out"
