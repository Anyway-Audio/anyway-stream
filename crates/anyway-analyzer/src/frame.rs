// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! From a captured frame to the UDP datagram in it: the link layer
//! (Ethernet with up to two VLAN tags, Linux "cooked" captures of the
//! `any` interface, raw IP, and the loopback header), IPv4 or IPv6, UDP.

#[allow(unused_imports)]
use alloc::{
    boxed::Box,
    format,
    string::{String, ToString},
    vec,
    vec::Vec,
};
use core::net::{IpAddr, Ipv4Addr, Ipv6Addr};

/// The link layer of a captured frame, by its number in a capture file
/// (the tcpdump.org link-layer header types).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum LinkType {
    /// The BSD loopback header (0): 4 bytes of address family.
    Null,
    /// Ethernet (1).
    Ethernet,
    /// An IP packet with no link header (101).
    RawIp,
    /// Linux cooked capture, version 1 (113).
    LinuxSll,
    /// An IPv4 packet with no link header (228).
    Ipv4,
    /// An IPv6 packet with no link header (229).
    Ipv6,
    /// Linux cooked capture, version 2 (276).
    LinuxSll2,
}

impl LinkType {
    /// The link type a capture file's number names, if it is one read here.
    pub fn from_number(number: u32) -> Option<LinkType> {
        Some(match number {
            0 => LinkType::Null,
            1 => LinkType::Ethernet,
            101 => LinkType::RawIp,
            113 => LinkType::LinuxSll,
            228 => LinkType::Ipv4,
            229 => LinkType::Ipv6,
            276 => LinkType::LinuxSll2,
            _ => return None,
        })
    }
}

/// One UDP datagram over IPv4 or IPv6 and when it was seen. Made with
/// [`Datagram::new`], then given what else is known of it (its fields
/// are public; more may be added).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub struct Datagram<'a> {
    /// When it was seen, in nanoseconds on the clock that stamped it (a
    /// capture file's: since 1970).
    pub time_ns: i64,
    /// The IP source address.
    pub source: IpAddr,
    /// The IP destination address.
    pub destination: IpAddr,
    /// The UDP source port.
    pub source_port: u16,
    /// The UDP destination port.
    pub destination_port: u16,
    /// The DSCP of the IP header (the upper 6 bits of IPv4's second byte
    /// or of IPv6's traffic class), if known: a socket gives it only
    /// when asked to.
    pub dscp: Option<u8>,
    /// The IP time to live (IPv6: the hop limit) as it was when seen, if
    /// known.
    pub ttl: Option<u8>,
    /// The VLAN id of the outermost 802.1Q tag, if the frame carried one
    /// and the capture kept it.
    pub vlan: Option<u16>,
    /// The UDP payload.
    pub payload: &'a [u8],
}

impl<'a> Datagram<'a> {
    /// A datagram seen at `time_ns` from `source` to `destination`
    /// (addresses and UDP ports), its DSCP, time to live and VLAN not
    /// known.
    pub fn new(
        time_ns: i64,
        source: (IpAddr, u16),
        destination: (IpAddr, u16),
        payload: &'a [u8],
    ) -> Datagram<'a> {
        Datagram {
            time_ns,
            source: source.0,
            destination: destination.0,
            source_port: source.1,
            destination_port: destination.1,
            dscp: None,
            ttl: None,
            vlan: None,
            payload,
        }
    }
}

/// Why a frame gave no datagram.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Skipped {
    /// Not IP (ARP, LLDP, PTP over Ethernet and the rest).
    NotIp,
    /// IP, but not UDP (IGMP, MLD, TCP, ICMP).
    NotUdp,
    /// A fragment of an IP packet: not put back together here.
    Fragment,
    /// Cut short by the capture's snap length, or malformed.
    Truncated,
}

const ETHERTYPE_IPV4: u16 = 0x0800;
const ETHERTYPE_IPV6: u16 = 0x86dd;
const ETHERTYPE_VLAN: u16 = 0x8100;
const ETHERTYPE_QINQ: u16 = 0x88a8;

fn be16(b: &[u8], at: usize) -> Option<u16> {
    Some(u16::from_be_bytes([*b.get(at)?, *b.get(at + 1)?]))
}

/// Reads the datagram in `frame`, seen at `time_ns`.
pub(crate) fn decode(link: LinkType, time_ns: i64, frame: &[u8]) -> Result<Datagram<'_>, Skipped> {
    let mut vlan = None;
    let ip = match link {
        LinkType::Ethernet => {
            let mut at = 12;
            let mut ethertype = be16(frame, at).ok_or(Skipped::Truncated)?;
            while ethertype == ETHERTYPE_VLAN || ethertype == ETHERTYPE_QINQ {
                let tci = be16(frame, at + 2).ok_or(Skipped::Truncated)?;
                vlan.get_or_insert(tci & 0x0fff);
                at += 4;
                ethertype = be16(frame, at).ok_or(Skipped::Truncated)?;
            }
            if ethertype != ETHERTYPE_IPV4 && ethertype != ETHERTYPE_IPV6 {
                return Err(Skipped::NotIp);
            }
            &frame[at + 2..]
        }
        LinkType::LinuxSll => {
            let ethertype = be16(frame, 14).ok_or(Skipped::Truncated)?;
            if ethertype != ETHERTYPE_IPV4 && ethertype != ETHERTYPE_IPV6 {
                return Err(Skipped::NotIp);
            }
            &frame[16..]
        }
        LinkType::LinuxSll2 => {
            let ethertype = be16(frame, 0).ok_or(Skipped::Truncated)?;
            if ethertype != ETHERTYPE_IPV4 && ethertype != ETHERTYPE_IPV6 {
                return Err(Skipped::NotIp);
            }
            frame.get(20..).ok_or(Skipped::Truncated)?
        }
        LinkType::Null => {
            // The address family, in the capturing host's byte order: 2
            // (AF_INET), or 24, 28 or 30 (AF_INET6 on the BSDs and
            // macOS), either way round.
            let family = frame.get(..4).ok_or(Skipped::Truncated)?;
            let family = match family {
                [n, 0, 0, 0] | [0, 0, 0, n] => *n,
                _ => return Err(Skipped::NotIp),
            };
            if !matches!(family, 2 | 24 | 28 | 30) {
                return Err(Skipped::NotIp);
            }
            &frame[4..]
        }
        LinkType::RawIp | LinkType::Ipv4 | LinkType::Ipv6 => frame,
    };
    let first = *ip.first().ok_or(Skipped::Truncated)?;
    match (first >> 4, link) {
        (4, LinkType::Ipv6) | (6, LinkType::Ipv4) => return Err(Skipped::NotIp),
        (4, _) => {}
        (6, _) => return decode_v6(time_ns, vlan, ip),
        _ => return Err(Skipped::NotIp),
    }
    let header_len = usize::from(first & 0x0f) * 4;
    if header_len < 20 || ip.len() < header_len {
        return Err(Skipped::Truncated);
    }
    if ip[9] != 17 {
        return Err(Skipped::NotUdp);
    }
    // More fragments, or a fragment offset: a piece of a larger packet.
    if u16::from_be_bytes([ip[6], ip[7]]) & 0x3fff != 0 {
        return Err(Skipped::Fragment);
    }
    let total = usize::from(u16::from_be_bytes([ip[2], ip[3]]));
    let udp = ip.get(header_len..).ok_or(Skipped::Truncated)?;
    let udp_len = usize::from(be16(udp, 4).ok_or(Skipped::Truncated)?);
    if udp_len < 8 || udp.len() < udp_len || (total != 0 && total < header_len + udp_len) {
        return Err(Skipped::Truncated);
    }
    Ok(Datagram {
        time_ns,
        source: IpAddr::V4(Ipv4Addr::new(ip[12], ip[13], ip[14], ip[15])),
        destination: IpAddr::V4(Ipv4Addr::new(ip[16], ip[17], ip[18], ip[19])),
        source_port: u16::from_be_bytes([udp[0], udp[1]]),
        destination_port: u16::from_be_bytes([udp[2], udp[3]]),
        dscp: Some(ip[1] >> 2),
        ttl: Some(ip[8]),
        vlan,
        payload: &udp[8..udp_len],
    })
}

/// The extension headers stepped over to find the UDP header: more than
/// any real packet carries.
const V6_EXTENSIONS_MAX: usize = 8;

/// Reads the datagram in an IPv6 packet (RFC 8200): the fixed header,
/// then any hop-by-hop, routing and destination options headers.
fn decode_v6(time_ns: i64, vlan: Option<u16>, ip: &[u8]) -> Result<Datagram<'_>, Skipped> {
    let fixed = ip.get(..40).ok_or(Skipped::Truncated)?;
    let payload_len = usize::from(u16::from_be_bytes([fixed[4], fixed[5]]));
    // A payload length of 0 is a jumbogram's (RFC 2675): not read here.
    let mut rest = ip
        .get(40..40 + payload_len)
        .filter(|_| payload_len != 0)
        .ok_or(Skipped::Truncated)?;
    let mut next = fixed[6];
    for _ in 0..V6_EXTENSIONS_MAX {
        match next {
            17 => {
                let udp_len = usize::from(be16(rest, 4).ok_or(Skipped::Truncated)?);
                if udp_len < 8 || rest.len() < udp_len {
                    return Err(Skipped::Truncated);
                }
                let address = |at: usize| {
                    let mut octets = [0u8; 16];
                    octets.copy_from_slice(&fixed[at..at + 16]);
                    IpAddr::V6(Ipv6Addr::from(octets))
                };
                return Ok(Datagram {
                    time_ns,
                    source: address(8),
                    destination: address(24),
                    source_port: u16::from_be_bytes([rest[0], rest[1]]),
                    destination_port: u16::from_be_bytes([rest[2], rest[3]]),
                    // The traffic class is the 8 bits after the version.
                    dscp: Some(((fixed[0] & 0x0f) << 4 | fixed[1] >> 4) >> 2),
                    ttl: Some(fixed[7]),
                    vlan,
                    payload: &rest[8..udp_len],
                });
            }
            // Hop-by-hop options, routing, destination options: the
            // next header, then the length in 8-octet units less one.
            0 | 43 | 60 => {
                let len = (usize::from(*rest.get(1).ok_or(Skipped::Truncated)?) + 1) * 8;
                next = rest[0];
                rest = rest.get(len..).ok_or(Skipped::Truncated)?;
            }
            44 => return Err(Skipped::Fragment),
            _ => return Err(Skipped::NotUdp),
        }
    }
    Err(Skipped::NotUdp)
}

/// Builds frames, for tests and for programs that write a capture of
/// their own: an Ethernet frame (with an optional VLAN tag) holding one
/// UDP datagram over IPv4, or over IPv6 when the destination is an IPv6
/// address. The IPv4 header checksum is filled in; the UDP checksum is
/// left 0 (not computed), which IPv4 allows and IPv6 does not: a capture
/// reader does not check it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FrameBuilder {
    /// The IP source address (of the destination's family; one of the
    /// other family is written as the unspecified address).
    pub source: IpAddr,
    /// The IP destination address.
    pub destination: IpAddr,
    /// The UDP source port.
    pub source_port: u16,
    /// The UDP destination port.
    pub destination_port: u16,
    /// The DSCP (6 bits).
    pub dscp: u8,
    /// The IP time to live (IPv6: the hop limit).
    pub ttl: u8,
    /// The 802.1Q VLAN id to tag the frame with, if any.
    pub vlan: Option<u16>,
}

impl FrameBuilder {
    /// The Ethernet frame carrying `payload`.
    pub fn ethernet(&self, payload: &[u8]) -> Vec<u8> {
        let mut out = Vec::with_capacity(66 + payload.len());
        let (destination, source) = match (self.destination, self.source) {
            (IpAddr::V6(d), s) => {
                let s = match s {
                    IpAddr::V6(s) => s,
                    IpAddr::V4(_) => Ipv6Addr::UNSPECIFIED,
                };
                return self.ethernet_v6(out, s, d, payload);
            }
            (IpAddr::V4(d), IpAddr::V4(s)) => (d, s),
            (IpAddr::V4(d), IpAddr::V6(_)) => (d, Ipv4Addr::UNSPECIFIED),
        };
        let d = destination.octets();
        if destination.is_multicast() {
            out.extend_from_slice(&[0x01, 0x00, 0x5e, d[1] & 0x7f, d[2], d[3]]);
        } else {
            out.extend_from_slice(&[0x02, 0, 0, 0, 0, 0x02]);
        }
        self.ethernet_head(&mut out, ETHERTYPE_IPV4);
        let ip_at = out.len();
        let total = (28 + payload.len()) as u16;
        out.extend_from_slice(&[0x45, self.dscp << 2]);
        out.extend_from_slice(&total.to_be_bytes());
        out.extend_from_slice(&[0, 0, 0x40, 0, self.ttl, 17, 0, 0]);
        out.extend_from_slice(&source.octets());
        out.extend_from_slice(&d);
        let mut sum = 0u32;
        for pair in out[ip_at..].chunks(2) {
            sum += u32::from(u16::from_be_bytes([pair[0], pair[1]]));
        }
        while sum >> 16 != 0 {
            sum = (sum & 0xffff) + (sum >> 16);
        }
        out[ip_at + 10..ip_at + 12].copy_from_slice(&(!(sum as u16)).to_be_bytes());
        self.udp(&mut out, payload);
        out
    }

    /// The source address, any VLAN tag and the EtherType, after the
    /// destination address.
    fn ethernet_head(&self, out: &mut Vec<u8>, ethertype: u16) {
        out.extend_from_slice(&[0x02, 0, 0, 0, 0, 0x01]);
        if let Some(id) = self.vlan {
            out.extend_from_slice(&ETHERTYPE_VLAN.to_be_bytes());
            out.extend_from_slice(&(id & 0x0fff).to_be_bytes());
        }
        out.extend_from_slice(&ethertype.to_be_bytes());
    }

    fn udp(&self, out: &mut Vec<u8>, payload: &[u8]) {
        out.extend_from_slice(&self.source_port.to_be_bytes());
        out.extend_from_slice(&self.destination_port.to_be_bytes());
        out.extend_from_slice(&((8 + payload.len()) as u16).to_be_bytes());
        out.extend_from_slice(&[0, 0]);
        out.extend_from_slice(payload);
    }

    fn ethernet_v6(
        &self,
        mut out: Vec<u8>,
        source: Ipv6Addr,
        destination: Ipv6Addr,
        payload: &[u8],
    ) -> Vec<u8> {
        let d = destination.octets();
        if destination.is_multicast() {
            out.extend_from_slice(&[0x33, 0x33, d[12], d[13], d[14], d[15]]);
        } else {
            out.extend_from_slice(&[0x02, 0, 0, 0, 0, 0x02]);
        }
        self.ethernet_head(&mut out, ETHERTYPE_IPV6);
        let class = self.dscp << 2;
        out.extend_from_slice(&[0x60 | class >> 4, class << 4, 0, 0]);
        out.extend_from_slice(&((8 + payload.len()) as u16).to_be_bytes());
        out.extend_from_slice(&[17, self.ttl]);
        out.extend_from_slice(&source.octets());
        out.extend_from_slice(&d);
        self.udp(&mut out, payload);
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn builder() -> FrameBuilder {
        FrameBuilder {
            source: Ipv4Addr::new(192, 0, 2, 10).into(),
            destination: Ipv4Addr::new(239, 69, 1, 2).into(),
            source_port: 5004,
            destination_port: 5004,
            dscp: 34,
            ttl: 32,
            vlan: None,
        }
    }

    #[test]
    fn an_ethernet_frame_gives_its_datagram() {
        let frame = builder().ethernet(b"hello");
        let d = decode(LinkType::Ethernet, 7, &frame).unwrap();
        assert_eq!(d.time_ns, 7);
        assert_eq!(d.source, IpAddr::from(Ipv4Addr::new(192, 0, 2, 10)));
        assert_eq!(d.destination, IpAddr::from(Ipv4Addr::new(239, 69, 1, 2)));
        assert_eq!((d.source_port, d.destination_port), (5004, 5004));
        assert_eq!((d.dscp, d.ttl, d.vlan), (Some(34), Some(32), None));
        assert_eq!(d.payload, b"hello");
    }

    #[test]
    fn a_vlan_tag_is_read_and_stepped_over() {
        let frame = FrameBuilder {
            vlan: Some(42),
            ..builder()
        }
        .ethernet(b"x");
        let d = decode(LinkType::Ethernet, 0, &frame).unwrap();
        assert_eq!(d.vlan, Some(42));
        assert_eq!(d.payload, b"x");
    }

    #[test]
    fn cooked_raw_and_loopback_captures_are_read() {
        let frame = builder().ethernet(b"abc");
        let ip = &frame[14..];
        let mut sll = vec![0u8; 14];
        sll.extend_from_slice(&[0x08, 0x00]);
        sll.extend_from_slice(ip);
        assert_eq!(decode(LinkType::LinuxSll, 0, &sll).unwrap().payload, b"abc");
        let mut sll2 = vec![0x08, 0x00];
        sll2.extend_from_slice(&[0u8; 18]);
        sll2.extend_from_slice(ip);
        assert_eq!(
            decode(LinkType::LinuxSll2, 0, &sll2).unwrap().payload,
            b"abc"
        );
        assert_eq!(decode(LinkType::RawIp, 0, ip).unwrap().payload, b"abc");
        let mut null = vec![2, 0, 0, 0];
        null.extend_from_slice(ip);
        assert_eq!(decode(LinkType::Null, 0, &null).unwrap().payload, b"abc");
    }

    #[test]
    fn what_is_not_a_whole_udp_datagram_over_ipv4_is_named() {
        let frame = builder().ethernet(b"abcdef");
        let mut arp = frame.clone();
        arp[12..14].copy_from_slice(&[0x08, 0x06]);
        assert_eq!(decode(LinkType::Ethernet, 0, &arp), Err(Skipped::NotIp));
        let mut tcp = frame.clone();
        tcp[14 + 9] = 6;
        assert_eq!(decode(LinkType::Ethernet, 0, &tcp), Err(Skipped::NotUdp));
        let mut fragment = frame.clone();
        fragment[14 + 6] = 0x20;
        assert_eq!(
            decode(LinkType::Ethernet, 0, &fragment),
            Err(Skipped::Fragment)
        );
        for cut in 0..frame.len() {
            assert!(
                decode(LinkType::Ethernet, 0, &frame[..cut]).is_err(),
                "cut at {cut}"
            );
        }
    }

    fn builder_v6() -> FrameBuilder {
        FrameBuilder {
            source: "2001:db8::10".parse().unwrap(),
            destination: "ff3e::4501:2".parse().unwrap(),
            ..builder()
        }
    }

    #[test]
    fn an_ipv6_frame_gives_its_datagram() {
        let frame = FrameBuilder {
            vlan: Some(7),
            ..builder_v6()
        }
        .ethernet(b"hello");
        let d = decode(LinkType::Ethernet, 9, &frame).unwrap();
        assert_eq!(d.source, "2001:db8::10".parse::<IpAddr>().unwrap());
        assert_eq!(d.destination, "ff3e::4501:2".parse::<IpAddr>().unwrap());
        assert_eq!((d.source_port, d.destination_port), (5004, 5004));
        assert_eq!((d.dscp, d.ttl, d.vlan), (Some(34), Some(32), Some(7)));
        assert_eq!(d.payload, b"hello");
        let ip = &frame[18..];
        assert_eq!(decode(LinkType::RawIp, 0, ip).unwrap().payload, b"hello");
        assert_eq!(decode(LinkType::Ipv6, 0, ip).unwrap().payload, b"hello");
        assert_eq!(decode(LinkType::Ipv4, 0, ip), Err(Skipped::NotIp));
        for family in [[30, 0, 0, 0], [0, 0, 0, 28], [24, 0, 0, 0]] {
            let mut null = family.to_vec();
            null.extend_from_slice(ip);
            assert_eq!(decode(LinkType::Null, 0, &null).unwrap().payload, b"hello");
        }
        for cut in 0..frame.len() {
            assert!(
                decode(LinkType::Ethernet, 0, &frame[..cut]).is_err(),
                "cut at {cut}"
            );
        }
    }

    #[test]
    fn ipv6_extension_headers_are_stepped_over_and_fragments_named() {
        let frame = builder_v6().ethernet(b"abc");
        let (head, udp) = frame.split_at(14 + 40);
        // A hop-by-hop options header (8 octets) and a destination
        // options header (16 octets) before the UDP header.
        let mut with = head.to_vec();
        with[14 + 6] = 0;
        let length = (udp.len() + 24) as u16;
        with[14 + 4..14 + 6].copy_from_slice(&length.to_be_bytes());
        with.extend_from_slice(&[60, 0, 1, 4, 0, 0, 0, 0]);
        with.extend_from_slice(&[17, 1, 1, 12, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0]);
        with.extend_from_slice(udp);
        assert_eq!(
            decode(LinkType::Ethernet, 0, &with).unwrap().payload,
            b"abc"
        );
        let mut fragment = frame.clone();
        fragment[14 + 6] = 44;
        assert_eq!(
            decode(LinkType::Ethernet, 0, &fragment),
            Err(Skipped::Fragment)
        );
        let mut tcp = frame.clone();
        tcp[14 + 6] = 6;
        assert_eq!(decode(LinkType::Ethernet, 0, &tcp), Err(Skipped::NotUdp));
        // Extension headers without end are given up on.
        let mut endless = head.to_vec();
        endless[14 + 6] = 0;
        endless[14 + 4..14 + 6].copy_from_slice(&800u16.to_be_bytes());
        for _ in 0..100 {
            endless.extend_from_slice(&[0, 0, 1, 4, 0, 0, 0, 0]);
        }
        assert_eq!(
            decode(LinkType::Ethernet, 0, &endless),
            Err(Skipped::NotUdp)
        );
    }
}
