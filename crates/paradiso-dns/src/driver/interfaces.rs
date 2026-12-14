// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! The system's IPv4 interfaces, and which of them the driver uses.

use std::collections::BTreeMap;
use std::io;
use std::net::{IpAddr, Ipv4Addr};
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
/// Up and multicast are read from `/sys/class/net/<name>/flags` on
/// Linux and from `getifaddrs` on macOS; elsewhere they are assumed.
pub fn list_interfaces() -> io::Result<Vec<InterfaceInfo>> {
    let mut by_index: BTreeMap<IfIndex, InterfaceInfo> = BTreeMap::new();
    for interface in if_addrs::get_if_addrs()? {
        let (Some(index), if_addrs::IfAddr::V4(v4)) = (interface.index, &interface.addr) else {
            continue;
        };
        let index = IfIndex(index);
        let entry = by_index.entry(index).or_insert_with(|| {
            let (up, multicast) = flags(&interface.name);
            InterfaceInfo {
                index,
                name: interface.name.clone(),
                addresses: Vec::new(),
                loopback: false,
                up,
                multicast,
            }
        });
        if !entry.addresses.iter().any(|(a, _)| *a == v4.ip) {
            entry.addresses.push((v4.ip, v4.netmask));
        }
        entry.loopback |= matches!(interface.ip(), IpAddr::V4(a) if a.is_loopback());
    }
    Ok(by_index.into_values().collect())
}

/// The interfaces of `all` that `choice` takes, with loopback as asked.
/// With `loopback_only`, nothing else is taken, whatever was chosen.
pub(crate) fn select(
    all: &[InterfaceInfo],
    choice: &InterfaceChoice,
    include_loopback: bool,
    loopback_only: bool,
) -> Vec<InterfaceInfo> {
    all.iter()
        .filter(|i| i.up && !i.addresses.is_empty())
        .filter(|i| !loopback_only || i.loopback)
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

/// (up, multicast) for the interface called `name`.
#[cfg(target_os = "linux")]
fn flags(name: &str) -> (bool, bool) {
    // linux/if.h.
    const IFF_UP: u32 = 0x1;
    const IFF_MULTICAST: u32 = 0x1000;
    // An alias label ("eth0:1") has no directory: its device's flags.
    let device = name.split(':').next().unwrap_or(name);
    let path = std::format!("/sys/class/net/{device}/flags");
    let read = std::fs::read_to_string(path).ok().and_then(|text| {
        let text = text.trim();
        u32::from_str_radix(text.strip_prefix("0x").unwrap_or(text), 16).ok()
    });
    match read {
        Some(flags) => (flags & IFF_UP != 0, flags & IFF_MULTICAST != 0),
        None => (true, true),
    }
}

#[cfg(target_os = "macos")]
#[allow(unsafe_code)]
fn flags(name: &str) -> (bool, bool) {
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
        return (true, true);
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
            return (flag(libc::IFF_UP), flag(libc::IFF_MULTICAST));
        }
        entry = next;
    }
    (true, true)
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn flags(_name: &str) -> (bool, bool) {
    (true, true)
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
