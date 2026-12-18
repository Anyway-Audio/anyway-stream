// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! Which peers are taken: by default only those on the `--interface`
//! address's own subnet, read from the interface's mask.

use std::fmt;
use std::net::Ipv4Addr;

/// Which peers a side talks to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PeerRule {
    /// Only addresses on this address's subnet.
    Subnet { address: Ipv4Addr, mask: Ipv4Addr },
    /// Any address (`--allow-any-peer`).
    Any,
}

impl PeerRule {
    /// The rule for an interface: its subnet, from its mask; with no mask
    /// to be read, an error, unless `allow_any`.
    pub fn for_interface(interface: Ipv4Addr, allow_any: bool) -> Result<PeerRule, String> {
        if allow_any {
            return Ok(PeerRule::Any);
        }
        Self::from_mask(interface, netmask(interface), false)
    }

    /// The rule for `interface` with the mask read for it (`None` when it
    /// could not be read). A mask of 0.0.0.0 (/0) takes every address, so
    /// it is not a subnet: refused, as an unread mask is, unless any peer
    /// is allowed.
    pub fn from_mask(
        interface: Ipv4Addr,
        mask: Option<Ipv4Addr>,
        allow_any: bool,
    ) -> Result<PeerRule, String> {
        if allow_any {
            return Ok(PeerRule::Any);
        }
        match mask {
            Some(mask) if mask.is_unspecified() => Err(format!(
                "the subnet mask of {interface} is 0.0.0.0 (/0), which takes every address, so \
                 peers cannot be checked to be on its subnet: give --allow-any-peer to take a \
                 peer from anywhere"
            )),
            Some(mask) => Ok(PeerRule::Subnet {
                address: interface,
                mask,
            }),
            None => Err(format!(
                "the subnet mask of {interface} could not be read (does an interface of this \
                 machine hold it?), so peers cannot be checked to be on its subnet: give \
                 --allow-any-peer to take a peer from anywhere"
            )),
        }
    }

    pub fn allows(&self, peer: Ipv4Addr) -> bool {
        match *self {
            PeerRule::Any => true,
            PeerRule::Subnet { address, mask } => {
                let mask = u32::from(mask);
                u32::from(address) & mask == u32::from(peer) & mask
            }
        }
    }
}

impl fmt::Display for PeerRule {
    /// The subnet as `network/prefix`, or `any address`.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match *self {
            PeerRule::Any => f.write_str("any address"),
            PeerRule::Subnet { address, mask } => {
                let mask = u32::from(mask);
                let network = Ipv4Addr::from(u32::from(address) & mask);
                write!(f, "{network}/{}", mask.count_ones())
            }
        }
    }
}

/// The mask of the interface that holds `address`, if one does.
#[cfg(unix)]
pub fn netmask(address: Ipv4Addr) -> Option<Ipv4Addr> {
    let mut list: *mut libc::ifaddrs = std::ptr::null_mut();
    // SAFETY: getifaddrs fills `list` with a list this function frees
    // below, and is read only while it lives.
    if unsafe { libc::getifaddrs(&mut list) } != 0 {
        return None;
    }
    let mut found = None;
    let mut at = list;
    while !at.is_null() {
        // SAFETY: `at` is an entry of the list getifaddrs gave.
        let entry = unsafe { &*at };
        at = entry.ifa_next;
        if entry.ifa_addr.is_null() || entry.ifa_netmask.is_null() {
            continue;
        }
        // SAFETY: `ifa_addr` points to a socket address of the entry, and
        // every one starts with a `sockaddr`'s fields.
        let family = unsafe { (*entry.ifa_addr).sa_family } as libc::c_int;
        if family != libc::AF_INET {
            continue;
        }
        // SAFETY: an AF_INET address is a whole `sockaddr_in`.
        let own = unsafe { ipv4_of(entry.ifa_addr, std::mem::size_of::<libc::sockaddr_in>()) };
        if own == address {
            // SAFETY: the netmask of an AF_INET entry is a `sockaddr_in`,
            // or on BSD-derived systems may be one cut short (its
            // `sa_len`): only the octets it holds are read.
            found = Some(unsafe { ipv4_of(entry.ifa_netmask, sockaddr_len(entry.ifa_netmask)) });
            break;
        }
    }
    // SAFETY: frees the list getifaddrs made, once.
    unsafe { libc::freeifaddrs(list) };
    found
}

/// The IPv4 address of the socket address at `sa`, of which only the
/// first `len` octets are read; octets past them are taken as zero (as
/// BSD-derived systems cut a netmask's trailing zero octets).
///
/// # Safety
///
/// `sa` must be valid for reads of `len` octets.
#[cfg(unix)]
unsafe fn ipv4_of(sa: *const libc::sockaddr, len: usize) -> Ipv4Addr {
    let mut whole: libc::sockaddr_in = unsafe { std::mem::zeroed() };
    let len = len.min(std::mem::size_of::<libc::sockaddr_in>());
    // SAFETY: `sa` holds `len` readable octets (the caller's promise),
    // `whole` has room for them, and the two do not overlap.
    unsafe {
        std::ptr::copy_nonoverlapping(sa.cast::<u8>(), (&raw mut whole).cast::<u8>(), len);
    }
    Ipv4Addr::from(u32::from_be(whole.sin_addr.s_addr))
}

/// How many octets the socket address at `sa` holds: its `sa_len` on
/// BSD-derived systems, a whole `sockaddr_in` elsewhere (Linux gives an
/// AF_INET entry's netmask in full).
///
/// # Safety
///
/// `sa` must point to a socket address.
#[cfg(unix)]
unsafe fn sockaddr_len(sa: *const libc::sockaddr) -> usize {
    #[cfg(any(
        target_os = "macos",
        target_os = "ios",
        target_os = "freebsd",
        target_os = "openbsd",
        target_os = "netbsd",
        target_os = "dragonfly"
    ))]
    {
        // SAFETY: every socket address there starts with `sa_len`.
        usize::from(unsafe { (*sa).sa_len })
    }
    #[cfg(not(any(
        target_os = "macos",
        target_os = "ios",
        target_os = "freebsd",
        target_os = "openbsd",
        target_os = "netbsd",
        target_os = "dragonfly"
    )))]
    {
        let _ = sa;
        std::mem::size_of::<libc::sockaddr_in>()
    }
}

#[cfg(not(unix))]
pub use crate::portable::netmask;

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::Ipv4Addr;

    #[cfg(unix)]
    #[test]
    fn the_loopback_mask_is_read_and_an_unheld_address_has_none() {
        assert_eq!(netmask(Ipv4Addr::new(203, 0, 113, 77)), None);
        // 127.0.0.1 is held with a mask of /8 on Linux and macOS alike,
        // where loopback is up; a bare network namespace has it down.
        match netmask(Ipv4Addr::LOCALHOST) {
            Some(mask) => assert_eq!(mask, Ipv4Addr::new(255, 0, 0, 0)),
            None => eprintln!("127.0.0.1 is not assigned here: skipped"),
        }
    }

    #[test]
    fn a_subnet_takes_its_own_addresses_only() {
        let rule = PeerRule::Subnet {
            address: Ipv4Addr::new(192, 0, 2, 10),
            mask: Ipv4Addr::new(255, 255, 255, 0),
        };
        assert!(rule.allows(Ipv4Addr::new(192, 0, 2, 20)));
        assert!(rule.allows(Ipv4Addr::new(192, 0, 2, 255)));
        assert!(!rule.allows(Ipv4Addr::new(192, 0, 3, 20)));
        assert!(!rule.allows(Ipv4Addr::new(198, 51, 100, 20)));
        assert_eq!(rule.to_string(), "192.0.2.0/24");
        let one = PeerRule::Subnet {
            address: Ipv4Addr::LOCALHOST,
            mask: Ipv4Addr::BROADCAST,
        };
        assert!(one.allows(Ipv4Addr::LOCALHOST));
        assert!(!one.allows(Ipv4Addr::new(127, 0, 0, 2)));
        assert!(PeerRule::Any.allows(Ipv4Addr::new(198, 51, 100, 1)));
    }

    #[test]
    fn the_rule_comes_from_the_interfaces_mask_or_is_refused() {
        // Loopback's mask is readable here (255.0.0.0 on Linux and macOS).
        let rule = PeerRule::for_interface(Ipv4Addr::LOCALHOST, false).unwrap();
        assert!(rule.allows(Ipv4Addr::new(127, 0, 0, 2)));
        assert!(!rule.allows(Ipv4Addr::new(192, 0, 2, 1)));
        // An address no interface holds: no mask, refused unless any peer
        // is allowed.
        let nowhere = Ipv4Addr::new(192, 0, 2, 254);
        let error = PeerRule::for_interface(nowhere, false).unwrap_err();
        assert!(error.contains("--allow-any-peer"), "{error}");
        assert_eq!(
            PeerRule::for_interface(nowhere, true).unwrap(),
            PeerRule::Any
        );
        assert!(!error.contains("  "), "{error}");
    }

    #[test]
    fn a_mask_of_nothing_is_not_a_subnet() {
        let address = Ipv4Addr::new(192, 0, 2, 10);
        let error = PeerRule::from_mask(address, Some(Ipv4Addr::UNSPECIFIED), false).unwrap_err();
        assert!(
            error.contains("/0") && error.contains("--allow-any-peer"),
            "{error}"
        );
        assert_eq!(
            PeerRule::from_mask(address, Some(Ipv4Addr::UNSPECIFIED), true).unwrap(),
            PeerRule::Any
        );
        assert!(PeerRule::from_mask(address, None, false).is_err());
        let rule = PeerRule::from_mask(address, Some(Ipv4Addr::new(255, 255, 255, 0)), false);
        assert_eq!(rule.unwrap().to_string(), "192.0.2.0/24");
    }
}
