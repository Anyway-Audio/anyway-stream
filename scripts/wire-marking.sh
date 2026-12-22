#!/bin/sh
# SPDX-License-Identifier: AGPL-3.0-or-later
# Copyright (C) 2026 Chase Fiore
#
# Runs crates/anyway-stream/tests/wire_marking.rs (DSCP and IGMP, read off
# the wire) over a veth pair whose two ends are in two network namespaces
# of the script's own, with documentation addresses (RFC 5737). Nothing
# reaches a real interface, and both namespaces go when the script ends.
# PTP is served there on its own group and ports, on domain 110.
#
#   scripts/wire-marking.sh           build, then run
#   scripts/wire-marking.sh --sudo    the same, the namespaces made by sudo
#
# By default the namespaces are made inside a user namespace (`unshare
# -Urn`), which needs no privilege where the system allows it. Where it
# does not (CI's runner), `--sudo` builds as the caller and runs the
# test as root in plain network namespaces.
set -eu

A=198.51.100.1
B=198.51.100.2

if [ "${1:-}" = --inside ]; then
    # In the second end's namespace. The first end's is a child's.
    binary=$2
    unshare -n sleep 3600 &
    peer=$!
    trap 'kill "$peer" 2>/dev/null || true' EXIT
    # The child has its namespace once its link to this one differs.
    tries=0
    until [ "$(readlink "/proc/$peer/ns/net")" != "$(readlink /proc/self/ns/net)" ]; do
        tries=$((tries + 1))
        [ "$tries" -lt 100 ] || {
            echo "wire-marking: no second namespace" >&2
            exit 1
        }
        sleep 0.05
    done
    in_peer="nsenter -t $peer -n"
    ip link set lo up
    $in_peer ip link set lo up
    ip link add anyway-wb type veth peer name anyway-wa netns "$peer"
    ip addr add "$B/24" dev anyway-wb
    $in_peer ip addr add "$A/24" dev anyway-wa
    ip link set anyway-wb up
    $in_peer ip link set anyway-wa up
    ANYWAY_STREAM_WIRE_TESTS="$A,$B" ANYWAY_STREAM_WIRE_PEER="$in_peer" \
        ANYWAY_STREAM_PTP_TEST_ALLOW_NETWORK=1 \
        "$binary" --ignored --nocapture --test-threads=1
    exit $?
fi

cd "$(dirname "$0")/.."
binary=$(cargo test -p anyway-stream --features test-hooks --test wire_marking --no-run \
    --message-format=json 2>/dev/null |
    sed -n 's/.*"executable":"\([^"]*wire_marking-[^"]*\)".*/\1/p' | tail -n 1)
[ -x "$binary" ] || {
    echo "wire-marking: the test did not build" >&2
    cargo test -p anyway-stream --features test-hooks --test wire_marking --no-run >&2 || true
    exit 1
}
if [ "${1:-}" = --sudo ]; then
    exec sudo unshare -n sh "$0" --inside "$binary"
fi
exec unshare -Urn sh "$0" --inside "$binary"
