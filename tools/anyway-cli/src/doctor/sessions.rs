// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! The sessions announced (SAP) or listed (RAVENNA), and the problems in
//! their descriptions that stop a receiver: two senders on one address,
//! one name from two senders, no reference clock, a clock other than the
//! network's; and, as notes, settings outside what every AES67 device
//! must take.

use std::collections::BTreeMap;
use std::net::{IpAddr, Ipv4Addr};

use anyway_stream::proto::ptp::ClockIdentity;
use anyway_stream::proto::sdp::{RefClock, StreamInfo};
use anyway_stream::proto::text::shown;

use super::report::{Check, Status};

/// One stream seen, with where from.
#[derive(Clone, Debug)]
pub(crate) struct Seen {
    pub(crate) stream: StreamInfo,
    pub(crate) from: IpAddr,
    /// `sap` or `ravenna`.
    pub(crate) via: &'static str,
    /// Which announcement: tells two senders of one session apart.
    pub(crate) key: String,
}

/// What one stream's description says that a receiver should know.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Findings {
    /// What stops or confuses a receiver: graded WARN.
    pub(crate) problems: Vec<String>,
    /// Valid settings that only some AES67 devices take: said, not graded.
    pub(crate) notes: Vec<String>,
}

/// The findings for one stream's description, alone.
pub(crate) fn stream_findings(
    stream: &StreamInfo,
    leaders: &BTreeMap<u8, ClockIdentity>,
) -> Findings {
    let mut out = Findings::default();
    match &stream.ref_clock {
        RefClock::Unknown => out.problems.push(
            "its description names no reference clock (no a=ts-refclk line); AES67 asks for one"
                .to_string(),
        ),
        RefClock::Ptp {
            grandmaster,
            domain,
        } => match leaders.get(domain) {
            Some(leader) if leader != grandmaster => out.problems.push(format!(
                "it is timed by grandmaster {grandmaster} on domain {domain}, but {leader} leads \
                 there now: its sender has not followed the new master, or there are two"
            )),
            None if !leaders.is_empty() => out.problems.push(format!(
                "it is timed by a clock on domain {domain}, where no master was heard"
            )),
            _ => {}
        },
        _ => {}
    }
    if !stream.encoding.is_aes67() {
        out.problems.push(format!(
            "its encoding {} is not AES67: other makers' receivers refuse it",
            stream.encoding.name()
        ));
    }
    if stream.sample_rate != 48_000 {
        out.notes.push(format!(
            "it runs at {} Hz: every AES67 device takes 48000 Hz, other rates only some",
            stream.sample_rate
        ));
    }
    let us = stream.packet_time_us();
    if us != 1000 {
        out.notes.push(format!(
            "its packets are {}.{:03} ms: every AES67 device takes 1 ms, other packet times only some",
            us / 1000,
            us % 1000
        ));
    } else if stream.channels > 8 {
        out.notes.push(format!(
            "it has {} channels in 1 ms packets: AES67 devices need take only 8",
            stream.channels
        ));
    }
    out
}

/// Groups the streams by sender: two are one sender's when they came from
/// one address or their descriptions name one origin (`o=`) address. One
/// device announcing a stream over SAP and listing it for RAVENNA, or
/// announcing it again under a new session id after a restart, is then
/// one sender, not two. Returns a sender number per stream.
pub(crate) fn senders(seen: &[Seen]) -> Vec<usize> {
    let mut group: Vec<usize> = (0..seen.len()).collect();
    fn root(group: &mut [usize], mut i: usize) -> usize {
        while group[i] != i {
            group[i] = group[group[i]];
            i = group[i];
        }
        i
    }
    for a in 0..seen.len() {
        for b in a + 1..seen.len() {
            let origin = |s: &Seen| {
                let o = s.stream.origin;
                (!o.is_unspecified()).then_some(IpAddr::V4(o))
            };
            let same = seen[a].from == seen[b].from
                || origin(&seen[a]).is_some_and(|o| Some(o) == origin(&seen[b]))
                || origin(&seen[a]) == Some(seen[b].from)
                || origin(&seen[b]) == Some(seen[a].from);
            if same {
                let (ra, rb) = (root(&mut group, a), root(&mut group, b));
                group[rb] = ra;
            }
        }
    }
    (0..seen.len()).map(|i| root(&mut group, i)).collect()
}

/// The `sessions` check.
pub(crate) fn check(
    seen: &[Seen],
    left_out: &[String],
    leaders: &BTreeMap<u8, ClockIdentity>,
    seconds: u64,
    ravenna_unavailable: Option<&str>,
) -> Check {
    let mut lines: Vec<String> = Vec::new();
    let mut status = Status::Ok;
    let mut fix: Option<String> = None;
    for s in seen {
        lines.push(format!("{} {}  from {}", s.via, s.stream, s.from));
        let findings = stream_findings(&s.stream, leaders);
        for problem in findings.problems {
            lines.push(format!("  {problem}"));
            status = status.max(Status::Warn);
        }
        for note in findings.notes {
            lines.push(format!("  note: {note}"));
        }
    }
    let sender = senders(seen);
    // Streams of different senders on one multicast address and port.
    let mut by_destination: BTreeMap<(Ipv4Addr, u16), Vec<usize>> = BTreeMap::new();
    for (i, s) in seen.iter().enumerate() {
        by_destination
            .entry((s.stream.destination, s.stream.port))
            .or_default()
            .push(i);
    }
    for ((address, port), all) in &by_destination {
        let mut who: Vec<usize> = all.iter().map(|i| sender[*i]).collect();
        who.sort_unstable();
        who.dedup();
        if who.len() > 1 && address.is_multicast() {
            let mut names: Vec<String> = all
                .iter()
                .map(|i| {
                    format!(
                        "\"{}\" from {}",
                        shown(&seen[*i].stream.name),
                        seen[*i].from
                    )
                })
                .collect();
            names.dedup();
            lines.push(format!(
                "{} senders send to {address}:{port}: {}",
                who.len(),
                names.join(", ")
            ));
            status = Status::Fail;
            fix = Some(
                "give each stream its own multicast address: receivers of one get the packets of both"
                    .into(),
            );
        }
    }
    // One name from two senders.
    let mut by_name: BTreeMap<&str, Vec<usize>> = BTreeMap::new();
    for (i, s) in seen.iter().enumerate() {
        by_name.entry(s.stream.name.as_str()).or_default().push(i);
    }
    for (name, all) in by_name {
        let mut who: Vec<usize> = all.iter().map(|i| sender[*i]).collect();
        who.sort_unstable();
        who.dedup();
        if who.len() > 1 {
            let mut from: Vec<IpAddr> = all.iter().map(|i| seen[*i].from).collect();
            from.sort();
            from.dedup();
            let all: Vec<String> = from.iter().map(|a| a.to_string()).collect();
            lines.push(format!(
                "\"{}\" is announced by {}: receive it as NAME@ADDRESS",
                shown(name),
                all.join(" and ")
            ));
            status = status.max(Status::Warn);
        }
    }
    for l in left_out {
        lines.push(format!("left out: {l}"));
        status = status.max(Status::Warn);
    }
    if let Some(why) = ravenna_unavailable {
        lines.push(format!("RAVENNA sessions were not looked for: {why}"));
    }
    let count = seen.len();
    if count == 0 && left_out.is_empty() {
        let long = seconds >= 35;
        return Check::new(
            "sessions",
            if long { Status::Ok } else { Status::Skip },
            format!("no session announced or listed in {seconds} s"),
        )
        .details(lines)
        .detail(if long {
            "nothing announces streams here; if a device should, see TROUBLESHOOTING.md, \
             \"Nothing is found\""
                .to_string()
        } else {
            "devices repeat SAP announcements about every 30 s: run with --long to hear them"
                .to_string()
        });
    }
    let summary = match status {
        Status::Ok => format!("{count} stream(s) heard, their descriptions in order"),
        _ => format!("{count} stream(s) heard; some have problems"),
    };
    let mut check = Check::new("sessions", status, summary).details(lines);
    if fix.is_none() && status == Status::Warn {
        fix = Some(
            "see the lines above for each stream; the sender's settings are where to change them"
                .into(),
        );
    }
    check.fix = fix;
    check
}

#[cfg(test)]
mod tests {
    use super::*;
    use anyway_stream::proto::sdp::Sdp;

    fn stream(name: &str, group: &str, refclk: &str, rtpmap: &str, ptime: &str) -> StreamInfo {
        stream_from(1, name, group, refclk, rtpmap, ptime)
    }

    fn stream_from(
        origin: u8,
        name: &str,
        group: &str,
        refclk: &str,
        rtpmap: &str,
        ptime: &str,
    ) -> StreamInfo {
        let text = format!(
            "v=0\r\no=- 1 1 IN IP4 192.0.2.{origin}\r\ns={name}\r\nc=IN IP4 {group}/32\r\nt=0 0\r\n\
             m=audio 5004 RTP/AVP 97\r\na=rtpmap:97 {rtpmap}\r\na=ptime:{ptime}\r\n{refclk}\
             a=mediaclk:direct=0\r\n"
        );
        Sdp::parse(&text).unwrap().streams().remove(0)
    }

    fn gm(last: u8) -> ClockIdentity {
        ClockIdentity([0, 0x1d, 0xc1, 0xff, 0xfe, 0, 0, last])
    }

    fn refclk(last: u8, domain: u8) -> String {
        format!("a=ts-refclk:ptp=IEEE1588-2008:{}:{domain}\r\n", gm(last))
    }

    fn seen(s: StreamInfo, from: u8, key: &str) -> Seen {
        Seen {
            stream: s,
            from: IpAddr::V4(Ipv4Addr::new(192, 0, 2, from)),
            via: "sap",
            key: key.into(),
        }
    }

    #[test]
    fn a_plain_aes67_stream_on_the_leaders_clock_has_no_problem() {
        let leaders = BTreeMap::from([(0, gm(1))]);
        let s = stream("Mixer", "239.69.1.1", &refclk(1, 0), "L24/48000/2", "1");
        assert_eq!(stream_findings(&s, &leaders), Findings::default());
        let check = check(&[seen(s, 1, "a")], &[], &leaders, 5, None);
        assert_eq!(check.status, Status::Ok, "{check:?}");
    }

    #[test]
    fn a_stream_on_another_clock_or_none_is_named() {
        let leaders = BTreeMap::from([(0, gm(1))]);
        let other = stream("A", "239.69.1.1", &refclk(2, 0), "L24/48000/2", "1");
        assert!(stream_findings(&other, &leaders).problems[0]
            .contains("but 00-1D-C1-FF-FE-00-00-01 leads"));
        let none = stream("B", "239.69.1.2", "", "L24/48000/2", "1");
        assert!(stream_findings(&none, &leaders).problems[0].contains("no reference clock"));
        let elsewhere = stream("C", "239.69.1.3", &refclk(1, 5), "L24/48000/2", "1");
        assert!(stream_findings(&elsewhere, &leaders).problems[0].contains("domain 5"));
    }

    #[test]
    fn settings_outside_aes67s_must_are_named() {
        let leaders = BTreeMap::new();
        let s = stream("A", "239.69.1.1", &refclk(1, 0), "L24/96000/2", "0.25");
        let found = stream_findings(&s, &leaders);
        assert!(found.problems.is_empty(), "{found:?}");
        assert_eq!(found.notes.len(), 2, "{found:?}");
        assert!(found.notes[0].contains("96000 Hz"));
        assert!(found.notes[1].contains("0.250 ms"));
        // Notes are said, not graded.
        assert_eq!(
            check(&[seen(s, 1, "a")], &[], &leaders, 5, None).status,
            Status::Ok
        );
        let wide = stream("W", "239.69.1.1", &refclk(1, 0), "L24/48000/16", "1");
        assert!(stream_findings(&wide, &leaders)
            .notes
            .iter()
            .any(|p| p.contains("16 channels")));
    }

    #[test]
    fn two_streams_on_one_group_fail_and_one_name_twice_warns() {
        let leaders = BTreeMap::new();
        let a = stream_from(1, "Same", "239.69.1.1", &refclk(1, 0), "L24/48000/2", "1");
        let b = stream_from(2, "Same", "239.69.1.1", &refclk(1, 0), "L24/48000/2", "1");
        let check = check(&[seen(a, 1, "a"), seen(b, 2, "b")], &[], &leaders, 5, None);
        assert_eq!(check.status, Status::Fail);
        assert!(check
            .details
            .iter()
            .any(|l| l.contains("2 senders send to 239.69.1.1:5004")));
        assert!(check.details.iter().any(|l| l.contains("NAME@ADDRESS")));
    }

    #[test]
    fn one_device_by_sap_and_ravenna_or_restarted_is_one_sender() {
        let leaders = BTreeMap::new();
        let sap = stream_from(1, "Mixer", "239.69.1.1", &refclk(1, 0), "L24/48000/2", "1");
        let ravenna = Seen {
            via: "ravenna",
            ..seen(sap.clone(), 1, "ravenna 192.0.2.1 Mixer")
        };
        let restarted = seen(sap.clone(), 1, "sap 192.0.2.1 99");
        let found = [seen(sap, 1, "sap 192.0.2.1 1"), ravenna, restarted];
        assert_eq!(senders(&found), vec![0, 0, 0]);
        let check = check(&found, &[], &leaders, 5, None);
        assert_eq!(check.status, Status::Ok, "{check:?}");
        // Announced for it by another host (a SAP proxy): its o= names it.
        let mut proxied = found[0].clone();
        proxied.from = IpAddr::V4(Ipv4Addr::new(192, 0, 2, 50));
        assert_eq!(senders(&[found[0].clone(), proxied]), vec![0, 0]);
    }

    #[test]
    fn nothing_heard_is_skipped_on_a_short_run_and_said_on_a_long_one() {
        let leaders = BTreeMap::new();
        assert_eq!(check(&[], &[], &leaders, 5, None).status, Status::Skip);
        assert_eq!(check(&[], &[], &leaders, 130, None).status, Status::Ok);
        let left = vec!["\"X\" encoding L32".to_string()];
        assert_eq!(check(&[], &left, &leaders, 5, None).status, Status::Warn);
    }
}
