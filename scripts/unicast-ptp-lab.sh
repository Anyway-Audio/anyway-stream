#!/usr/bin/env bash
# SPDX-License-Identifier: AGPL-3.0-or-later
# Copyright (C) 2026 Chase Fiore

# PTP by address between two subnets, `anyway ptp` against linuxptp's
# `ptp4l`, in network namespaces with a router between them. No root: each
# case has an unprivileged user namespace of its own, and nothing touches
# a real interface. PTP domain 110, and no clock of the system is steered.
# Linux only.
#
# Usage: scripts/unicast-ptp-lab.sh TARGET-DIR [CASE...]
#
# TARGET-DIR holds `anyway`, such as target/release. Needs linuxptp,
# iproute with `tc`, nft, tcpdump and unshare. The logs go to a new
# directory under ${UNICAST_LAB_DIR:-$HOME/.cache/anyway-unicast-lab},
# which is kept when a case fails.
#
# The lab: 192.0.2.0/24 with the clock `c` (.1) and a neighbour `n` (.7),
# 198.51.100.0/24 with the clocks `s` (.2) and `t` (.3), and the router `r`
# (.254 on both). A case says what it measures and fails when a bound is
# passed. `long` runs only when named, for MINUTES (10) from SEED (1).

set -euo pipefail

all=(follow restart longgrant two moves detour held firewall)

if [ "${1:-}" != --inside ]; then
  [ $# -ge 1 ] || { sed -n '6,24s/^# \{0,1\}//p' "$0"; exit 2; }
  target=$(realpath "$1")
  [ -x "$target/anyway" ] || { echo "unicast-ptp-lab: no anyway in $1" >&2; exit 2; }
  shift
  cases=("${@:-${all[@]}}")
  mkdir -p "${UNICAST_LAB_DIR:=$HOME/.cache/anyway-unicast-lab}"
  work=$(mktemp -d "$UNICAST_LAB_DIR/run.XXXXXX")
  self=$(realpath "$0")
  failed=0
  # One after the other: they are timed.
  for name in "${cases[@]}"; do
    mkdir "$work/$name"
    echo "== $name"
    (cd "$work/$name" && unshare --user --map-root-user --net --mount --pid --fork --kill-child \
      bash "$self" --inside "$name" "$target") || { failed=1; echo "FAILED: $name"; }
  done
  if [ $failed = 0 ]; then rm -rf "$work"; else echo "logs: $work"; fi
  exit $failed
fi

name=$2 anyway=$3/anyway
mount -t tmpfs none /run
mkdir -p /run/netns
for ns in c n s t r; do
  ip netns add $ns
  ip -n $ns link set lo up
done
ip -n r link add br1 type bridge
ip -n r link add br2 type bridge
ip -n r addr add 192.0.2.254/24 dev br1
ip -n r addr add 198.51.100.254/24 dev br2
attach() { # NAMESPACE ADDRESS BRIDGE
  ip link add eth0 netns "$1" type veth peer name "p$1" netns r
  ip -n r link set "p$1" master "$3" up
  ip -n "$1" addr add "$2/24" dev eth0
  ip -n "$1" link set eth0 up
  ip -n "$1" route add default via "${2%.*}.254"
}
attach c 192.0.2.1 br1
attach n 192.0.2.7 br1
attach s 198.51.100.2 br2
attach t 198.51.100.3 br2
ip -n r link set br1 up
ip -n r link set br2 up
ip netns exec r sh -c 'echo 1 >/proc/sys/net/ipv4/ip_forward'
in_ns() { local ns=$1; shift; ip netns exec "$ns" "$@"; }

say() { echo "  $*"; }
fail() { say "FAIL: $*"; tail -n 5 ./*.log >&2; exit 1; }
now() { date +%s.%N; }
since() { awk -v a="$1" -v b="$(now)" 'BEGIN { printf "%.1f", b - a }'; }

# A ptp4l that serves by address: SERVER PRIORITY1 [LINE...]
serve() {
  local ns=$1 priority=$2
  shift 2
  {
    printf '[global]\ndomainNumber 110\nfree_running 1\ntime_stamping software\n'
    printf 'network_transport UDPv4\nunicast_listen 1\ninhibit_multicast_service 1\n'
    printf 'priority1 %s\nuds_address /run/ptp4l-%s\nuds_ro_address /run/ptp4lro-%s\n' \
      "$priority" "$ns" "$ns"
    [ $# = 0 ] || printf '%s\n' "$@"
    printf '[eth0]\n'
  } >"$ns.conf"
  start_server "$ns"
}
declare -A pid
start_server() {
  in_ns "$1" ptp4l -f "$1.conf" -m >>"$1.log" 2>&1 &
  pid[$1]=$!
}
stop() { kill -"${2:-TERM}" "${pid[$1]}" 2>/dev/null || true; wait "${pid[$1]}" 2>/dev/null || true; }
# `anyway ptp` on c, following the addresses given.
follow() {
  local args=()
  for address in "$@"; do args+=(--ptp-unicast-master "$address"); done
  in_ns c "$anyway" --interface 192.0.2.1 --domain 110 "${args[@]}" ptp --measure \
    >c.log 2>c.err &
  pid[c]=$!
}
locked() { tail -n 40 c.log | grep '^measure' | tail -n 1 | grep -q ' locked=true '; }
# Waits until COMMAND succeeds, for SECONDS at most, and says how long.
until_true() {
  local what=$1 most=$2 from
  shift 2
  from=$(now)
  while ! "$@"; do
    awk -v s="$(since "$from")" -v m="$most" 'BEGIN { exit !(s < m) }' ||
      fail "$what: not within $most s"
    sleep 0.1
  done
  say "$what after $(since "$from") s"
}
# Seconds of the last run without a time, from its lines (one a second).
unlocked_since() { awk -v from="$1" '/^measure/ { n++; if (n > from && / locked=false /) bad++ } END { print bad + 0 }' c.log; }
lines() { grep -c '^measure' c.log || true; }
# How far the time followed is from the servers', which give the system's
# UTC as PTP time: the median and the largest, in us, of the last N lines.
truth() {
  grep '^measure.* locked=true ' c.log | tail -n "$1" |
    sed -n 's/.* minus_system_tai_ns=\(-\{0,1\}[0-9]*\).*/\1/p' |
    awk '{ x = $1 + 37e9; print (x < 0 ? -x : x) / 1000 }' | sort -g |
    awk '{ v[NR] = $1 } END { printf "off by %.1f us (median), %.1f us (most), of %d", v[int((NR + 1) / 2)], v[NR], NR }'
}
capture() { in_ns "$1" tcpdump -Z root -i eth0 -w "$1.pcap" -U udp portrange 319-320 or igmp 2>/dev/null & pid[dump]=$!; sleep 0.5; }

case $name in
  follow)
    serve s 100
    capture c
    follow 198.51.100.2
    until_true "locked" 25 locked
    sleep 60
    say "$(truth 50)"
    stop c
    sleep 1
    stop dump
    # Nothing to a group: neither PTP nor a membership report.
    groups=$(tcpdump -Z root -nr c.pcap 'src host 192.0.2.1 and (dst net 224.0.0.0/4 or igmp)' 2>/dev/null | wc -l)
    [ "$groups" = 0 ] || fail "$groups packets to groups"
    last=$(tcpdump -Z root -nr c.pcap 'src host 192.0.2.1 and udp port 320' 2>/dev/null | tail -n 1)
    say "last sent: $last"
    signaling=$(tcpdump -Z root -nr c.pcap 'src host 192.0.2.1 and udp dst port 320' 2>/dev/null | wc -l)
    say "$signaling Signaling messages in all, none to a group"
    after=$(tcpdump -Z root -nr c.pcap 'src host 198.51.100.2' 2>/dev/null | wc -l)
    say "$after messages from the server"
    ;;
  restart)
    serve s 100
    follow 198.51.100.2
    until_true "locked" 25 locked
    sleep 15
    before=$(lines) from=$(now)
    stop s KILL
    start_server s
    sleep 1.5
    until_true "asked again" 6 sh -c 'tail -n 3 c.log | grep -q "clock 198.51.100.2: granted, but no"' || true
    sleep 35
    until_true "locked again" 10 locked
    say "restarted: $(unlocked_since "$before") s without a time in $(since "$from") s"
    [ "$(unlocked_since "$before")" -le 20 ] || fail "too long without a time"
    ;;
  longgrant)
    # The same with the server back as leader at once: nothing but the
    # 300 s grant would keep the clock from its time.
    serve s 100 'announceReceiptTimeout 2' 'logAnnounceInterval -2'
    follow 198.51.100.2
    until_true "locked" 25 locked
    sleep 15
    before=$(lines)
    stop s KILL
    start_server s
    sleep 30
    until_true "locked again" 5 locked
    say "$(unlocked_since "$before") s without a time"
    [ "$(unlocked_since "$before")" -le 9 ] || fail "too long without a time"
    ;;
  two)
    serve s 100
    serve t 110
    follow 198.51.100.2 198.51.100.3
    until_true "locked" 25 locked
    until_true "the better one followed" 25 grep -q 'clock 198.51.100.2: followed' c.log
    until_true "the other known" 25 grep -q 'clock 198.51.100.3: answers, second choice' c.log
    sleep 10
    before=$(lines)
    stop s KILL
    until_true "the second followed" 20 grep -q 'clock 198.51.100.3: followed' c.log
    until_true "locked to it" 10 locked
    sleep 5
    say "$(unlocked_since "$before") s without a time; $(truth 4)"
    ;;
  moves)
    serve s 100
    follow 198.51.100.2
    until_true "locked" 25 locked
    ip -n c addr add 192.0.2.33/24 dev eth0
    ip -n c addr del 192.0.2.1/24 dev eth0
    ip -n c addr show dev eth0 | grep -q 192.0.2.33 || ip -n c addr add 192.0.2.33/24 dev eth0
    ip -n c route replace default via 192.0.2.254
    before=$(lines)
    sleep 25
    until_true "locked from the new address" 10 locked
    say "$(unlocked_since "$before") s without a time"
    ;;
  held)
    in_ns c ptp4l -f /dev/null -i eth0 -m --domainNumber 110 --free_running 1 \
      --time_stamping software --clientOnly 1 --uds_address /run/ptp4l-c \
      --uds_ro_address /run/ptp4lro-c >other.log 2>&1 &
    pid[other]=$!
    sleep 1
    follow 198.51.100.2
    sleep 2
    kill -0 "${pid[c]}" 2>/dev/null && fail "it started beside ptp4l"
    grep -q 'another program on this machine holds PTP port 319' c.err || fail "$(cat c.err)"
    say "refused: $(tail -n 1 c.err | cut -c1-90)..."
    ;;
  detour)
    # A more exact route leads out by another interface, to nowhere: the
    # messages still leave by the one the clock was told to use.
    ip -n c link add d0 type dummy
    ip -n c addr add 203.0.113.1/24 dev d0
    ip -n c link set d0 up
    ip -n c route add 198.51.100.0/24 via 203.0.113.254 dev d0
    serve s 100
    follow 198.51.100.2
    until_true "locked" 25 locked
    ;;
  long)
    # For MINUTES (default 10): loss, delay and reordering on both ways,
    # either server killed and started again, the clock's address changed.
    serve s 100
    serve t 110
    follow 198.51.100.2 198.51.100.3
    until_true "locked" 25 locked
    RANDOM=${SEED:-1} at=1 from=$(now) kills=0 moved=0 up_s=1 up_t=1
    while awk -v s="$(since "$from")" -v m="${MINUTES:-10}" 'BEGIN { exit !(s < m * 60) }'; do
      case $((RANDOM % 8)) in
        0) if [ $up_s$up_t = 11 ]; then stop s KILL; up_s=0; kills=$((kills + 1)); fi ;;
        1) if [ $up_s$up_t = 11 ]; then stop t KILL; up_t=0; kills=$((kills + 1)); fi ;;
        2 | 3)
          [ $up_s = 1 ] || { start_server s; up_s=1; }
          [ $up_t = 1 ] || { start_server t; up_t=1; }
          ;;
        4)
          loss=$((RANDOM % 6)) delay=$((RANDOM % 1000))
          for dev in br1 br2; do
            in_ns r tc qdisc replace dev $dev root netem delay ${delay}us $((delay / 4))us loss $loss%
          done
          ;;
        5) for dev in br1 br2; do in_ns r tc qdisc del dev $dev root 2>/dev/null || true; done ;;
        6)
          next=$((at % 200 + 1))
          ip -n c addr add 192.0.2.$next/24 dev eth0
          ip -n c addr del 192.0.2.$at/24 dev eth0
          ip -n c addr replace 192.0.2.$next/24 dev eth0
          ip -n c route replace default via 192.0.2.254
          at=$next moved=$((moved + 1))
          ;;
        *) ;;
      esac
      sleep $((RANDOM % 15 + 5))
      kill -0 "${pid[c]}" || fail "it ended"
    done
    [ $up_s = 1 ] || start_server s
    for dev in br1 br2; do in_ns r tc qdisc del dev $dev root 2>/dev/null || true; done
    until_true "locked at the end" 40 locked
    say "$kills kills, $moved addresses; $(unlocked_since 30) s of $(lines) without a time; $(truth 100000)"
    groups=$(in_ns c cat /proc/net/igmp | grep -ci '810100E0' || true)
    [ "$groups" = 0 ] || fail "in the PTP group"
    ;;
  firewall)
    in_ns r nft add table ip f
    in_ns r nft 'add chain ip f way { type filter hook forward priority 0; }'
    in_ns r nft add rule ip f way udp dport 319 drop
    serve s 100
    follow 198.51.100.2
    until_true "said" 40 grep -q 'granted, but no Sync comes (a firewall on UDP port 319?)' c.log
    locked && fail "a lock without Syncs"
    in_ns r nft flush ruleset
    until_true "locked once it is open" 30 locked
    ;;
  *) echo "unicast-ptp-lab: no case $name" >&2; exit 2 ;;
esac
