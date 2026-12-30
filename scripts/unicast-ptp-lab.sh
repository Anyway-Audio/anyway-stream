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
# TARGET-DIR holds `anyway`, such as target/release, and, for the cases that
# serve, `examples/unicast_server` (`cargo build -p anyway-stream --features
# test-hooks --example unicast_server`). Needs linuxptp, python3, iproute
# with `tc`, nft, tcpdump and unshare. The logs go to a new
# directory under ${UNICAST_LAB_DIR:-$HOME/.cache/anyway-unicast-lab},
# which is kept when a case fails.
#
# The lab: 192.0.2.0/24 with the clock `c` (.1) and a neighbour `n` (.7),
# 198.51.100.0/24 with the clocks `s` (.2) and `t` (.3), and the router `r`
# (.254 on both). A case says what it measures and fails when a bound is
# passed. `long` runs only when named, for MINUTES (10) from SEED (1).

set -euo pipefail

all=(follow restart longgrant two moves detour held firewall serve neighbour ours standby stranger flood
  longer nodelay remade bridged bridgedserver address nat busy late forged
  limit creep again blind syncs)

if [ "${1:-}" != --inside ]; then
  [ $# -ge 1 ] || { sed -n '6,25s/^# \{0,1\}//p' "$0"; exit 2; }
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

name=$2 anyway=$3/anyway server=$3/examples/unicast_server
export ANYWAY_STREAM_PTP_TEST_ALLOW_NETWORK=1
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
fail() { say "FAIL: $*"; tail -n 5 ./*.log | cut -c1-300 >&2; exit 1; }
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
  for address in "$@"; do args+=(--ptp-unicast-leader "$address"); done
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
# Whether c.log has TEXT since `mark`.
mark() { marked=$(($(wc -l <c.log) + 1)); }
new_line() { tail -n +"$marked" c.log | grep -q "$1"; }
lines() { grep -c '^measure' c.log || true; }
# How far the time followed is from the servers', which give the system's
# time, ptp4l its UTC and ours its TAI: the median and the largest, in us, of
# the last N lines.
truth() {
  grep '^measure.* locked=true ' c.log | tail -n "$1" |
    sed -n 's/.* minus_system_tai_ns=\(-\{0,1\}[0-9]*\).*/\1/p' |
    awk '{ x = $1 < -18e9 ? $1 + 37e9 : $1; print (x < 0 ? -x : x) / 1000 }' | sort -g |
    awk '{ v[NR] = $1 } END { printf "off by %.1f us (median), %.1f us (most), of %d", v[int((NR + 1) / 2)], v[NR], NR }'
}
median() { truth "$1" | sed 's/off by \([0-9.]*\).*/\1/'; }
under() { awk -v a="$1" -v b="$2" 'BEGIN { exit !(a < b) }'; }
last_said() { grep '  clock' c.log | tail -n 1; }
followed_well() { locked && last_said | grep followed | grep -vq 'no answer'; }
# An address moves from a namespace's card to a bridge the card is put in.
to_bridge() { # NAMESPACE ADDRESS
  ip -n "$1" link add br0 type bridge
  ip -n "$1" link set eth0 master br0
  ip -n "$1" link set br0 up
  ip -n "$1" addr del "$2/24" dev eth0
  ip -n "$1" addr add "$2/24" dev br0
  ip -n "$1" route replace default via "${2%.*}.254"
}
# The way between c and the clocks at NET gets a queue of its own; then `way`
# sets how many us longer it is, each way.
own_way() {
  local dev
  for dev in br1 br2; do
    in_ns r tc qdisc add dev $dev root handle 1: prio bands 4
    in_ns r tc qdisc add dev $dev parent 1:4 handle 40: netem delay 0us limit 10000
  done
  in_ns r tc filter add dev br1 parent 1: protocol ip u32 match ip dst 192.0.2.1/32 match ip src "$1" flowid 1:4
  in_ns r tc filter add dev br2 parent 1: protocol ip u32 match ip src 192.0.2.1/32 match ip dst "$1" flowid 1:4
}
way() {
  local dev
  for dev in br1 br2; do
    in_ns r tc qdisc change dev $dev parent 1:4 handle 40: netem delay "$1us" limit 10000
  done
}
# Since line FROM: seconds locked and over 1 ms off, over 3 ms, and the most.
wrong() {
  awk -v from="$1" '/^measure/ { if (++n <= from || !/ locked=true /) next
      match($0, /minus_system_tai_ns=-?[0-9]+/); x = substr($0, RSTART + 20, RLENGTH - 20) + 0
      if (x < -18e9) x += 37e9; if (x < 0) x = -x
      if (x > 1e6) a++; if (x > 3e6) b++; if (x > m) m = x }
    END { printf "%d %d %.2f", a, b, m / 1e6 }' c.log
}
# A follower by multicast beside the server, for comparison: t. Ours leads by
# a time of its own, which leaves the system's by some us a second.
beside() {
  in_ns t "$anyway" --interface 198.51.100.3 --domain 110 --no-serve ptp --measure >t.log 2>t.err &
  pid[t]=$!
}
# How far c and t are from one another: the median and the most, in us, of
# the last N lines, which come within some ms of each other.
apart() {
  local log
  for log in c t; do
    grep '^measure.* locked=true ' $log.log | tail -n "$1" |
      sed -n 's/.* minus_system_tai_ns=\(-\{0,1\}[0-9]*\).*/\1/p' >$log.times
  done
  paste c.times t.times | awk 'NF == 2 { x = $1 - $2; print (x < 0 ? -x : x) / 1000 }' | sort -g |
    awk '{ v[NR] = $1 } END { printf "%.1f us (median), %.1f us (most), of %d", v[int((NR + 1) / 2)], v[NR], NR }'
}
together() { under "$(apart "$1" | sed 's/ us.*//')" 60 || fail "the client has another time than by multicast"; }
# Keeps the processors awake with a process on each that runs only when nothing
# else wants to, until `asleep`. On an idle machine each packet wakes one that
# sleeps, which takes some 100 us, of one follower's packets more than of the
# other's: measured on 2026-12-28, 86 us between the two while the processors
# slept and 4 us while not. They end with the case's process namespace too.
awake=()
awake() {
  local n
  for n in $(seq "$(nproc)"); do
    chrt --idle 0 sh -c 'while :; do :; done' &
    awake+=($!)
  done
}
asleep() {
  kill "${awake[@]}"
  wait "${awake[@]}" 2>/dev/null || true
  awake=()
}
# After what was done to the server's link: whether the client
# got its Syncs, kept its time, and has it right.
compare() {
  local before=$1 to_client to_group
  to_client=$(tcpdump -Z root -nr s.pcap 'src host 198.51.100.2 and dst host 192.0.2.1 and udp port 319' 2>/dev/null | wc -l)
  to_group=$(tcpdump -Z root -nr s.pcap 'src host 198.51.100.2 and dst host 224.0.1.129 and udp port 319' 2>/dev/null | wc -l)
  say "Syncs: $to_client to the client, $to_group to the group; $(unlocked_since "$before") s without a time; off from a multicast follower by $(apart 40)"
  [ "$(unlocked_since "$before")" = 0 ] || fail "the client lost its time"
  [ "$to_client" -gt $((to_group * 9 / 10)) ] || fail "the client was left without Syncs"
  together 40
}
capture() { in_ns "$1" tcpdump -Z root -i eth0 -w "$1.pcap" -U udp portrange 319-320 or igmp 2>/dev/null & pid[dump]=$!; sleep 0.5; }

# Our own server on a namespace: NAMESPACE ADDRESS PRIORITY1 [CLIENT...]
ours() {
  local ns=$1
  shift
  [ -x "$server" ] || fail "no examples/unicast_server"
  echo starting >>"$ns.log"
  in_ns "$ns" "$server" "$@" >>"$ns.log" 2>&1 &
  pid[$ns]=$!
}
# A ptp4l that asks by address: NAMESPACE SERVER...
ask() {
  local ns=$1
  shift
  {
    printf '[global]\ndomainNumber 110\nclientOnly 1\nfree_running 1\ntime_stamping software\n'
    printf 'summary_interval 0\nunicast_req_duration 60\n'
    printf 'uds_address /run/ptp4l-%s\nuds_ro_address /run/ptp4lro-%s\n' "$ns" "$ns"
    printf '[unicast_master_table]\ntable_id 1\nlogQueryInterval 2\n'
    printf 'UDPv4 %s\n' "$@"
    printf '[eth0]\nunicast_master_table 1\n'
  } >"$ns.conf"
  start_server "$ns"
}
leads() { tail -n 1 "$1.log" 2>/dev/null | grep -q '^Leader'; }
# ptp4l's own account of its last N seconds: offset and path delay.
ptp4l_says() { grep 'master offset\|rms' "$1.log" | tail -n 1; }
measures() { [ "$(grep -c 'master offset\|rms' "$1.log")" -ge "$2" ]; }
octets() { in_ns "$1" cat "/sys/class/net/eth0/statistics/$2_bytes"; }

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
    mark
    stop s KILL
    until_true "the second followed" 20 new_line 'clock 198.51.100.3: followed'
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
  serve)
    # ptp4l asks ours, listed, from beyond the router.
    ours s 198.51.100.2 100 192.0.2.1
    until_true "ours leads" 15 leads s
    capture s
    ask c 198.51.100.2
    until_true "ptp4l measures" 30 measures c 1
    sleep 100
    say "$(ptp4l_says c)"
    say "$(tail -n 1 s.log)"
    if grep -i 'timed out\|fault' c.log; then fail "ptp4l lost ours"; fi
    stop c
    sleep 2.5
    tail -n 1 s.log | grep -q 'serves 0 clients ' || fail "ptp4l's cancel was not taken"
    stop dump
    near=$(tcpdump -Z root -vnr s.pcap 'src host 198.51.100.2 and dst host 192.0.2.1' 2>/dev/null |
      paste - - | grep 'ttl 1,' | grep -vc 'delay resp msg' || true)
    # (A Delay_Req sent before its answers are granted, as ptp4l does, is
    # answered as every hybrid one is: with 1.)
    [ "$near" = 0 ] || fail "$near messages to the listed with a time to live of 1"
    ;;
  neighbour)
    # ptp4l asks ours, not listed, on one link. Without the bridge: through
    # it, ptp4l gets two transmit stamps for a message and calls it a fault,
    # with a ptp4l at the other end too (linuxptp 4.4).
    for ns in s t; do ip -n $ns link del eth0; done
    ip link add eth0 netns s type veth peer name eth0 netns t
    ip -n s addr add 198.51.100.2/24 dev eth0
    ip -n t addr add 198.51.100.3/24 dev eth0
    ip -n s link set eth0 up
    ip -n t link set eth0 up
    ours s 198.51.100.2 100
    until_true "ours leads" 15 leads s
    capture s
    ask t 198.51.100.2
    until_true "ptp4l measures" 30 measures t 1
    sleep 60
    say "$(ptp4l_says t)"
    say "$(tail -n 1 s.log)"
    if grep -i 'timed out\|fault' t.log; then fail "ptp4l lost ours"; fi
    # Killed and started again it has its old name, and does not know ours.
    had=$(grep -c 'master offset\|rms' t.log)
    stop t KILL
    start_server t
    until_true "ptp4l, started again, measures" 25 measures t $((had + 1))
    stop dump
    far=$(tcpdump -Z root -vnr s.pcap 'src host 198.51.100.2 and dst host 198.51.100.3' 2>/dev/null | grep -c 'ttl 64' || true)
    [ "$far" = 0 ] || fail "$far messages to a neighbour that could leave the link"
    ;;
  ours)
    ours s 198.51.100.2 100 192.0.2.1
    until_true "ours leads" 15 leads s
    follow 198.51.100.2
    until_true "locked" 10 locked
    sleep 60
    say "follower: $(grep '^measure' c.log | tail -n 1 | grep -o 'minus_system_tai_ns=[-0-9]*'), server: $(tail -n 1 s.log | grep -o 'minus_system_tai_ns=[^;]*')"
    before=$(lines)
    stop s KILL
    ours s 198.51.100.2 100 192.0.2.1
    until_true "ours leads again" 15 leads s
    until_true "locked again" 15 locked
    say "$(unlocked_since "$before") s without a time, 6 of which ours listens before it leads"
    [ "$(unlocked_since "$before")" -le 15 ] || fail "too long without a time"
    ;;
  standby)
    ours s 198.51.100.2 100 192.0.2.1
    ours t 198.51.100.3 110 192.0.2.1
    until_true "one leads" 15 leads s
    follow 198.51.100.2 198.51.100.3
    until_true "locked" 10 locked
    sleep 20
    grep -q 'clock 198.51.100.3: refuses' c.log || fail "the standby did not refuse"
    before=$(lines)
    mark
    stop s KILL
    until_true "the standby followed" 60 new_line 'clock 198.51.100.3: followed'
    until_true "locked to it" 10 locked
    say "$(unlocked_since "$before") s without a time"
    ;;
  stranger)
    # Beyond the router and not listed: not one octet.
    ours s 198.51.100.2 100 192.0.2.1
    until_true "ours leads" 15 leads s
    capture s
    ask n 198.51.100.2
    sleep 30
    stop dump
    asked=$(tcpdump -Z root -nr s.pcap 'src host 192.0.2.7' 2>/dev/null | wc -l)
    out=$(tcpdump -Z root -nr s.pcap 'src host 198.51.100.2 and dst host 192.0.2.7' 2>/dev/null | wc -l)
    say "asked $asked times, answered $out times"
    [ "$asked" -gt 0 ] && [ "$out" = 0 ] || fail "a stranger was answered"
    ;;
  flood)
    # Forged requests from every address of the link, RATE (5000) a second,
    # while a listed clock follows.
    ours s 198.51.100.2 100 192.0.2.1
    until_true "ours leads" 15 leads s
    follow 198.51.100.2
    until_true "locked" 10 locked
    sleep 12
    before=$(lines)
    in0=$(octets s rx) out0=$(octets s tx)
    in_ns t python3 -I - 30 "${RATE:-5000}" <<'PY'
import os, random, socket, struct, sys, time
def total(b):
    s = sum(struct.unpack("!%dH" % (len(b) // 2), b))
    s = (s >> 16) + (s & 0xffff)
    return ~(s + (s >> 16)) & 0xffff
raw = socket.socket(socket.AF_INET, socket.SOCK_RAW, socket.IPPROTO_RAW)
raw.setsockopt(socket.IPPROTO_IP, socket.IP_HDRINCL, 1)
to = socket.inet_aton("198.51.100.2")
# The worst: a forger on the link, who hears the server's name by multicast.
hears = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
hears.bind(("", 320))
hears.setsockopt(socket.IPPROTO_IP, socket.IP_ADD_MEMBERSHIP,
                 socket.inet_aton("224.0.1.129") + socket.inet_aton("198.51.100.3"))
hears.settimeout(10)
name = hears.recv(1500)[20:30]
hears.close()
tlvs = b"".join(struct.pack("!HHBbI", 4, 6, kind << 4, log, 300)
                for kind, log in ((0xb, 0), (0, -3), (9, 0)))
start, seconds, rate, n = time.time(), int(sys.argv[1]), int(sys.argv[2]), 0
while time.time() < start + seconds:
    if n >= (time.time() - start) * rate:
        time.sleep(0.001)
        continue
    source = b"\xc6\x33\x64" + bytes([random.randrange(10, 250)])
    ptp = (struct.pack("!BBHBBH8x4x", 0x0c, 2, 44 + len(tlvs), 110, 0, 0x0400)
           + os.urandom(8) + b"\0\1" + struct.pack("!HBB", n & 0xffff, 5, 0x7f)
           + name + tlvs)
    udp = struct.pack("!HHHH", 320, 320, 8 + len(ptp), 0) + ptp
    head = struct.pack("!BBHHHBBH4s4s", 0x45, 0, 20 + len(udp), 0, 0, 64, 17, 0, source, to)
    head = head[:10] + struct.pack("!H", total(head)) + head[12:]
    raw.sendto(head + udp, ("198.51.100.2", 0))
    n += 1
print("  %d forged requests in %s s" % (n, sys.argv[1]))
PY
    in1=$(octets s rx) out1=$(octets s tx)
    say "octets at the server: $((in1 - in0)) in, $((out1 - out0)) out"
    say "$(tail -n 1 s.log)"
    lost=$(unlocked_since "$before")
    say "the listed clock: $lost s without a time"
    [ "$lost" = 0 ] || fail "the flood cost a client its time"
    [ $((out1 - out0)) -lt $(((in1 - in0) / 2)) ] || fail "more went out than half of what came in"
    ;;
  longer)
    # The way gets 13 ms longer each way after the lock, as after a change of
    # route: no time is taken over it, and it is said. Then 5 ms: followed.
    serve s 100
    follow 198.51.100.2
    until_true "locked" 25 locked
    sleep 20
    say "before: $(truth 10)"
    before=$(lines)
    for dev in br1 br2; do in_ns r tc qdisc replace dev $dev root netem delay 13ms; done
    sleep 40
    say "13 ms longer: $(unlocked_since "$before") s without of $(($(lines) - before)); $(last_said)"
    [ "$(unlocked_since "$before")" -ge 34 ] || fail "locked over a way that is too long"
    last_said | grep -q 'over 10 ms' || fail "it is not said"
    for dev in br1 br2; do in_ns r tc qdisc replace dev $dev root netem delay 5ms; done
    until_true "5 ms longer: locked" 15 locked
    sleep 12
    say "$(truth 8)"
    under "$(median 8)" 300 || fail "the wrong time"
    ;;
  nodelay)
    # A firewall before the better clock passes what it says and not the
    # Delay_Reqs sent to it; a second clock is there.
    in_ns s nft add table ip f
    in_ns s nft 'add chain ip f in { type filter hook input priority 0; }'
    in_ns s nft add rule ip f in udp dport 319 drop
    serve s 100
    serve t 110
    follow 198.51.100.2 198.51.100.3
    until_true "locked to the second" 25 locked
    before=$(lines)
    sleep 75
    say "$(unlocked_since "$before") s without a time after; $(grep '  clock 198.51.100.2' c.log | tail -n 1)"
    [ "$(unlocked_since "$before")" = 0 ] || fail "the time went"
    in_ns s nft flush ruleset
    until_true "open: the better one followed" 90 sh -c 'grep "  clock 198.51.100.2" c.log | tail -n 1 | grep -q followed'
    [ "$(unlocked_since "$before")" -le 2 ] || fail "the change cost $(unlocked_since "$before") s"
    ;;
  remade | bridged)
    # The interface is made again under another index at once, or its address
    # moves to a bridge.
    serve s 100
    follow 198.51.100.2
    until_true "locked" 25 locked
    sleep 5
    before=$(lines)
    if [ "$name" = remade ]; then
      ip -n c link del eth0
      attach c 192.0.2.1 br1
    else
      to_bridge c 192.0.2.1
    fi
    sleep 45
    say "$(unlocked_since "$before") s without a time; $(last_said); $(truth 10)"
    followed_well || fail "not followed"
    [ "$(unlocked_since "$before")" -le 12 ] || fail "too long without a time"
    ;;
  bridgedserver)
    ours s 198.51.100.2 100 192.0.2.1
    until_true "ours leads" 15 leads s
    follow 198.51.100.2
    until_true "locked" 20 locked
    sleep 10
    before=$(lines)
    to_bridge s 198.51.100.2
    sleep 45
    say "$(unlocked_since "$before") s without a time; $(last_said)"
    locked || fail "not followed"
    [ "$(unlocked_since "$before")" -le 8 ] || fail "too long without a time"
    ;;
  address)
    # A stranger beyond the router, by its own address, sends RATE (100)
    # datagrams of one octet a second, from an address that once shared the
    # listed client's lot. The client starts under it, and asks again.
    ip -n n addr add 203.0.113.121/32 dev eth0
    ip -n r route add 203.0.113.121/32 dev br1
    in_ns r sh -c 'for f in /proc/sys/net/ipv4/conf/*/rp_filter; do echo 0 >$f; done'
    ours s 198.51.100.2 100 192.0.2.1
    until_true "ours leads" 15 leads s
    in_ns n python3 -I - 230 "${RATE:-100}" <<'PY' &
import socket, sys, time
s = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
s.bind(("203.0.113.121", 4000))
start, n = time.time(), 0
while time.time() < start + int(sys.argv[1]):
    if n < (time.time() - start) * int(sys.argv[2]):
        s.sendto(b"\x0c", ("198.51.100.2", 320))
        n += 1
    else:
        time.sleep(0.0005)
PY
    sleep 5
    follow 198.51.100.2
    until_true "locked" 10 locked
    before=$(lines)
    sleep 200
    say "$(unlocked_since "$before") s without a time of $(($(lines) - before)); $(tail -n 1 s.log | sed 's/.*; serves/serves/')"
    [ "$(unlocked_since "$before")" = 0 ] || fail "a stranger took the client's time"
    tail -n 1 s.log | grep -q 'from another subnet and not listed' || fail "the stranger was not heard at all"
    ;;
  nat)
    # Through address translation nothing finds its way back to port 319: as
    # the documentation says.
    in_ns r nft add table ip x
    in_ns r nft 'add chain ip x p { type nat hook postrouting priority 100; }'
    in_ns r nft add rule ip x p oifname br2 masquerade
    ours s 198.51.100.2 100 192.0.2.1 198.51.100.254
    until_true "ours leads" 15 leads s
    follow 198.51.100.2
    until_true "said" 40 grep -q 'granted, but no Sync comes' c.log
    if locked; then fail "a lock without Syncs"; fi
    ;;
  busy | late)
    # The server's own link is busy: a bulk transfer fills 100 Mbit/s behind
    # each of the usual queues; or everything it sends waits 10 ms, and no
    # processor sleeps, which would delay one of the two compared.
    [ "$name" = busy ] || awake
    ours s 198.51.100.2 100 192.0.2.1
    until_true "ours leads" 15 leads s
    follow 198.51.100.2
    until_true "locked" 20 locked
    beside
    sleep 15
    for queue in $([ "$name" = busy ] && echo pfifo_fast fq_codel || echo 3 10); do
      before=$(lines)
      capture s
      if [ "$name" = busy ]; then
        in_ns s tc qdisc add dev eth0 root handle 1: htb default 1 r2q 1000
        in_ns s tc class add dev eth0 parent 1: classid 1:1 htb rate 100mbit
        in_ns s tc qdisc add dev eth0 parent 1:1 "$queue"
        in_ns n timeout 50 python3 -I -c 'import socket
listener = socket.create_server(("192.0.2.7", 5001))
to, _ = listener.accept()
while to.recv(1 << 20): pass' &
        sleep 0.5
        in_ns s timeout 45 python3 -I -c 'import socket
to = socket.create_connection(("192.0.2.7", 5001))
while 1: to.sendall(bytes(1 << 16))' &
      else
        in_ns s tc qdisc add dev eth0 root netem delay "${queue}ms"
      fi
      sleep 45
      stop dump
      say "$queue:"
      compare "$before"
      in_ns s tc qdisc del dev eth0 root
      sleep 6
    done
    [ "$name" = busy ] || asleep
    ;;
  forged)
    # The places for neighbours are all taken in the names of machines that
    # are not there, each asking again as a real one would: the listed client
    # loses nothing, and when it ends the places are free within a minute.
    ours s 198.51.100.2 100 192.0.2.1
    until_true "ours leads" 15 leads s
    follow 198.51.100.2
    until_true "locked" 10 locked
    beside
    sleep 12
    before=$(lines)
    in0=$(octets s rx) out0=$(octets s tx)
    in_ns t python3 -I - <<'PY'
import socket, struct, time
def total(b):
    s = sum(struct.unpack("!%dH" % (len(b) // 2), b))
    s = (s >> 16) + (s & 0xffff)
    return ~(s + (s >> 16)) & 0xffff
raw = socket.socket(socket.AF_INET, socket.SOCK_RAW, socket.IPPROTO_RAW)
raw.setsockopt(socket.IPPROTO_IP, socket.IP_HDRINCL, 1)
hears = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
hears.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
hears.bind(("", 320))
hears.setsockopt(socket.IPPROTO_IP, socket.IP_ADD_MEMBERSHIP,
                 socket.inet_aton("224.0.1.129") + socket.inet_aton("198.51.100.3"))
hears.settimeout(10)
name = hears.recv(1500)[20:30]
tlvs = b"".join(struct.pack("!HHBbI", 4, 6, kind << 4, log, 300)
                for kind, log in ((0xb, 0), (0, -4), (9, 0)))
def ask(host):
    ptp = (struct.pack("!BBHBBH8x4x", 0x0c, 2, 44 + len(tlvs), 110, 0, 0x0400)
           + bytes([2, 0, 0, 0xff, 0xfe, 0, 0, host]) + b"\0\1"
           + struct.pack("!HBB", 1, 5, 0x7f) + name + tlvs)
    udp = struct.pack("!HHHH", 320, 320, 8 + len(ptp), 0) + ptp
    head = struct.pack("!BBHHHBBH4s4s", 0x45, 0, 20 + len(udp), 0, 0, 64, 17, 0,
                       socket.inet_aton("198.51.100.%d" % host), socket.inet_aton("198.51.100.2"))
    head = head[:10] + struct.pack("!H", total(head)) + head[12:]
    raw.sendto(head + udp, ("198.51.100.2", 0))
hosts, sent = range(10, 73), 0
for some in range(0, 63, 16):
    for again in range(2):
        for host in hosts[some:some + 16]:
            ask(host)
            sent += 1
            time.sleep(0.02)
        time.sleep(3.2)
end = time.time() + 45
while time.time() < end:
    for host in hosts:
        ask(host)
        sent += 1
        time.sleep(0.2)
print("  %d forged requests" % sent)
PY
    say "octets at the server: $(($(octets s rx) - in0)) in, $(($(octets s tx) - out0)) out; $(tail -n 1 s.log | sed 's/.*; serves/serves/')"
    say "the listed client: $(unlocked_since "$before") s without a time, off from a multicast follower by $(apart 30)"
    [ "$(unlocked_since "$before")" = 0 ] || fail "the listed client lost its time"
    together 30
    sleep 62
    tail -n 1 s.log | grep -q 'serves 1 client ' || fail "still served: $(tail -n 1 s.log)"
    ;;
  limit)
    # The better clock is 10.4 ms away, just over what is taken; a second one
    # is near: the two do not take turns.
    serve s 100
    serve t 110
    own_way 198.51.100.2/32
    way 10400
    follow 198.51.100.2 198.51.100.3
    until_true "locked" 30 locked
    sleep 20
    before=$(lines)
    sleep 200
    say "$(unlocked_since "$before") s without a time of $(($(lines) - before)); $(grep '  clock 198.51.100.2' c.log | tail -n 1)"
    [ "$(unlocked_since "$before")" = 0 ] || fail "the time went"
    ;;
  creep | again)
    # The way grows by 0.9 ms every 2 s to 8.1 ms, three times; or it is too
    # long for 9 s and right for 9 s, eight times. Seconds locked and wrong.
    serve s 100
    own_way 198.51.100.0/24
    follow 198.51.100.2
    until_true "locked" 25 locked
    sleep 20
    before=$(lines)
    if [ "$name" = creep ]; then
      for _ in 1 2 3; do
        for step in 1 2 3 4 5 6 7 8 9; do way $((step * 900)); sleep 2; done
        sleep 20
        way 0
        sleep 10
      done
    else
      for _ in 1 2 3 4 5 6 7 8; do way 12000; sleep 9; way 0; sleep 9; done
    fi
    read -r over1 over3 most <<<"$(wrong "$before")"
    say "of $(($(lines) - before)) s: $(unlocked_since "$before") without a time; locked and over 1 ms off $over1, over 3 ms $over3, $most ms at most"
    [ "$over3" = 0 ] && [ "$over1" -le 6 ] || fail "locked with the wrong time"
    locked || fail "not locked at the end"
    ;;
  blind)
    # From beyond the router, where that lets it through: requests in a
    # neighbour's name that do not name the clock, again and again.
    in_ns r sh -c 'for f in /proc/sys/net/ipv4/conf/*/rp_filter; do echo 0 >$f; done'
    ours s 198.51.100.2 100
    until_true "ours leads" 15 leads s
    in_ns t tcpdump -Z root -i eth0 -w t.pcap -U udp portrange 319-320 and dst host 198.51.100.3 2>/dev/null &
    pid[dump]=$!
    sleep 1
    in_ns n python3 -I - <<'PY'
import socket, struct, time
def total(b):
    s = sum(struct.unpack("!%dH" % (len(b) // 2), b))
    s = (s >> 16) + (s & 0xffff)
    return ~(s + (s >> 16)) & 0xffff
raw = socket.socket(socket.AF_INET, socket.SOCK_RAW, socket.IPPROTO_RAW)
raw.setsockopt(socket.IPPROTO_IP, socket.IP_HDRINCL, 1)
tlvs = b"".join(struct.pack("!HHBbI", 4, 6, kind << 4, log, 300)
                for kind, log in ((0xb, 0), (0, -4), (9, 0)))
ptp = (struct.pack("!BBHBBH8x4x", 0x0c, 2, 44 + len(tlvs), 110, 0, 0x0400)
       + bytes([2, 0, 0, 0xff, 0xfe, 0, 0, 3]) + b"\0\1"
       + struct.pack("!HBB", 1, 5, 0x7f) + b"\xff" * 10 + tlvs)
udp = struct.pack("!HHHH", 320, 320, 8 + len(ptp), 0) + ptp
head = struct.pack("!BBHHHBBH4s4s", 0x45, 0, 20 + len(udp), 0, 0, 64, 17, 0,
                   socket.inet_aton("198.51.100.3"), socket.inet_aton("198.51.100.2"))
head = head[:10] + struct.pack("!H", total(head)) + head[12:]
for _ in range(5):
    raw.sendto(head + udp, ("198.51.100.2", 0))
    time.sleep(4)
PY
    sleep 20
    stop dump
    got=$(tcpdump -Z root -nr t.pcap 2>/dev/null | wc -l)
    syncs=$(tcpdump -Z root -nr t.pcap 'udp port 319' 2>/dev/null | wc -l)
    say "5 blind messages in 20 s brought $got packets, $syncs of them Syncs; $(tail -n 1 s.log | sed 's/.*; serves/serves/')"
    [ "$got" -gt 0 ] || fail "nothing came: the case does not test anything"
    [ "$syncs" = 0 ] && [ "$got" -lt 45 ] || fail "more than Announces"
    ;;
  syncs)
    # The way of the Syncs alone is held up for 1.2 s, eight times, by HELD us
    # (1900): the time stays.
    serve s 100
    own_way 198.51.100.2/32
    way 3000
    follow 198.51.100.2
    until_true "locked" 40 locked
    sleep 25
    before=$(lines)
    for _ in 1 2 3 4 5 6 7 8; do
      in_ns r tc qdisc change dev br1 parent 1:4 handle 40: netem delay $((3000 + ${HELD:-1900}))us limit 10000
      sleep 1.2
      in_ns r tc qdisc change dev br1 parent 1:4 handle 40: netem delay 3000us limit 10000
      sleep 18.8
    done
    read -r over1 over3 most <<<"$(wrong "$before")"
    say "of $(($(lines) - before)) s: $(unlocked_since "$before") without a time; locked and over 1 ms off $over1, over 3 ms $over3, $most ms at most"
    under "$most" 0.3 || fail "the time moved"
    [ "$(unlocked_since "$before")" -le 8 ] || fail "too long without a time"
    ;;
  *) echo "unicast-ptp-lab: no case $name" >&2; exit 2 ;;
esac
