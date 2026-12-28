#!/bin/sh
# SPDX-License-Identifier: AGPL-3.0-or-later
# Copyright (C) 2026 Chase Fiore
#
# Runs crates/anyway-stream/tests/two_networks.rs (a computer in two
# networks hears only the one it was asked to listen in) in network
# namespaces of the script's own: the computer, with an interface in each
# network, and a sender in each. Documentation addresses (RFC 5737).
# Nothing reaches a real interface, and the namespaces go when the script
# ends. Run three times: the two interfaces are two cards (veth pairs),
# two VLANs on one card, and two bridges.
#
#   scripts/two-networks.sh           build, then run
#   scripts/two-networks.sh --sudo    the same, the namespaces made by sudo
#
# TWO_NETWORKS_ONLY=NAME: only the tests whose names hold NAME, in every
# arrangement. Without it, the seven slow ones run with two cards only: they
# passed in all three on 2026-12-26 and 27, and take 3 minutes each time.
set -eu
: "${TWO_NETWORKS_ONLY:=}"

if [ "${1:-}" = --inside ]; then
    binary=$2
    layout=$3
    # The interfaces under /sys are to be this namespace's.
    mount -t sysfs sysfs /sys
    peers=
    trap 'kill $peers 2>/dev/null || true' EXIT
    # A sender's namespace: its process is left in $peer.
    peer() {
        unshare -nm sh -c 'mount -t sysfs sysfs /sys; exec sleep 3600' &
        peer=$!
        peers="$peers $peer"
        tries=0
        until [ "$(readlink "/proc/$peer/ns/net")" != "$(readlink /proc/self/ns/net)" ]; do
            tries=$((tries + 1))
            [ "$tries" -lt 100 ] || {
                echo "two-networks: no namespace for a sender" >&2
                exit 1
            }
            sleep 0.05
        done
    }
    peer
    a=$peer
    peer
    b=$peer
    # Two networks may use the same addresses: no reverse-path check.
    for conf in all default; do
        echo 0 >"/proc/sys/net/ipv4/conf/$conf/rp_filter"
    done
    ip link set lo up
    case $layout in
    cards | bridges)
        ip link add net-a type veth peer name far netns "$a"
        ip link add net-b type veth peer name far netns "$b"
        ;;
    vlans)
        ip link add trunk type veth peer name trunk-far
        ip link add link trunk name net-a type vlan id 3
        ip link add link trunk name net-b type vlan id 5
        ip link add link trunk-far name far-a type vlan id 3
        ip link add link trunk-far name far-b type vlan id 5
        ip link set trunk up
        ip link set trunk-far up
        ip link set far-a netns "$a" name far
        ip link set far-b netns "$b" name far
        ;;
    esac
    on_a=net-a
    on_b=net-b
    if [ "$layout" = bridges ]; then
        for n in a b; do
            ip link add "br-$n" type bridge forward_delay 0
            ip link set "net-$n" master "br-$n"
            ip link set "net-$n" up
        done
        on_a=br-a
        on_b=br-b
    fi
    ip addr add 198.51.100.2/24 dev "$on_a"
    ip addr add 203.0.113.2/24 dev "$on_b"
    ip link set "$on_a" up
    ip link set "$on_b" up
    for p in "$a" "$b"; do
        nsenter -t "$p" -n ip link set lo up
        nsenter -t "$p" -n ip link set far up
    done
    nsenter -t "$a" -n ip addr add 198.51.100.1/24 dev far
    nsenter -t "$b" -n ip addr add 203.0.113.1/24 dev far
    # A second sender in the first network.
    nsenter -t "$a" -n ip addr add 198.51.100.3/24 dev far
    # The same address as the sender in the first network.
    nsenter -t "$b" -n ip addr add 198.51.100.1/32 dev far
    echo "== $layout"
    skip=
    if [ "$layout" != cards ] && [ -z "$TWO_NETWORKS_ONLY" ]; then
        skip="--skip a_clock_that_does_not_serve --skip z_a_clock_goes_on \
            --skip z_a_held_stream --skip z_a_stream_goes_on_by \
            --skip z_it_goes_on --skip z_the_look --skip z_several"
    fi
    ANYWAY_STREAM_TWO_NETWORKS="$a,$b,$on_a" \
        "$binary" --ignored --nocapture --test-threads=1 $skip $TWO_NETWORKS_ONLY
    exit $?
fi

cd "$(dirname "$0")/.."
binary=$(cargo test -p anyway-stream --features test-hooks --test two_networks --no-run \
    --message-format=json 2>/dev/null |
    sed -n 's/.*"executable":"\([^"]*two_networks-[^"]*\)".*/\1/p' | tail -n 1)
[ -x "$binary" ] || {
    echo "two-networks: the test did not build" >&2
    cargo test -p anyway-stream --features test-hooks --test two_networks --no-run >&2 || true
    exit 1
}
failed=0
for layout in cards vlans bridges; do
    if [ "${1:-}" = --sudo ]; then
        sudo TWO_NETWORKS_ONLY="$TWO_NETWORKS_ONLY" unshare -nm sh "$0" --inside "$binary" "$layout" || failed=1
    else
        unshare -Urnm sh "$0" --inside "$binary" "$layout" || failed=1
    fi
done
exit "$failed"
