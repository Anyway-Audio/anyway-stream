// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! The system's IPv4 interfaces, and which of them the driver uses.

use std::collections::BTreeMap;
use std::io;
use std::net::Ipv4Addr;
use std::string::String;
use std::vec::Vec;

use crate::sd::IfIndex;

/// An IPv4 interface of this machine, as [`list_interfaces`] finds it.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct InterfaceInfo {
    /// Its index, as the system numbers it.
    pub index: IfIndex,
    /// Its name, as the system gives it.
    pub name: String,
    /// Its IPv4 addresses with their netmasks, as listed.
    pub addresses: Vec<(Ipv4Addr, Ipv4Addr)>,
    /// A loopback interface (an address in 127.0.0.0/8).
    pub loopback: bool,
    /// Up (`IFF_UP`), or not known to be down.
    pub up: bool,
    /// Able to multicast (`IFF_MULTICAST`), or not known not to be.
    /// Linux's loopback does not say it is, and multicast works there all
    /// the same (see the module documentation of `driver`).
    pub multicast: bool,
}

impl InterfaceInfo {
    /// Its IPv4 addresses, without netmasks.
    pub fn ipv4(&self) -> Vec<Ipv4Addr> {
        self.addresses.iter().map(|(address, _)| *address).collect()
    }
}

/// Which interfaces the driver uses. Whatever is chosen, an interface is
/// used only while it is up and has an IPv4 address.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum InterfaceChoice {
    /// Every interface that is up, can multicast and has an IPv4
    /// address; loopback only if [`crate::driver::MdnsConfig::include_loopback`].
    AllMulticast,
    /// The interfaces of these names (loopback too, if named).
    Names(Vec<String>),
    /// The interfaces holding these addresses (loopback too, if given).
    Addresses(Vec<Ipv4Addr>),
    /// The interfaces of these indexes (loopback too, if given).
    Indexes(Vec<IfIndex>),
}

/// Lists this machine's interfaces that have an IPv4 address and an
/// index, one entry per interface with all its addresses, in index order.
/// Up, multicast and loopback are read from `/sys/class/net/<name>/flags`
/// on Linux and from `getifaddrs` on macOS (`IFF_UP`, `IFF_MULTICAST`,
/// `IFF_LOOPBACK`); elsewhere up and multicast are assumed and loopback
/// is judged by a 127/8 address.
pub fn list_interfaces() -> io::Result<Vec<InterfaceInfo>> {
    let mut by_index: BTreeMap<IfIndex, InterfaceInfo> = BTreeMap::new();
    let mut flagged: BTreeMap<IfIndex, Option<bool>> = BTreeMap::new();
    for interface in if_addrs::get_if_addrs()? {
        let (Some(index), if_addrs::IfAddr::V4(v4)) = (interface.index, &interface.addr) else {
            continue;
        };
        let index = IfIndex(index);
        let entry = by_index.entry(index).or_insert_with(|| {
            let read = flags(&interface.name);
            flagged.insert(index, read.loopback);
            InterfaceInfo {
                index,
                name: interface.name.clone(),
                addresses: Vec::new(),
                loopback: false,
                up: read.up,
                multicast: read.multicast,
            }
        });
        if !entry.addresses.iter().any(|(a, _)| *a == v4.ip) {
            entry.addresses.push((v4.ip, v4.netmask));
        }
    }
    for (index, entry) in &mut by_index {
        let flag = flagged.get(index).copied().flatten();
        entry.loopback = is_loopback(flag, &entry.addresses);
    }
    Ok(by_index.into_values().collect())
}

/// Loopback by the system's `IFF_LOOPBACK` flag where it was read, else
/// by holding an address in 127/8.
pub(crate) fn is_loopback(flag: Option<bool>, addresses: &[(Ipv4Addr, Ipv4Addr)]) -> bool {
    flag.unwrap_or_else(|| addresses.iter().any(|(a, _)| a.is_loopback()))
}

/// The interfaces of `all` that `choice` takes, with loopback as asked.
/// With `loopback_only` (the test hook), only an interface that is both
/// loopback and holds a 127/8 address is taken, whatever was chosen.
pub(crate) fn select(
    all: &[InterfaceInfo],
    choice: &InterfaceChoice,
    include_loopback: bool,
    loopback_only: bool,
) -> Vec<InterfaceInfo> {
    all.iter()
        .filter(|i| i.up && !i.addresses.is_empty())
        .filter(|i| {
            !loopback_only || (i.loopback && i.addresses.iter().any(|(a, _)| a.is_loopback()))
        })
        .filter(|i| match choice {
            InterfaceChoice::AllMulticast => {
                if i.loopback {
                    include_loopback || loopback_only
                } else {
                    i.multicast
                }
            }
            InterfaceChoice::Names(names) => names.contains(&i.name),
            InterfaceChoice::Addresses(addresses) => {
                i.addresses.iter().any(|(a, _)| addresses.contains(a))
            }
            InterfaceChoice::Indexes(indexes) => indexes.contains(&i.index),
        })
        .cloned()
        .collect()
}

/// Whether `source` is on one of the subnets of `addresses` (RFC 6762
/// §11's second test of a packet from the local link).
pub(crate) fn on_subnet(addresses: &[(Ipv4Addr, Ipv4Addr)], source: Ipv4Addr) -> bool {
    addresses.iter().any(|(address, mask)| {
        let mask = u32::from(*mask);
        mask != 0 && u32::from(*address) & mask == u32::from(source) & mask
    })
}

/// An interface's flags, as far as they could be read.
struct Flags {
    up: bool,
    multicast: bool,
    /// `None`: not read.
    loopback: Option<bool>,
}

/// Flags not read: up and multicast assumed.
const UNREAD: Flags = Flags {
    up: true,
    multicast: true,
    loopback: None,
};

/// The flags of the interface called `name`.
#[cfg(target_os = "linux")]
fn flags(name: &str) -> Flags {
    // linux/if.h.
    const IFF_UP: u32 = 0x1;
    const IFF_LOOPBACK: u32 = 0x8;
    const IFF_MULTICAST: u32 = 0x1000;
    // An alias label ("eth0:1") has no directory: its device's flags.
    let device = name.split(':').next().unwrap_or(name);
    let path = std::format!("/sys/class/net/{device}/flags");
    let read = std::fs::read_to_string(path).ok().and_then(|text| {
        let text = text.trim();
        u32::from_str_radix(text.strip_prefix("0x").unwrap_or(text), 16).ok()
    });
    match read {
        Some(flags) => Flags {
            up: flags & IFF_UP != 0,
            multicast: flags & IFF_MULTICAST != 0,
            loopback: Some(flags & IFF_LOOPBACK != 0),
        },
        None => UNREAD,
    }
}

#[cfg(target_os = "macos")]
#[allow(unsafe_code)]
fn flags(name: &str) -> Flags {
    struct List(*mut libc::ifaddrs);
    impl Drop for List {
        fn drop(&mut self) {
            if !self.0.is_null() {
                // SAFETY: frees the list getifaddrs made, once.
                unsafe { libc::freeifaddrs(self.0) };
            }
        }
    }
    let mut list = List(core::ptr::null_mut());
    // SAFETY: getifaddrs writes a pointer to a list it allocates, freed
    // by `List`'s drop.
    if unsafe { libc::getifaddrs(&mut list.0) } != 0 {
        return UNREAD;
    }
    let mut entry = list.0;
    while !entry.is_null() {
        // SAFETY: `entry` is a node of the list, alive until it is freed;
        // its name is a NUL-terminated string.
        let (found, flags, next) = unsafe {
            let node = &*entry;
            let found = !node.ifa_name.is_null()
                && core::ffi::CStr::from_ptr(node.ifa_name).to_bytes() == name.as_bytes();
            (found, node.ifa_flags, node.ifa_next)
        };
        if found {
            let flag = |bit: libc::c_int| flags & bit as libc::c_uint != 0;
            return Flags {
                up: flag(libc::IFF_UP),
                multicast: flag(libc::IFF_MULTICAST),
                loopback: Some(flag(libc::IFF_LOOPBACK)),
            };
        }
        entry = next;
    }
    UNREAD
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn flags(_name: &str) -> Flags {
    UNREAD
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::string::ToString;
    use std::vec;

    fn interface(index: u32, name: &str, address: [u8; 4], multicast: bool) -> InterfaceInfo {
        let address = Ipv4Addr::from(address);
        InterfaceInfo {
            index: IfIndex(index),
            name: name.to_string(),
            addresses: vec![(address, Ipv4Addr::new(255, 255, 255, 0))],
            loopback: address.is_loopback(),
            up: true,
            multicast,
        }
    }

    fn indexes(chosen: &[InterfaceInfo]) -> Vec<u32> {
        chosen.iter().map(|i| i.index.0).collect()
    }

    #[test]
    fn every_multicast_interface_but_loopback_by_default() {
        let mut down = interface(4, "down0", [192, 0, 2, 9], true);
        down.up = false;
        let all = [
            // Linux's loopback does not say it can multicast.
            interface(1, "lo", [127, 0, 0, 1], false),
            interface(2, "wired0", [192, 0, 2, 1], true),
            interface(3, "tunnel0", [198, 51, 100, 1], false),
            down,
        ];
        let choice = InterfaceChoice::AllMulticast;
        assert_eq!(indexes(&select(&all, &choice, false, false)), [2]);
        assert_eq!(indexes(&select(&all, &choice, true, false)), [1, 2]);
        // The test plan: loopback only, whatever was chosen.
        assert_eq!(indexes(&select(&all, &choice, false, true)), [1]);
        let listed = InterfaceChoice::Addresses(vec![Ipv4Addr::new(192, 0, 2, 1)]);
        assert_eq!(indexes(&select(&all, &listed, false, true)), [] as [u32; 0]);
    }

    #[test]
    fn a_given_list_is_taken_as_given() {
        let all = [
            interface(1, "lo", [127, 0, 0, 1], false),
            interface(2, "wired0", [192, 0, 2, 1], true),
            interface(3, "tunnel0", [198, 51, 100, 1], false),
        ];
        let by_address = InterfaceChoice::Addresses(vec![Ipv4Addr::LOCALHOST]);
        assert_eq!(indexes(&select(&all, &by_address, false, false)), [1]);
        let by_name = InterfaceChoice::Names(vec!["tunnel0".to_string()]);
        assert_eq!(indexes(&select(&all, &by_name, false, false)), [3]);
        let by_index = InterfaceChoice::Indexes(vec![IfIndex(2), IfIndex(9)]);
        assert_eq!(indexes(&select(&all, &by_index, false, false)), [2]);
    }

    #[test]
    fn loopback_is_the_flag_where_the_system_gives_it() {
        let local = [(Ipv4Addr::LOCALHOST, Ipv4Addr::new(255, 0, 0, 0))];
        let other = [(Ipv4Addr::new(192, 0, 2, 1), Ipv4Addr::new(255, 255, 255, 0))];
        assert!(is_loopback(Some(true), &other));
        assert!(!is_loopback(Some(false), &local));
        // No flag known: by the address.
        assert!(is_loopback(None, &local));
        assert!(!is_loopback(None, &other));
    }

    #[test]
    fn the_test_plan_takes_only_a_flagged_loopback_holding_127() {
        // Flagged loopback but no 127/8 address, and a 127/8 address on
        // an interface not flagged loopback: neither, for the test plan.
        let mut flagged = interface(7, "odd0", [192, 0, 2, 7], true);
        flagged.loopback = true;
        let unflagged = InterfaceInfo {
            loopback: false,
            ..interface(8, "dummy0", [127, 0, 0, 9], true)
        };
        let lo = interface(1, "lo", [127, 0, 0, 1], false);
        let all = [lo, flagged, unflagged];
        let choice = InterfaceChoice::AllMulticast;
        assert_eq!(indexes(&select(&all, &choice, false, true)), [1]);
    }

    #[test]
    fn the_subnet_test() {
        let held = [(Ipv4Addr::new(192, 0, 2, 1), Ipv4Addr::new(255, 255, 255, 0))];
        assert!(on_subnet(&held, Ipv4Addr::new(192, 0, 2, 200)));
        assert!(!on_subnet(&held, Ipv4Addr::new(192, 0, 3, 1)));
        // No netmask known: nothing is on it.
        let unknown = [(Ipv4Addr::new(192, 0, 2, 1), Ipv4Addr::UNSPECIFIED)];
        assert!(!on_subnet(&unknown, Ipv4Addr::new(192, 0, 2, 200)));
    }

    #[test]
    fn this_machine_lists_its_loopback() {
        let all = list_interfaces().unwrap();
        let loopback = all.iter().find(|i| i.loopback).expect("a loopback");
        assert!(loopback.ipv4().contains(&Ipv4Addr::LOCALHOST));
        assert!(loopback.up);
    }
}
