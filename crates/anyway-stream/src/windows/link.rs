// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! The kind of link of the adapter holding an IPv4 address, from
//! `GetAdaptersAddresses` and `GetIfEntry2`. The rules are
//! [`crate::net::windows_adapter_kind`]; this is the thin layer that reads
//! the facts. Reads only: no packet is sent.

use std::net::Ipv4Addr;

use windows_sys::Win32::Foundation::{ERROR_BUFFER_OVERFLOW, NO_ERROR};
use windows_sys::Win32::NetworkManagement::IpHelper::{
    GetAdaptersAddresses, GetIfEntry2, GAA_FLAG_SKIP_ANYCAST, GAA_FLAG_SKIP_DNS_SERVER,
    GAA_FLAG_SKIP_MULTICAST, IP_ADAPTER_ADDRESSES_LH, MIB_IF_ROW2,
};
use windows_sys::Win32::Networking::WinSock::{AF_INET, SOCKADDR_IN};

use crate::net::{windows_adapter_kind, windows_link_up, AdapterFacts, LinkKind};

/// Text of a null-terminated UTF-16 string; empty for a null pointer.
///
/// # Safety
/// `text` is null or points to a null-terminated UTF-16 string.
unsafe fn wide(text: *const u16) -> String {
    if text.is_null() {
        return String::new();
    }
    let mut len = 0;
    while *text.add(len) != 0 {
        len += 1;
    }
    String::from_utf16_lossy(std::slice::from_raw_parts(text, len))
}

/// Lists the IPv4 adapters and calls `read` on the one that holds
/// `address`: `Ok(None)` when none does, `Err` when the adapters cannot
/// be listed.
fn with_adapter<R>(
    address: Ipv4Addr,
    read: impl FnOnce(&IP_ADAPTER_ADDRESSES_LH) -> R,
) -> Result<Option<R>, ()> {
    let flags = GAA_FLAG_SKIP_ANYCAST | GAA_FLAG_SKIP_MULTICAST | GAA_FLAG_SKIP_DNS_SERVER;
    // The list is variable-sized; a u64 buffer keeps it aligned. The
    // adapter set can change between calls, so retry a few times.
    let mut size: u32 = 16 * 1024;
    let mut buffer: Vec<u64> = Vec::new();
    let mut listed = false;
    for _ in 0..4 {
        buffer = vec![0u64; (size as usize).div_ceil(8)];
        // SAFETY: `buffer` holds at least `size` bytes, as the call needs.
        let result = unsafe {
            GetAdaptersAddresses(
                AF_INET as u32,
                flags,
                std::ptr::null(),
                buffer.as_mut_ptr() as *mut IP_ADAPTER_ADDRESSES_LH,
                &mut size,
            )
        };
        if result == NO_ERROR {
            listed = true;
            break;
        }
        if result != ERROR_BUFFER_OVERFLOW {
            return Err(());
        }
    }
    if !listed {
        return Err(());
    }
    let mut adapter = buffer.as_ptr() as *const IP_ADAPTER_ADDRESSES_LH;
    // SAFETY: the list was written by the call above into `buffer`, which
    // outlives this loop; each `Next` is null or the next entry in it.
    unsafe {
        while !adapter.is_null() {
            let a = &*adapter;
            if holds(a, address) {
                return Ok(Some(read(a)));
            }
            adapter = a.Next;
        }
    }
    Ok(None)
}

/// `Absent` when no adapter holds `address`; `Unknown` when the adapters
/// cannot be listed.
pub(crate) fn link_kind(address: Ipv4Addr) -> LinkKind {
    match with_adapter(address, |a| {
        // SAFETY: `a` is an entry of a list `GetAdaptersAddresses` wrote.
        unsafe {
            let mut row: MIB_IF_ROW2 = std::mem::zeroed();
            row.InterfaceLuid = a.Luid;
            row.InterfaceIndex = a.Anonymous1.Anonymous.IfIndex;
            let read = GetIfEntry2(&mut row) == NO_ERROR;
            let name = wide(a.FriendlyName);
            let description = wide(a.Description);
            windows_adapter_kind(&AdapterFacts {
                if_type: a.IfType,
                medium: read.then_some(row.PhysicalMediumType as i32),
                hardware: read.then_some(row.InterfaceAndOperStatusFlags._bitfield & 1 != 0),
                name: &name,
                description: &description,
            })
        }
    }) {
        Ok(Some(kind)) => kind,
        Ok(None) => LinkKind::Absent,
        Err(()) => LinkKind::Unknown,
    }
}

/// The adapter holding `address`, by its name as Windows shows it, and its
/// MTU, bytes. Reads only.
pub(crate) fn mtu(address: Ipv4Addr) -> Option<(String, u32)> {
    // SAFETY: `a` is an entry of a list `GetAdaptersAddresses` wrote.
    with_adapter(address, |a| unsafe { (wide(a.FriendlyName), a.Mtu) }).ok()?
}

/// Whether the adapter holding `address` has a link
/// ([`crate::link::link_up`]): its `OperStatus`, and the hardware flag of
/// `GetIfEntry2`. `Some(false)` when no adapter holds it. Reads only.
pub(crate) fn link_up(address: Ipv4Addr) -> Option<bool> {
    let read = with_adapter(address, |a| {
        // SAFETY: `a` is an entry of a list `GetAdaptersAddresses` wrote;
        // the row is a plain struct of numbers, for which zero is valid.
        let hardware = unsafe {
            let mut row: MIB_IF_ROW2 = std::mem::zeroed();
            row.InterfaceLuid = a.Luid;
            row.InterfaceIndex = a.Anonymous1.Anonymous.IfIndex;
            (GetIfEntry2(&mut row) == NO_ERROR)
                .then_some(row.InterfaceAndOperStatusFlags._bitfield & 1 != 0)
        };
        windows_link_up(a.OperStatus, hardware)
    });
    match read {
        Ok(Some(up)) => up,
        Ok(None) => Some(false),
        Err(()) => None,
    }
}

/// As [`link_up`], of the adapter with the system's index `index`, asked
/// alone: the adapters are not listed.
pub(crate) fn link_up_by_index(index: u32) -> Option<bool> {
    // SAFETY: the row is a plain struct of numbers, for which zero is valid;
    // the call reads its index and fills in the rest.
    unsafe {
        let mut row: MIB_IF_ROW2 = std::mem::zeroed();
        row.InterfaceIndex = index;
        if GetIfEntry2(&mut row) != NO_ERROR {
            return None;
        }
        let hardware = row.InterfaceAndOperStatusFlags._bitfield & 1 != 0;
        windows_link_up(row.OperStatus, Some(hardware))
    }
}

/// The hardware (MAC) address of the adapter holding `address`
/// (`PhysicalAddress` of `GetAdaptersAddresses`), when it has a usable
/// one ([`crate::net::usable_hardware_address`]). Reads only.
pub(crate) fn hardware_address(address: Ipv4Addr) -> Option<[u8; 6]> {
    with_adapter(address, |a| {
        let length = (a.PhysicalAddressLength as usize).min(a.PhysicalAddress.len());
        crate::net::usable_hardware_address(&a.PhysicalAddress[..length])
    })
    .ok()
    .flatten()
    .flatten()
}

/// Whether `adapter` has `address` among its IPv4 unicast addresses.
///
/// # Safety
/// `adapter` is a valid entry of a list `GetAdaptersAddresses` wrote.
unsafe fn holds(adapter: &IP_ADAPTER_ADDRESSES_LH, address: Ipv4Addr) -> bool {
    let mut unicast = adapter.FirstUnicastAddress;
    while !unicast.is_null() {
        let u = &*unicast;
        let socket = u.Address.lpSockaddr;
        if !socket.is_null() && (*socket).sa_family == AF_INET {
            let v4 = &*(socket as *const SOCKADDR_IN);
            if Ipv4Addr::from(u32::from_be(v4.sin_addr.S_un.S_addr)) == address {
                return true;
            }
        }
        unicast = u.Next;
    }
    false
}
