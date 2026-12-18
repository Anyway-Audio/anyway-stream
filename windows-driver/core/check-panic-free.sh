#!/bin/sh
# SPDX-License-Identifier: AGPL-3.0-or-later
# Copyright (C) 2026 Chase Fiore
#
# Builds the kernel core's release staticlib for the host (Linux) and checks
# that no panic path survived: the panic handler calls the undefined symbol
# anyway_rust_panic, so any reference to it means some extern "C"
# function can still panic (design note section 8 item 6). Also checks
# that every function the driver calls is exported, and that no stack
# probe is referenced. The driver's own link (EWDK) makes the same check
# for x86_64-pc-windows-msvc: it defines no anyway_rust_panic.
set -eu
cd "$(dirname "$0")"
cargo build --release --locked
dir="${CARGO_TARGET_DIR:-target}/release"
lib="$dir/libanyway_card_kcore.a"
syms=$(nm -A "$lib" 2>/dev/null)
if printf '%s\n' "$syms" | grep -q 'U anyway_rust_panic'; then
    echo "check-panic-free: a panic path survived; the panic handler is referenced:" >&2
    printf '%s\n' "$syms" | grep 'anyway_rust_panic' >&2
    exit 1
fi
if printf '%s\n' "$syms" | grep -Eq 'U (__chkstk|__rust_probestack)'; then
    echo "check-panic-free: a stack probe is referenced (a frame of a page or more)" >&2
    exit 1
fi
for f in pk_clock_init pk_clock_advance pk_frame_at pk_qpc_at pk_attach_init pk_attach_publish \
         pk_slot_claim pk_slot_keep_check pk_slot_keep pk_slot_abandon pk_slot_file_closed \
         pk_slot_detach pk_slot_cancelled pk_slot_drained \
         pk_publish_card_time pk_publish_status pk_publish_timing pk_input_missing \
         pk_render pk_capture; do
    if ! printf '%s\n' "$syms" | grep -q " T $f\$"; then
        echo "check-panic-free: $f is not exported" >&2
        exit 1
    fi
done
echo "check-panic-free: no panic path, no stack probe, all functions exported"

# The same core as the driver links it: x86_64-pc-windows-msvc, release.
# binutils reads its COFF objects. The core's own object (one, with LTO
# and one codegen unit) must reference no panic handler, stack probe or
# C++ exception handler, and must hold no indirect call or jump (it is
# built without control-flow guard metadata, which is sound only while it
# makes no indirect transfer and is never called indirectly: the driver
# calls it directly) and no AVX register (ymm/zmm), whose state kernel
# code must save first.
cargo build --release --locked --target x86_64-pc-windows-msvc
lib="${CARGO_TARGET_DIR:-target}/x86_64-pc-windows-msvc/release/anyway_card_kcore.lib"
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
members=$(ar t "$lib" | grep '^anyway_card_kcore')
if [ -z "$members" ]; then
    echo "check-panic-free: no core object in $lib" >&2
    exit 1
fi
lib_abs=$(cd "$(dirname "$lib")" && pwd)/$(basename "$lib")
(cd "$work" && ar x "$lib_abs" $members)
for m in $members; do
    o="$work/$m"
    if nm "$o" | grep -Eq 'U (anyway_rust_panic|__chkstk|__rust_probestack|__CxxFrameHandler3)$'; then
        echo "check-panic-free: $m (msvc) references a panic, stack probe or C++ handler:" >&2
        nm "$o" | grep -E 'U (anyway_rust_panic|__chkstk|__rust_probestack|__CxxFrameHandler3)$' >&2
        exit 1
    fi
    dis=$(objdump -d "$o")
    if printf '%s\n' "$dis" | grep -Eq '(call|jmp)q? +\*'; then
        echo "check-panic-free: $m (msvc) has an indirect call or jump:" >&2
        printf '%s\n' "$dis" | grep -E '(call|jmp)q? +\*' >&2
        exit 1
    fi
    if printf '%s\n' "$dis" | grep -Eq '%[yz]mm'; then
        echo "check-panic-free: $m (msvc) uses an AVX register" >&2
        exit 1
    fi
done
echo "check-panic-free: msvc object: no panic path, no stack probe, no C++ handler, no indirect branch, no AVX"
