// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! Which addresses a link may use, to call and to be called from.
//!
//! A link does not encrypt its audio yet, so it runs only inside a private
//! network or a VPN. This is an allow rule: an address is refused unless it
//! is in one of these blocks.
//!
//! | Allowed | Why |
//! |---|---|
//! | 10.0.0.0/8, 172.16.0.0/12, 192.168.0.0/16 | private networks (RFC 1918) |
//! | 100.64.0.0/10 | shared address space (RFC 6598): Tailscale's IPv4 addresses |
//! | fd00::/8 | unique local IPv6, locally assigned (RFC 4193): Tailscale's IPv6, WireGuard set-ups |
//! | 169.254.0.0/16, fe80::/10 | link-local (RFC 3927, RFC 4291): never leaves one cable |
//! | 127.0.0.0/8, ::1 | this machine |
//!
//! An IPv4 address written as IPv6 (`::ffff:a.b.c.d`) is judged as the IPv4
//! address it is. Everything else is refused: public addresses, multicast,
//! broadcast, documentation and test blocks, 6to4, Teredo and NAT64 (which
//! carry a public IPv4 address inside), and `fc00::/8`, the half of the
//! unique local block that RFC 4193 leaves undefined and that some public
//! overlay networks use.
//!
//! What the rule cannot see: inside 100.64.0.0/10 an address may also belong
//! to another customer of an internet provider that uses carrier-grade NAT.
//! The listening end therefore names the addresses that may call it (see
//! [`crate::session`]).

use core::fmt;
use core::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};

/// The kind of address a link may use.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum Kind {
    /// This machine.
    Loopback,
    /// One cable or one Wi-Fi network, never routed.
    LinkLocal,
    /// A private IPv4 network.
    Private,
    /// 100.64.0.0/10: Tailscale, or a provider's carrier-grade NAT.
    Shared,
    /// Unique local IPv6, `fd00::/8`.
    UniqueLocal,
}

/// An address a link may not use.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum Refused {
    /// It is in none of the blocks above.
    NotPrivate(IpAddr),
    /// A link-local IPv6 address that does not say on which network: the
    /// same address may be another machine on each.
    NoZone(IpAddr),
}

impl fmt::Display for Refused {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Refused::NotPrivate(address) => write!(
                f,
                "{address} is not a private or VPN address. A link does not encrypt its audio \
                 yet, so it runs only inside a private network or a VPN (Tailscale, WireGuard): \
                 use the other end's address there"
            ),
            Refused::NoZone(address) => write!(
                f,
                "{address} is a link-local address, and does not say on which network: write it \
                 as [{address}%N]:PORT, N being the number of the network interface"
            ),
        }
    }
}

impl core::error::Error for Refused {}

/// The address as itself: an IPv4 address written as IPv6
/// (`::ffff:a.b.c.d`) becomes the IPv4 address.
pub fn canonical(address: IpAddr) -> IpAddr {
    match address {
        IpAddr::V6(v6) => v6.to_ipv4_mapped().map_or(address, IpAddr::V4),
        v4 => v4,
    }
}

/// What kind of private address this is, or that it is none.
pub fn check(address: IpAddr) -> Result<Kind, Refused> {
    let kind = match canonical(address) {
        IpAddr::V4(v4) => v4_kind(v4),
        IpAddr::V6(v6) => v6_kind(v6),
    };
    kind.ok_or(Refused::NotPrivate(address))
}

/// An address with the network it is on: what one end of a link is told by.
/// The port is no part of it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Host {
    address: IpAddr,
    /// The zone of a link-local IPv6 address; 0 for any other.
    zone: u32,
}

impl Host {
    /// The host of a socket address, if a link may use it. A link-local IPv6
    /// address must have its zone.
    pub fn of(address: SocketAddr) -> Result<Host, Refused> {
        let kind = check(address.ip())?;
        let zone = match address {
            SocketAddr::V6(v6) if kind == Kind::LinkLocal && v6.ip().to_ipv4_mapped().is_none() => {
                if v6.scope_id() == 0 {
                    return Err(Refused::NoZone(address.ip()));
                }
                v6.scope_id()
            }
            _ => 0,
        };
        Ok(Host {
            address: canonical(address.ip()),
            zone,
        })
    }
}

fn v4_kind(address: Ipv4Addr) -> Option<Kind> {
    match address.octets() {
        [127, ..] => Some(Kind::Loopback),
        [10, ..] | [172, 16..=31, ..] | [192, 168, ..] => Some(Kind::Private),
        [100, 64..=127, ..] => Some(Kind::Shared),
        [169, 254, ..] => Some(Kind::LinkLocal),
        _ => None,
    }
}

fn v6_kind(address: Ipv6Addr) -> Option<Kind> {
    if address == Ipv6Addr::LOCALHOST {
        return Some(Kind::Loopback);
    }
    let first = address.segments()[0];
    match first {
        0xfd00..=0xfdff => Some(Kind::UniqueLocal),
        0xfe80..=0xfebf => Some(Kind::LinkLocal),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::string::ToString;

    fn kind(text: &str) -> Option<Kind> {
        check(text.parse().unwrap()).ok()
    }

    #[test]
    fn each_allowed_block_to_its_edges_and_no_further() {
        for (inside, just_outside, expected) in [
            (
                ["10.0.0.0", "10.255.255.255"],
                ["9.255.255.255", "11.0.0.0"],
                Kind::Private,
            ),
            (
                ["172.16.0.0", "172.31.255.255"],
                ["172.15.255.255", "172.32.0.0"],
                Kind::Private,
            ),
            (
                ["192.168.0.0", "192.168.255.255"],
                ["192.167.255.255", "192.169.0.0"],
                Kind::Private,
            ),
            (
                ["100.64.0.0", "100.127.255.255"],
                ["100.63.255.255", "100.128.0.0"],
                Kind::Shared,
            ),
            (
                ["169.254.0.0", "169.254.255.255"],
                ["169.253.255.255", "169.255.0.0"],
                Kind::LinkLocal,
            ),
            (
                ["127.0.0.0", "127.255.255.255"],
                ["126.255.255.255", "128.0.0.0"],
                Kind::Loopback,
            ),
            (
                ["fd00::", "fdff:ffff:ffff:ffff:ffff:ffff:ffff:ffff"],
                ["fcff:ffff:ffff:ffff:ffff:ffff:ffff:ffff", "fe00::"],
                Kind::UniqueLocal,
            ),
            (
                ["fe80::", "febf:ffff:ffff:ffff:ffff:ffff:ffff:ffff"],
                ["fe7f:ffff:ffff:ffff:ffff:ffff:ffff:ffff", "fec0::"],
                Kind::LinkLocal,
            ),
            (["::1", "::1"], ["::", "::2"], Kind::Loopback),
        ] {
            for address in inside {
                assert_eq!(kind(address), Some(expected), "{address}");
            }
            for address in just_outside {
                assert_eq!(kind(address), None, "{address}");
            }
        }
    }

    #[test]
    fn everything_else_is_refused() {
        for address in [
            "0.0.0.0",
            "0.1.2.3",
            "1.1.1.1",
            "8.8.8.8",
            "192.0.0.1",
            "192.0.2.1",
            "192.88.99.1",
            "198.18.0.1",
            "198.51.100.1",
            "203.0.113.1",
            "224.0.0.1",
            "239.69.1.1",
            "240.0.0.1",
            "255.255.255.255",
            "::",
            "fc00::1",
            "2001:db8::1",
            "2606:4700::1111",
            "ff02::1",
            // A private IPv4 address inside a transition block is still
            // carried by public machines.
            "2002:a00:1::1",
            "2001:0:a00:1::1",
            "64:ff9b::a00:1",
            // The deprecated IPv4-compatible form.
            "::10.0.0.1",
        ] {
            assert_eq!(kind(address), None, "{address}");
        }
    }

    #[test]
    fn an_ipv4_address_written_as_ipv6_is_judged_as_ipv4() {
        assert_eq!(kind("::ffff:10.0.0.1"), Some(Kind::Private));
        assert_eq!(kind("::ffff:100.100.1.2"), Some(Kind::Shared));
        assert_eq!(kind("::ffff:8.8.8.8"), None);
        assert_eq!(
            canonical("::ffff:127.0.0.1".parse().unwrap()),
            "127.0.0.1".parse::<IpAddr>().unwrap()
        );
    }

    /// Every IPv4 address by its first two octets, against the rule written
    /// a second way.
    #[test]
    fn every_sixteen_bit_ipv4_prefix() {
        for a in 0..=255u8 {
            for b in 0..=255u8 {
                let address = Ipv4Addr::new(a, b, 3, 4);
                let allowed = address.is_private()
                    || address.is_loopback()
                    || address.is_link_local()
                    || (u32::from(address) & 0xffc0_0000) == 0x6440_0000;
                assert_eq!(check(address.into()).is_ok(), allowed, "{address}");
            }
        }
    }

    #[test]
    fn a_link_local_ipv6_host_is_told_by_its_zone_too() {
        let host = |text: &str| Host::of(text.parse().unwrap());
        assert_eq!(
            host("[fe80::1]:5010"),
            Err(Refused::NoZone("fe80::1".parse().unwrap()))
        );
        assert_ne!(host("[fe80::1%2]:5010"), host("[fe80::1%3]:5010"));
        assert_eq!(host("[fe80::1%2]:5010"), host("[fe80::1%2]:4000"));
        // Elsewhere a zone means nothing.
        assert_eq!(host("[::1%2]:5010"), host("[::1]:5010"));
        assert_eq!(host("[::ffff:127.0.0.1]:1"), host("127.0.0.1:2"));
        assert!(host("8.8.8.8:5010").is_err());
    }

    #[test]
    fn a_refusal_says_the_address_and_what_to_do() {
        let words = check("8.8.8.8".parse().unwrap()).unwrap_err().to_string();
        assert!(words.starts_with("8.8.8.8 is not a private or VPN address"));
        assert!(words.contains("VPN (Tailscale, WireGuard)"));
    }
}
