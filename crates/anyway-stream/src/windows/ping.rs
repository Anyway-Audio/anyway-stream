// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! A ping without a privilege, through `IcmpSendEcho2Ex`. Tried on one real
//! Windows 11 machine, to its own loopback address only: an address that
//! nobody has was not tried.

use std::net::Ipv4Addr;

use windows_sys::Win32::Foundation::INVALID_HANDLE_VALUE;
use windows_sys::Win32::NetworkManagement::IpHelper::{
    IcmpCloseHandle, IcmpCreateFile, IcmpSendEcho2Ex, ICMP_ECHO_REPLY, IP_DEST_HOST_UNREACHABLE,
    IP_SUCCESS,
};

/// What became of a ping.
pub(crate) enum Outcome {
    /// Its address answered, with the same bytes.
    Answered,
    /// This machine itself says that the address is not to be reached:
    /// nobody on the own network has it.
    Unresolved,
    /// Nothing, in the time given, or no ping could be sent.
    Nothing,
}

/// Pings `to` from `from` with `data`, and waits for at most `wait_ms`.
pub(crate) fn ping(from: Ipv4Addr, to: Ipv4Addr, data: &[u8; 16], wait_ms: u32) -> Outcome {
    // The addresses as the call takes them: in network byte order.
    let (source, target) = (
        u32::from_ne_bytes(from.octets()),
        u32::from_ne_bytes(to.octets()),
    );
    // Room for one reply, its data, an ICMP error (8 bytes) and an
    // IO_STATUS_BLOCK, as the documentation asks; u64s keep it aligned.
    let mut reply = [0u64; 32];
    // SAFETY: no arguments; a handle closed below.
    let handle = unsafe { IcmpCreateFile() };
    if handle == INVALID_HANDLE_VALUE {
        return Outcome::Nothing;
    }
    // SAFETY: a live handle, no event or routine (so the call waits), and
    // buffers that live through it, with their sizes.
    let count = unsafe {
        IcmpSendEcho2Ex(
            handle,
            std::ptr::null_mut(),
            None,
            std::ptr::null(),
            source,
            target,
            data.as_ptr().cast(),
            data.len() as u16,
            std::ptr::null(),
            reply.as_mut_ptr().cast(),
            std::mem::size_of_val(&reply) as u32,
            wait_ms,
        )
    };
    // SAFETY: the handle opened above, closed once.
    unsafe { IcmpCloseHandle(handle) };
    // SAFETY: the buffer is larger than one reply and aligned for it, and
    // all zeros is a valid one.
    let first = unsafe { &*reply.as_ptr().cast::<ICMP_ECHO_REPLY>() };
    if first.Status == IP_DEST_HOST_UNREACHABLE && first.Address == source {
        return Outcome::Unresolved;
    }
    if count == 0 || first.Status != IP_SUCCESS || first.Address != target {
        return Outcome::Nothing;
    }
    if first.Data.is_null() || usize::from(first.DataSize) != data.len() {
        return Outcome::Nothing;
    }
    // SAFETY: the call sets `Data` to the reply's bytes in `reply`, which
    // is still there, and `DataSize` to their count.
    let echoed = unsafe { std::slice::from_raw_parts(first.Data.cast::<u8>(), data.len()) };
    match echoed == data {
        true => Outcome::Answered,
        false => Outcome::Nothing,
    }
}
