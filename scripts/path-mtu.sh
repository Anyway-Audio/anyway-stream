#!/bin/sh
# SPDX-License-Identifier: AGPL-3.0-or-later
# Copyright (C) 2026 Chase Fiore
#
# Runs crates/anyway-stream/tests/path_mtu.rs (packets larger than a link
# takes) over networks of the script's own, with documentation addresses
# (RFC 5737): this end on a 1,500 byte link to a router, whose next link
# takes 1,400, and an interface of 1,420 bytes. Nothing reaches a real
# interface, and the namespaces go when the script ends.
#
#   scripts/path-mtu.sh           build, then run (needs no privilege where
#                                 the system allows user namespaces)
#   scripts/path-mtu.sh --sudo    the same, the namespaces made by sudo
set -eu

if [ "${1:-}" = --inside ]; then
    binary=$2
    unshare -n sleep 3600 &
    router=$!
    trap 'kill "$router" 2>/dev/null || true' EXIT
    # The router has its namespace once its link to this one differs.
    tries=0
    until [ "$(readlink "/proc/$router/ns/net")" != "$(readlink /proc/self/ns/net)" ]; do
        tries=$((tries + 1))
        [ "$tries" -lt 100 ] || {
            echo "path-mtu: no second namespace" >&2
            exit 1
        }
        sleep 0.05
    done
    at_router="nsenter -t $router -n"
    ip link set lo up
    ip link add path0 type veth peer name path1 netns "$router"
    ip addr add 198.51.100.1/24 dev path0
    ip link set path0 up
    $at_router ip addr add 198.51.100.254/24 dev path1
    $at_router ip link set path1 up
    # The far link leads nowhere: what matters is what it takes.
    $at_router ip link add far0 mtu 1400 type dummy
    $at_router ip addr add 203.0.113.254/24 dev far0
    $at_router ip link set far0 up
    $at_router sh -c 'echo 1 > /proc/sys/net/ipv4/ip_forward'
    ip route add 203.0.113.0/24 via 198.51.100.254
    ip link add vpn0 mtu 1420 type dummy
    ip addr add 192.0.2.1/24 dev vpn0
    ip link set vpn0 up
    ANYWAY_STREAM_PATH_MTU_TESTS=1 "$binary" --ignored --nocapture --test-threads=1
    exit $?
fi

cd "$(dirname "$0")/.."
binary=$(cargo test -p anyway-stream --test path_mtu --no-run --message-format=json 2>/dev/null |
    sed -n 's/.*"executable":"\([^"]*path_mtu-[^"]*\)".*/\1/p' | tail -n 1)
[ -x "$binary" ] || {
    echo "path-mtu: the test did not build" >&2
    cargo test -p anyway-stream --test path_mtu --no-run >&2 || true
    exit 1
}
if [ "${1:-}" = --sudo ]; then
    exec sudo unshare -n sh "$0" --inside "$binary"
fi
exec unshare -Urn sh "$0" --inside "$binary"
