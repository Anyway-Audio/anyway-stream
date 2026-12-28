#!/bin/sh
# SPDX-License-Identifier: AGPL-3.0-or-later
# Copyright (C) 2026 Chase Fiore
#
# Follows a PTP 2.1 leader on a network card that passes over PTP 2.1 under a
# filter of "PTP version 2", as a Raspberry Pi 5's does. The card is made up by
# the test (crates/anyway-stream/tests/hardware_timestamps.rs); the network is a
# veth pair between two network namespaces of this script's own, on domain 101.
# Nothing leaves the computer, no clock is set. Under a minute.
#
#   scripts/card-stamps-lab.sh           build, then run
#   scripts/card-stamps-lab.sh --sudo    the same, the namespaces made by sudo
#
# CARD_STAMPS_PTP4L=1: linuxptp's ptp4l leads, not Anyway (needs its version
# to know --ptp_minor_version).
set -eu
: "${CARD_STAMPS_PTP4L:=}"

if [ "${1:-}" != --inside ]; then
  cd "$(dirname "$0")/.."
  binary=$(cargo test -p anyway-stream --features test-hooks --test hardware_timestamps \
    --no-run --message-format=json | grep '"name":"hardware_timestamps"' |
    sed -n 's/.*"executable":"\([^"]*\)".*/\1/p' | tail -n 1)
  [ -x "$binary" ] || { echo "card-stamps-lab: the test was not built" >&2; exit 1; }
  if [ "${1:-}" = --sudo ]; then
    exec sudo CARD_STAMPS_PTP4L="$CARD_STAMPS_PTP4L" unshare -n sh "$0" --inside "$binary"
  fi
  exec unshare -rn sh "$0" --inside "$binary"
fi

binary=$2
work=$(mktemp -d)
far="" leader=""
clean() {
  for pid in $leader $far; do kill "$pid" 2>/dev/null || true; done
  rm -rf "$work"
}
trap clean EXIT
trap 'exit 130' INT TERM
unshare -n sleep 600 &
far=$!
tries=0
# Until it has a network namespace of its own.
while [ "$(readlink "/proc/$far/ns/net")" = "$(readlink /proc/self/ns/net)" ]; do
  tries=$((tries + 1))
  [ "$tries" -lt 100 ] || { echo "card-stamps-lab: no namespace for the leader" >&2; exit 1; }
  sleep 0.05
done
there() { nsenter -t "$far" -n "$@"; }
ip link set lo up
ip link add anywaycard0 type veth peer name anywaycard1 netns "$far"
ip addr add 198.51.100.1/24 dev anywaycard0
there ip addr add 198.51.100.2/24 dev anywaycard1
ip link set anywaycard0 up
there ip link set anywaycard1 up
if [ -n "$CARD_STAMPS_PTP4L" ]; then
  nsenter -t "$far" -n ptp4l -i anywaycard1 -4 -S -m --domainNumber 101 --serverOnly 1 \
    --priority1 100 --free_running 1 --logSyncInterval -3 --ptp_minor_version 1 \
    --uds_address "$work/ptp4l" --uds_ro_address "$work/ptp4lro" >"$work/leader.log" 2>&1 &
else
  ANYWAY_STREAM_CARD_LEADER=198.51.100.2 nsenter -t "$far" -n "$binary" --ignored --exact \
    lead_with_ptp_2_1 --nocapture >"$work/leader.log" 2>&1 &
fi
leader=$!
sleep 1
kill -0 "$leader" 2>/dev/null || { cat "$work/leader.log" >&2; exit 1; }
ANYWAY_STREAM_CARD_TESTS=198.51.100.1 "$binary" --ignored --exact --nocapture \
  a_card_that_passes_over_ptp_2_1_follows_a_leader_of_it ||
  { cat "$work/leader.log" >&2; exit 1; }
