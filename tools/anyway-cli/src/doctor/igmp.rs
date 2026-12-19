// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! Whether an IGMP querier is heard: a switch that snoops IGMP sends a
//! group only to the ports that asked for it, and learns that from the
//! answers to a querier's questions. With snooping and no querier,
//! memberships lapse and streams stop.
//!
//! Hearing IGMP takes a raw socket, which needs root (or CAP_NET_RAW on
//! Linux). Nothing is sent.

// Heard on Linux and macOS only; elsewhere the check says it is not built.
#![cfg_attr(not(any(target_os = "linux", target_os = "macos")), allow(dead_code))]

use std::net::Ipv4Addr;

use super::report::{Check, Status};

/// IGMP's IP protocol number.
pub(crate) const PROTOCOL: i32 = 2;
/// A Membership Query's type (RFC 2236 2.1, RFC 3376 4).
const MEMBERSHIP_QUERY: u8 = 0x11;
/// How often a querier asks by default (RFC 3376 8.2, Query Interval).
pub(crate) const QUERY_INTERVAL_S: u64 = 125;

/// One query heard.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Query {
    pub(crate) querier: Ipv4Addr,
    /// 1, 2 or 3, by the rules of RFC 3376 7.1.
    pub(crate) version: u8,
    /// 0.0.0.0 for a general query.
    pub(crate) group: Ipv4Addr,
}

/// Reads a Membership Query out of an IPv4 datagram as a raw socket
/// gives it (IP header first). `None` for anything else.
pub(crate) fn query(packet: &[u8]) -> Option<Query> {
    if packet.len() < 20 || packet[0] >> 4 != 4 {
        return None;
    }
    let header = usize::from(packet[0] & 0x0f) * 4;
    if header < 20 || packet[9] != PROTOCOL as u8 || packet.len() < header + 8 {
        return None;
    }
    let igmp = &packet[header..];
    if igmp[0] != MEMBERSHIP_QUERY {
        return None;
    }
    let querier = Ipv4Addr::new(packet[12], packet[13], packet[14], packet[15]);
    let group = Ipv4Addr::new(igmp[4], igmp[5], igmp[6], igmp[7]);
    // RFC 3376 7.1: 8 octets with Max Resp Code 0 is IGMPv1, 8 octets
    // otherwise IGMPv2, 12 or more IGMPv3.
    let version = if igmp.len() >= 12 {
        3
    } else if igmp[1] == 0 {
        1
    } else {
        2
    };
    Some(Query {
        querier,
        version,
        group,
    })
}

/// What the listen came to.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Listened {
    /// The queries heard (possibly none).
    Heard(Vec<Query>),
    /// The raw socket was refused: no permission.
    NoPermission,
    /// Not built for this system.
    #[cfg_attr(any(target_os = "linux", target_os = "macos"), allow(dead_code))]
    NotHere,
    /// Another failure.
    Failed(String),
}

/// The `igmp` check.
pub(crate) fn check(listened: &Listened, seconds: u64) -> Check {
    match listened {
        Listened::NoPermission => Check::new(
            "igmp",
            Status::Skip,
            "not checked: listening for IGMP queries needs root (or CAP_NET_RAW on Linux)",
        )
        .fix("run `sudo anyway doctor --long` once to check for an IGMP querier"),
        Listened::NotHere => Check::new(
            "igmp",
            Status::Skip,
            "not checked on this system: listening for IGMP queries is built for Linux and macOS",
        ),
        Listened::Failed(error) => Check::new(
            "igmp",
            Status::Skip,
            format!("not checked: could not listen for IGMP ({error})"),
        ),
        Listened::Heard(queries) if queries.is_empty() => {
            let short = seconds < QUERY_INTERVAL_S;
            Check::new(
                "igmp",
                Status::Warn,
                format!("no IGMP query heard in {seconds} s"),
            )
            .detail(if short {
                format!(
                    "a querier asks every {QUERY_INTERVAL_S} s by default, so a run this short \
                     often misses it: run with --long to listen {} s",
                    super::LONG_SECONDS
                )
            } else {
                "a switch that snoops IGMP with no querier on the network lets memberships \
                 lapse, and streams stop after a few minutes"
                    .to_string()
            })
            .fix(
                "if streams stop after a minute or more, turn on the IGMP querier on one switch \
                 (or on the router), or turn IGMP snooping off",
            )
        }
        Listened::Heard(queries) => {
            let mut queriers: Vec<(Ipv4Addr, u8)> =
                queries.iter().map(|q| (q.querier, q.version)).collect();
            queriers.sort();
            queriers.dedup();
            let words: Vec<String> = queriers
                .iter()
                .map(|(a, v)| format!("{a} (IGMPv{v})"))
                .collect();
            let general = queries.iter().filter(|q| q.group.is_unspecified()).count();
            let mut check = Check::new(
                "igmp",
                Status::Ok,
                format!("IGMP querier heard: {}", words.join(", ")),
            )
            .detail(format!(
                "{} quer(ies) heard, {general} general",
                queries.len()
            ));
            let addresses: std::collections::BTreeSet<Ipv4Addr> =
                queriers.iter().map(|(a, _)| *a).collect();
            if addresses.len() > 1 {
                check = check.detail(
                    "more than one querier is heard: queriers elect the lowest address; \
                     this is normal only for the moment of an election",
                );
            }
            check
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn packet(header_words: u8, igmp: &[u8]) -> Vec<u8> {
        let mut p = vec![0u8; usize::from(header_words) * 4];
        p[0] = 0x40 | header_words;
        p[9] = 2;
        p[12..16].copy_from_slice(&[192, 0, 2, 1]);
        p.extend_from_slice(igmp);
        p
    }

    #[test]
    fn queries_of_each_version_are_read() {
        // IGMPv3 general query, with the Router Alert option (6 words).
        let v3 = packet(6, &[0x11, 100, 0, 0, 0, 0, 0, 0, 0, 125, 0, 0]);
        assert_eq!(
            query(&v3),
            Some(Query {
                querier: Ipv4Addr::new(192, 0, 2, 1),
                version: 3,
                group: Ipv4Addr::UNSPECIFIED
            })
        );
        let v2 = packet(5, &[0x11, 100, 0, 0, 239, 69, 1, 2]);
        let q = query(&v2).unwrap();
        assert_eq!((q.version, q.group), (2, Ipv4Addr::new(239, 69, 1, 2)));
        let v1 = packet(5, &[0x11, 0, 0, 0, 0, 0, 0, 0]);
        assert_eq!(query(&v1).unwrap().version, 1);
    }

    #[test]
    fn reports_and_short_or_other_packets_are_not_queries() {
        assert_eq!(query(&packet(5, &[0x16, 0, 0, 0, 239, 69, 1, 2])), None);
        assert_eq!(query(&packet(5, &[0x11, 100, 0])), None);
        let mut udp = packet(5, &[0x11, 100, 0, 0, 0, 0, 0, 0]);
        udp[9] = 17;
        assert_eq!(query(&udp), None);
        assert_eq!(query(&[0x45]), None);
    }

    #[test]
    fn the_check_says_what_was_heard_and_how_long_it_listened() {
        let q = Query {
            querier: Ipv4Addr::new(192, 0, 2, 1),
            version: 3,
            group: Ipv4Addr::UNSPECIFIED,
        };
        let ok = check(&Listened::Heard(vec![q, q]), 5);
        assert_eq!(ok.status, Status::Ok);
        assert_eq!(ok.summary, "IGMP querier heard: 192.0.2.1 (IGMPv3)");
        let short = check(&Listened::Heard(vec![]), 5);
        assert_eq!(short.status, Status::Warn);
        assert!(short.details[0].contains("--long"));
        let long = check(&Listened::Heard(vec![]), 130);
        assert!(!long.details[0].contains("--long"));
        assert_eq!(check(&Listened::NoPermission, 5).status, Status::Skip);
    }
}
