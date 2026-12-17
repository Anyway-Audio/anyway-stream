#!/bin/sh
# This Source Code Form is subject to the terms of the Mozilla Public
# License, v. 2.0. If a copy of the MPL was not distributed with this
# file, You can obtain one at https://mozilla.org/MPL/2.0/.
#
# Builds the kernel core's release staticlib for the host (Linux) and checks
# that no panic path survived: the panic handler calls the undefined symbol
# paradiso_rust_panic, so any reference to it means some extern "C"
# function can still panic (design note section 8 item 6). Also checks
# that every function the driver calls is exported, and that no stack
# probe is referenced. The driver's own link (EWDK) makes the same check
# for x86_64-pc-windows-msvc: it defines no paradiso_rust_panic.
set -eu
cd "$(dirname "$0")"
cargo build --release --locked
dir="${CARGO_TARGET_DIR:-target}/release"
lib="$dir/libparadiso_card_kcore.a"
syms=$(nm -A "$lib" 2>/dev/null)
if printf '%s\n' "$syms" | grep -q 'U paradiso_rust_panic'; then
    echo "check-panic-free: a panic path survived; the panic handler is referenced:" >&2
    printf '%s\n' "$syms" | grep 'paradiso_rust_panic' >&2
    exit 1
fi
if printf '%s\n' "$syms" | grep -Eq 'U (__chkstk|__rust_probestack)'; then
    echo "check-panic-free: a stack probe is referenced (a frame of a page or more)" >&2
    exit 1
fi
for f in pk_clock_init pk_clock_advance pk_frame_at pk_qpc_at pk_attach_init \
         pk_publish_card_time pk_publish_status pk_publish_timing pk_input_missing \
         pk_render pk_capture; do
    if ! printf '%s\n' "$syms" | grep -q " T $f\$"; then
        echo "check-panic-free: $f is not exported" >&2
        exit 1
    fi
done
echo "check-panic-free: no panic path, no stack probe, all functions exported"
