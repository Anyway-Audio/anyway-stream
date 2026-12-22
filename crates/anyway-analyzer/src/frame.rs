// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! From a captured frame to the UDP datagram in it: the link layer
//! (Ethernet with up to two VLAN tags, Linux "cooked" captures of the
//! `any` interface, raw IP, and the loopback header), IPv4, UDP.

use std::net::Ipv4Addr;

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
            276 => LinkType::LinuxSll2,
            _ => return None,
        })
    }
}

/// One UDP datagram over IPv4 and when it was seen.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Datagram<'a> {
    /// When it was seen, in nanoseconds on the clock that stamped it (a
    /// capture file's: since 1970).
    pub time_ns: i64,
    /// The IP source address.
    pub source: Ipv4Addr,
    /// The IP destination address.
    pub destination: Ipv4Addr,
    /// The UDP source port.
    pub source_port: u16,
    /// The UDP destination port.
    pub destination_port: u16,
    /// The DSCP of the IP header (the upper 6 bits of its second byte),
    /// if known: a socket gives it only when asked to.
    pub dscp: Option<u8>,
    /// The IP time to live as it was when seen, if known.
    pub ttl: Option<u8>,
    /// The VLAN id of the outermost 802.1Q tag, if the frame carried one
    /// and the capture kept it.
    pub vlan: Option<u16>,
    /// The UDP payload.
    pub payload: &'a [u8],
}

/// Why a frame gave no datagram.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Skipped {
    /// Not IPv4 (ARP, IPv6, LLDP, PTP over Ethernet and the rest).
    NotIpv4,
    /// IPv4, but not UDP (IGMP, TCP, ICMP).
    NotUdp,
    /// A fragment of an IP packet: not put back together here.
    Fragment,
    /// Cut short by the capture's snap length, or malformed.
    Truncated,
}

const ETHERTYPE_IPV4: u16 = 0x0800;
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
            if ethertype != ETHERTYPE_IPV4 {
                return Err(Skipped::NotIpv4);
            }
            &frame[at + 2..]
        }
        LinkType::LinuxSll => {
            if be16(frame, 14).ok_or(Skipped::Truncated)? != ETHERTYPE_IPV4 {
                return Err(Skipped::NotIpv4);
            }
            &frame[16..]
        }
        LinkType::LinuxSll2 => {
            if be16(frame, 0).ok_or(Skipped::Truncated)? != ETHERTYPE_IPV4 {
                return Err(Skipped::NotIpv4);
            }
            frame.get(20..).ok_or(Skipped::Truncated)?
        }
        LinkType::Null => {
            // The address family, in the capturing host's byte order: 2
            // (AF_INET) either way round.
            let family = frame.get(..4).ok_or(Skipped::Truncated)?;
            if family != [2, 0, 0, 0] && family != [0, 0, 0, 2] {
                return Err(Skipped::NotIpv4);
            }
            &frame[4..]
        }
        LinkType::RawIp | LinkType::Ipv4 => frame,
    };
    let first = *ip.first().ok_or(Skipped::Truncated)?;
    if first >> 4 != 4 {
        return Err(Skipped::NotIpv4);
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
        source: Ipv4Addr::new(ip[12], ip[13], ip[14], ip[15]),
        destination: Ipv4Addr::new(ip[16], ip[17], ip[18], ip[19]),
        source_port: u16::from_be_bytes([udp[0], udp[1]]),
        destination_port: u16::from_be_bytes([udp[2], udp[3]]),
        dscp: Some(ip[1] >> 2),
        ttl: Some(ip[8]),
        vlan,
        payload: &udp[8..udp_len],
    })
}

/// Builds frames, for tests and for programs that write a capture of
/// their own: an Ethernet frame (with an optional VLAN tag) holding one
/// UDP datagram over IPv4. The IP header checksum is filled in; the UDP
/// checksum is left 0 (not computed), which IPv4 allows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FrameBuilder {
    /// The IP source address.
    pub source: Ipv4Addr,
    /// The IP destination address.
    pub destination: Ipv4Addr,
    /// The UDP source port.
    pub source_port: u16,
    /// The UDP destination port.
    pub destination_port: u16,
    /// The DSCP (6 bits).
    pub dscp: u8,
    /// The IP time to live.
    pub ttl: u8,
    /// The 802.1Q VLAN id to tag the frame with, if any.
    pub vlan: Option<u16>,
}

impl FrameBuilder {
    /// The Ethernet frame carrying `payload`.
    pub fn ethernet(&self, payload: &[u8]) -> Vec<u8> {
        let mut out = Vec::with_capacity(46 + payload.len());
        let d = self.destination.octets();
        if self.destination.is_multicast() {
            out.extend_from_slice(&[0x01, 0x00, 0x5e, d[1] & 0x7f, d[2], d[3]]);
        } else {
            out.extend_from_slice(&[0x02, 0, 0, 0, 0, 0x02]);
        }
        out.extend_from_slice(&[0x02, 0, 0, 0, 0, 0x01]);
        if let Some(id) = self.vlan {
            out.extend_from_slice(&ETHERTYPE_VLAN.to_be_bytes());
            out.extend_from_slice(&(id & 0x0fff).to_be_bytes());
        }
        out.extend_from_slice(&ETHERTYPE_IPV4.to_be_bytes());
        let ip_at = out.len();
        let total = (28 + payload.len()) as u16;
        out.extend_from_slice(&[0x45, self.dscp << 2]);
        out.extend_from_slice(&total.to_be_bytes());
        out.extend_from_slice(&[0, 0, 0x40, 0, self.ttl, 17, 0, 0]);
        out.extend_from_slice(&self.source.octets());
        out.extend_from_slice(&d);
        let mut sum = 0u32;
        for pair in out[ip_at..].chunks(2) {
            sum += u32::from(u16::from_be_bytes([pair[0], pair[1]]));
        }
        while sum >> 16 != 0 {
            sum = (sum & 0xffff) + (sum >> 16);
        }
        out[ip_at + 10..ip_at + 12].copy_from_slice(&(!(sum as u16)).to_be_bytes());
        out.extend_from_slice(&self.source_port.to_be_bytes());
        out.extend_from_slice(&self.destination_port.to_be_bytes());
        out.extend_from_slice(&((8 + payload.len()) as u16).to_be_bytes());
        out.extend_from_slice(&[0, 0]);
        out.extend_from_slice(payload);
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn builder() -> FrameBuilder {
        FrameBuilder {
            source: Ipv4Addr::new(192, 0, 2, 10),
            destination: Ipv4Addr::new(239, 69, 1, 2),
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
        assert_eq!(d.source, Ipv4Addr::new(192, 0, 2, 10));
        assert_eq!(d.destination, Ipv4Addr::new(239, 69, 1, 2));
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
        assert_eq!(decode(LinkType::Ethernet, 0, &arp), Err(Skipped::NotIpv4));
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
}
