#!/bin/sh
# SPDX-License-Identifier: AGPL-3.0-or-later
# Copyright (C) 2026 Chase Fiore
#
# Follows a PTP 2.1 leader (linuxptp's ptp4l) on a network card that passes
# over PTP 2.1 under a filter of "PTP version 2", as a Raspberry Pi 5's does.
# The card is made up, by the test itself; the network is a veth pair between
# two network namespaces of this script's own, on domain 101. Nothing leaves
# the computer, no clock is set, and no root is needed. About a minute.
#
#   scripts/card-stamps-lab.sh [--root]     --root: already root (a container),
#                                           so without a user namespace
set -eu
cd "$(dirname "$0")/.."
test='a_card_that_passes_over_ptp_2_1_follows_a_leader_of_it'
case "${1:-}" in
  "" | --root)
    command -v ptp4l >/dev/null || { echo "card-stamps-lab: needs ptp4l (linuxptp)" >&2; exit 2; }
    cargo test -p anyway-stream --features test-hooks --test hardware_timestamps --no-run
    map=-r; [ "${1:-}" != --root ] || map=""
    exec unshare $map -n sh "$0" --inside ;;
  --inside) ;;
  *) sed -n '5,14p' "$0" | sed 's/^# \{0,1\}//'; exit 2 ;;
esac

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
# Until it has a network namespace of its own.
while [ "$(readlink /proc/$far/ns/net)" = "$(readlink /proc/self/ns/net)" ]; do sleep 0.1; done
there() { nsenter -t "$far" -n "$@"; }
ip link set lo up
ip link add anywaycard0 type veth peer name anywaycard1 netns "$far"
ip addr add 198.51.100.1/24 dev anywaycard0
there ip addr add 198.51.100.2/24 dev anywaycard1
ip link set anywaycard0 up
there ip link set anywaycard1 up
nsenter -t "$far" -n ptp4l -i anywaycard1 -4 -S -m --domainNumber 101 --serverOnly 1 \
  --priority1 100 --free_running 1 --logSyncInterval -3 --ptp_minor_version 1 \
  --uds_address "$work/ptp4l" --uds_ro_address "$work/ptp4lro" >"$work/ptp4l.log" 2>&1 &
leader=$!
sleep 1
kill -0 "$leader" 2>/dev/null || { cat "$work/ptp4l.log" >&2; exit 1; }
ANYWAY_STREAM_CARD_TESTS=198.51.100.1 cargo test -p anyway-stream --features test-hooks \
  --test hardware_timestamps "$test" -- --ignored --exact --nocapture ||
  { cat "$work/ptp4l.log" >&2; exit 1; }
