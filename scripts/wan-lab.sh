#!/usr/bin/env bash
# SPDX-License-Identifier: AGPL-3.0-or-later
# Copyright (C) 2026 Chase Fiore

# Runs `anyway link` between two network namespaces with a router between
# them that loses, delays and reorders packets (netem), and compares what
# is recorded at one end with what was sent at the other. No root: all of it
# is inside one unprivileged user namespace for each case, and nothing
# touches a real interface. Linux only.
#
# Usage: scripts/wan-lab.sh TARGET-DIR [SECONDS [CASE...]]
#
# TARGET-DIR holds `anyway` and `examples/tone_check`, such as
# target/release after `cargo build --release -p anyway-cli` and
# `cargo build --release -p anyway-stream --example tone_check`.
#
# SECONDS (default 120, at least 120) is the length of each case; the design's
# acceptance (docs/design/wan-links.md) is 3600. The cases run side by side.
# Needs iproute with `tc` (or TC=/path/to/tc, with TC_LIB_DIR for its
# distributions), unshare, and the sch_netem module. The
# recordings (17 MB a minute for each case) go to a new directory under
# ${WAN_LAB_DIR:-$HOME/.cache/anyway-wan-lab} and are deleted after.

set -euo pipefail

all=(bursts cellular disorder reroute cut slow)

if [ "${1:-}" != --inside ]; then
  [ $# -ge 1 ] || { sed -n '6,28s/^# \{0,1\}//p' "$0"; exit 2; }
  anyway=$(realpath "$1")
  [ -x "$anyway/anyway" ] && [ -x "$anyway/examples/tone_check" ] ||
    { echo "wan-lab: no anyway, or no examples/tone_check, in $1" >&2; exit 2; }
  seconds=${2:-120}
  [ "$seconds" -ge 120 ] || { echo "wan-lab: at least 120 seconds" >&2; exit 2; }
  shift $(($# < 2 ? $# : 2))
  cases=("${@:-${all[@]}}")
  mkdir -p "${WAN_LAB_DIR:=$HOME/.cache/anyway-wan-lab}"
  work=$(mktemp -d "$WAN_LAB_DIR/run.XXXXXX")
  trap 'rm -rf "$work"' EXIT
  self=$(realpath "$0")
  pids=()
  for name in "${cases[@]}"; do
    mkdir "$work/$name"
    (cd "$work/$name" && unshare --user --map-root-user --net --mount --pid --fork --kill-child \
      bash "$self" --inside "$name" "$anyway" "$seconds" >out 2>&1) &
    pids+=($!)
  done
  failed=0
  for index in "${!cases[@]}"; do
    wait "${pids[$index]}" || failed=1
    echo "== ${cases[$index]}"
    cat "$work/${cases[$index]}/out"
  done
  exit $failed
fi

name=$2 anyway=$3/anyway check=$3/examples/tone_check seconds=$4
tc=${TC:-tc}

mount -t tmpfs none /run
mkdir -p /run/netns
for ns in a r b; do
  ip netns add $ns
  ip -n $ns link set lo up
done
ip link add va netns a type veth peer name ra netns r
ip link add vb netns b type veth peer name rb netns r
ip -n a addr add 10.9.1.1/24 dev va
ip -n r addr add 10.9.1.254/24 dev ra
ip -n b addr add 10.9.2.2/24 dev vb
ip -n r addr add 10.9.2.254/24 dev rb
ip -n a link set va up
ip -n r link set ra up
ip -n r link set rb up
ip -n b link set vb up
ip -n a route add default via 10.9.1.254
ip -n b route add default via 10.9.2.254
ip netns exec r sh -c 'echo 1 >/proc/sys/net/ipv4/ip_forward'

# The line: `line rb ...` is what packets to b meet, `line ra` those to a.
line() {
  local dev=$1
  shift
  ip netns exec r "$tc" qdisc replace dev "$dev" root netem limit 100000 "$@"
}
both() { line ra "$@"; line rb "$@"; }

delay=normal
steady="delay 20ms"
case $name in
  bursts) steady="delay 20ms loss gemodel 0.1% 20%" ;; # 0.5 % in bursts of 5
  cellular) steady="delay 40ms loss gemodel 0.1% 10%" delay=safe ;; # 1 % in bursts of 10
  disorder) steady="delay 40ms reorder 5%" ;; # one in twenty comes 40 ms early
  reroute | cut | slow) ;;
  *) echo "wan-lab: no case $name" >&2; exit 2 ;;
esac
# shellcheck disable=SC2086 # a list of words
both $steady

ip netns exec b "$anyway" link listen --from 10.9.1.1 --name B --tone 997 --wav b.wav \
  --delay "$delay" --seconds "$seconds" >b.log 2>&1 &
listener=$!
sleep 1
ip netns exec a "$anyway" link call 10.9.2.2 --name A --tone 997 \
  --delay "$delay" --seconds $((seconds + 5)) >a.log 2>&1 &
sleep 30

left=$((seconds - 40))
expect_gaps=0
case $name in
  cellular)
    # Everything lost for 150 ms every 30 s.
    for ((s = 30; s <= left; s += 30)); do
      sleep 29.85
      both delay 40ms loss 100%
      sleep 0.15
      # shellcheck disable=SC2086
      both $steady
    done
    ;;
  reroute)
    line rb delay 80ms
    sleep $((left / 2))
    line rb delay 20ms
    ;;
  cut)
    both delay 20ms loss 100%
    sleep 0.1
    both delay 20ms
    sleep 10
    both delay 20ms loss 100%
    sleep 1
    both delay 20ms
    sleep 10
    both delay 20ms loss 100%
    sleep 30
    both delay 20ms
    date +%s.%N >returned
    expect_gaps=2
    ;;
  slow)
    # Half of the 2.7 Mbit/s the stream needs, with a deep queue.
    line rb delay 20ms rate 1350kbit
    sleep 20
    # Said outright: netem keeps a rate it is not given again.
    line rb delay 20ms rate 10gbit
    ;;
esac
wait $listener || { tail -3 b.log; exit 1; }

echo "to b: $(tail -1 b.log)"
wait
echo "to a: $(tail -1 a.log)"
grep -h -E '^(Delay raised|Recorded)' b.log || true
ip netns exec r "$tc" -s qdisc show dev rb | sed -n 's/^ Sent/line to b: sent/p'
bad=0
"$check" b.wav 997 | tee heard | tail -n 12
read -r silences breaks < <(sed -n 's/^seconds=.* silences=\([0-9]*\) breaks=\([0-9]*\)$/\1 \2/p' heard)
if [ "$breaks" != 0 ] || { [ "$name" != slow ] && [ "$silences" != "$expect_gaps" ]; }; then
  echo "FAIL: the recording is not what was sent ($expect_gaps silences and no break expected)"
  bad=1
fi
count() { sed -n "s/.*, dropouts \([0-9]*\) |.*/\1/p" "$1" | tail -1; }
if [ "$name" != slow ]; then
  for end in a b; do
    dropouts=$(count $end.log)
    if [ "$dropouts" != "$expect_gaps" ]; then
      echo "FAIL: $dropouts dropouts at $end, not $expect_gaps"
      bad=1
    fi
  done
else
  grep -h -m1 'Not enough bandwidth' a.log || { echo "FAIL: no reason shown"; bad=1; }
  tail -n 1 b.log | grep -q ', dropouts' && tail -n 9 b.log | grep -q ' | Good | ' ||
    { echo "FAIL: not going again"; bad=1; }
fi
[ $bad = 0 ] && echo "PASS"
exit $bad
