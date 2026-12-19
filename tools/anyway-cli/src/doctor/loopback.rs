// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! The multicast test: join a test group, send a few small packets to it
//! (time to live 1, so no router passes them on; one a second), and hear
//! them come back. Another machine running `anyway doctor` at the same
//! time hears them too, and is heard: that shows multicast crossing the
//! network between the two, and whether a DSCP mark survives the way.

use std::collections::{BTreeMap, BTreeSet};
use std::net::Ipv4Addr;

use super::report::{Check, Status};

/// The test group: in the IPv4 Local Scope, 239.255.0.0/16 (RFC 2365
/// 6.1), away from the 239.69.0.0/16 that AES67 devices commonly use.
pub(crate) const GROUP: Ipv4Addr = Ipv4Addr::new(239, 255, 65, 68);
/// The test port: away from the audio's 5004 and 5005, so that no
/// receiver of a stream takes a test packet for audio.
pub(crate) const PORT: u16 = 50867;
/// The DSCP the test packets are marked with: the audio's (AF41).
pub(crate) const DSCP: u8 = anyway_stream::net::DSCP_MEDIA;

const MAGIC: &str = "anyway-doctor/1";

/// A test packet's payload: who sent it (a number for this run), which
/// one, and the sender's system (whose marking may not be honoured).
pub(crate) fn payload(run: u64, sequence: u32, os: &str) -> Vec<u8> {
    format!("{MAGIC} {run:016x} {sequence} {os}").into_bytes()
}

/// Reads a test packet's payload: (run, sequence, system).
pub(crate) fn read(payload: &[u8]) -> Option<(u64, u32, String)> {
    let text = std::str::from_utf8(payload).ok()?;
    let mut words = text.split(' ');
    if words.next()? != MAGIC {
        return None;
    }
    let run = u64::from_str_radix(words.next()?, 16).ok()?;
    let sequence = words.next()?.parse().ok()?;
    let os = words.next()?.chars().take(16).collect();
    Some((run, sequence, os))
}

/// What the test came to.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Outcome {
    /// Why the group could not be joined, if it could not.
    pub(crate) join_error: Option<String>,
    /// Why sending failed, if it did.
    pub(crate) send_error: Option<String>,
    /// The warning given when marking was refused.
    pub(crate) mark_warning: Option<String>,
    pub(crate) sent: u32,
    pub(crate) heard_back: u32,
    /// The DSCP this machine's own packets came back with.
    pub(crate) own_dscp: BTreeSet<u8>,
    /// Other machines running the test: address → (packets, system, DSCP seen).
    pub(crate) peers: BTreeMap<Ipv4Addr, (u32, String, BTreeSet<u8>)>,
}

impl Outcome {
    /// Takes one datagram heard on the test group.
    pub(crate) fn record(
        &mut self,
        run: u64,
        from: Option<Ipv4Addr>,
        data: &[u8],
        dscp: Option<u8>,
    ) {
        let Some((sender, _, os)) = read(data) else {
            return;
        };
        if sender == run {
            self.heard_back += 1;
            self.own_dscp.extend(dscp);
            return;
        }
        let Some(from) = from else {
            return;
        };
        let peer = self.peers.entry(from).or_insert((0, os, BTreeSet::new()));
        peer.0 += 1;
        peer.2.extend(dscp);
    }
}

/// The `multicast` check.
pub(crate) fn check(outcome: &Outcome, interface: &str) -> Check {
    if let Some(error) = &outcome.join_error {
        return Check::new(
            "multicast",
            Status::Fail,
            format!("could not join the test group {GROUP} on {interface} ({error})"),
        )
        .fix("check that the interface is up and has a multicast route; a VPN may take multicast away");
    }
    if let Some(error) = &outcome.send_error {
        return Check::new(
            "multicast",
            Status::Fail,
            format!("could not send to the test group {GROUP} ({error})"),
        );
    }
    let mut details = Vec::new();
    for (address, (count, os, _)) in &outcome.peers {
        details.push(format!(
            "heard {count} test packet(s) from {address} ({os}) running `anyway doctor`: multicast \
             crosses the network between the two"
        ));
    }
    if outcome.peers.is_empty() {
        details.push(
            "to test through the switch, run `anyway doctor` on a second machine at the same time"
                .to_string(),
        );
    }
    if outcome.heard_back == 0 {
        return Check::new(
            "multicast",
            Status::Fail,
            format!(
                "sent {} packet(s) to the test group {GROUP}:{PORT}, none came back to this machine",
                outcome.sent
            ),
        )
        .details(details)
        .fix(format!(
            "this system or its firewall drops multicast on this interface: let in UDP {PORT} to try again, and the ports of the `firewall` check"
        ));
    }
    if !outcome.own_dscp.is_empty() && !outcome.own_dscp.contains(&DSCP) {
        let seen: Vec<String> = outcome.own_dscp.iter().map(|d| d.to_string()).collect();
        details.push(format!(
            "this machine's own test packets came back marked {} instead of {DSCP}: the system \
             did not apply the mark",
            seen.join(", ")
        ));
    }
    let summary = if outcome.peers.is_empty() {
        format!(
            "this machine's own multicast works: joined the test group {GROUP} and heard {} of \
             {} test packet(s) come back (the switch is not tested by this alone)",
            outcome.heard_back, outcome.sent
        )
    } else {
        format!(
            "multicast works here and across the network: heard {} of {} own test packet(s) \
             and another machine's",
            outcome.heard_back, outcome.sent
        )
    };
    Check::new("multicast", Status::Ok, summary).details(details)
}

/// The `dscp` check from other machines' test packets, when any were
/// heard from a system that marks them: the sender is known to have
/// marked them, so what arrives says whether the way keeps the mark.
pub(crate) fn dscp_from_peers(outcome: &Outcome) -> Option<Check> {
    let marked: Vec<(&Ipv4Addr, &BTreeSet<u8>)> = outcome
        .peers
        .iter()
        .filter(|(_, (_, os, dscp))| os != "windows" && !dscp.is_empty())
        .map(|(address, (_, _, dscp))| (address, dscp))
        .collect();
    if marked.is_empty() {
        return None;
    }
    let kept = marked.iter().all(|(_, d)| d.iter().all(|x| *x == DSCP));
    let lines: Vec<String> = marked
        .iter()
        .map(|(address, dscp)| {
            let seen: Vec<String> = dscp.iter().map(|d| d.to_string()).collect();
            format!(
                "test packets from {address}, sent marked {DSCP}, arrived marked {}",
                seen.join(", ")
            )
        })
        .collect();
    Some(if kept {
        Check::new(
            "dscp",
            Status::Ok,
            format!("DSCP marks survive the way from another machine to here ({DSCP} kept)"),
        )
        .details(lines)
    } else {
        Check::new(
            "dscp",
            Status::Warn,
            "DSCP marks are changed on the way from another machine to here",
        )
        .details(lines)
        .fix("set the switch to trust DSCP (its QoS or AES67 profile): without it PTP and audio queue behind other traffic")
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn payloads_read_back() {
        let p = payload(0xabc, 3, "linux");
        assert_eq!(read(&p), Some((0xabc, 3, "linux".to_string())));
        assert_eq!(read(b"something else"), None);
        assert_eq!(read(b"anyway-doctor/1 zz 1 linux"), None);
    }

    #[test]
    fn own_packets_and_peers_are_told_apart() {
        let mut outcome = Outcome {
            sent: 2,
            ..Outcome::default()
        };
        let peer = Ipv4Addr::new(192, 0, 2, 7);
        outcome.record(
            1,
            Some(Ipv4Addr::new(192, 0, 2, 1)),
            &payload(1, 0, "linux"),
            Some(34),
        );
        outcome.record(1, Some(peer), &payload(2, 0, "macos"), Some(0));
        outcome.record(1, Some(peer), &payload(2, 1, "macos"), Some(0));
        outcome.record(1, Some(peer), b"noise", Some(0));
        assert_eq!(outcome.heard_back, 1);
        assert_eq!(outcome.peers[&peer].0, 2);
        let check = check(&outcome, "eth0");
        assert_eq!(check.status, Status::Ok);
        assert!(check.details[0].contains("192.0.2.7 (macos)"));
        let dscp = dscp_from_peers(&outcome).unwrap();
        assert_eq!(dscp.status, Status::Warn);
    }

    #[test]
    fn windows_peers_do_not_judge_marks() {
        let mut outcome = Outcome::default();
        outcome.record(
            1,
            Some(Ipv4Addr::new(192, 0, 2, 7)),
            &payload(2, 0, "windows"),
            Some(0),
        );
        assert_eq!(dscp_from_peers(&outcome), None);
        outcome.record(
            1,
            Some(Ipv4Addr::new(192, 0, 2, 8)),
            &payload(3, 0, "linux"),
            Some(34),
        );
        assert_eq!(dscp_from_peers(&outcome).unwrap().status, Status::Ok);
    }

    #[test]
    fn nothing_back_or_no_join_fails() {
        let silent = Outcome {
            sent: 5,
            ..Outcome::default()
        };
        assert_eq!(check(&silent, "eth0").status, Status::Fail);
        let refused = Outcome {
            join_error: Some("no such device".into()),
            ..Outcome::default()
        };
        assert!(check(&refused, "eth0").summary.contains("could not join"));
    }
}
