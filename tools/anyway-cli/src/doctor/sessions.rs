// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! The sessions announced (SAP) or listed (RAVENNA), and the problems in
//! their descriptions that stop a receiver: two streams on one address,
//! one name from two senders, no reference clock, a clock other than the
//! network's, and settings outside what every AES67 device must take.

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

/// The problems of one stream's description, alone.
pub(crate) fn stream_problems(
    stream: &StreamInfo,
    leaders: &BTreeMap<u8, ClockIdentity>,
) -> Vec<String> {
    let mut out = Vec::new();
    match &stream.ref_clock {
        RefClock::Unknown => out.push(
            "its description names no reference clock (no a=ts-refclk line); AES67 asks for one"
                .to_string(),
        ),
        RefClock::Ptp {
            grandmaster,
            domain,
        } => match leaders.get(domain) {
            Some(leader) if leader != grandmaster => out.push(format!(
                "it is timed by grandmaster {grandmaster} on domain {domain}, but {leader} leads \
                 there now: its sender has not followed the new master, or there are two"
            )),
            None if !leaders.is_empty() => out.push(format!(
                "it is timed by a clock on domain {domain}, where no master was heard"
            )),
            _ => {}
        },
        _ => {}
    }
    if !stream.encoding.is_aes67() {
        out.push(format!(
            "its encoding {} is not AES67: other makers' receivers refuse it",
            stream.encoding.name()
        ));
    }
    if stream.sample_rate != 48_000 {
        out.push(format!(
            "it runs at {} Hz: every AES67 device takes 48000 Hz, other rates only some",
            stream.sample_rate
        ));
    }
    let us = stream.packet_time_us();
    if us != 1000 {
        out.push(format!(
            "its packets are {}.{:03} ms: every AES67 device takes 1 ms, other packet times only some",
            us / 1000,
            us % 1000
        ));
    } else if stream.channels > 8 {
        out.push(format!(
            "it has {} channels in 1 ms packets: AES67 devices need take only 8",
            stream.channels
        ));
    }
    out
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
        for problem in stream_problems(&s.stream, leaders) {
            lines.push(format!("  {problem}"));
            status = status.max(Status::Warn);
        }
    }
    // Two different announcements sending to one address and port.
    let mut by_destination: BTreeMap<(Ipv4Addr, u16), Vec<&Seen>> = BTreeMap::new();
    for s in seen {
        by_destination
            .entry((s.stream.destination, s.stream.port))
            .or_default()
            .push(s);
    }
    for ((address, port), all) in &by_destination {
        let mut keys: Vec<&str> = all.iter().map(|s| s.key.as_str()).collect();
        keys.sort();
        keys.dedup();
        if keys.len() > 1 && address.is_multicast() {
            let names: Vec<String> = all
                .iter()
                .map(|s| format!("\"{}\"", shown(&s.stream.name)))
                .collect();
            lines.push(format!(
                "{} streams send to {address}:{port}: {}",
                keys.len(),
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
    let mut by_name: BTreeMap<&str, Vec<IpAddr>> = BTreeMap::new();
    for s in seen {
        by_name
            .entry(s.stream.name.as_str())
            .or_default()
            .push(s.from);
    }
    for (name, mut from) in by_name {
        from.sort();
        from.dedup();
        if from.len() > 1 {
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
            if long { Status::Warn } else { Status::Skip },
            format!("no session announced or listed in {seconds} s"),
        )
        .details(lines)
        .detail(if long {
            "nothing announces streams here: see TROUBLESHOOTING.md, \"Nothing is found\""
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
        let text = format!(
            "v=0\r\no=- 1 1 IN IP4 192.0.2.1\r\ns={name}\r\nc=IN IP4 {group}/32\r\nt=0 0\r\n\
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
        assert!(stream_problems(&s, &leaders).is_empty());
        let check = check(&[seen(s, 1, "a")], &[], &leaders, 5, None);
        assert_eq!(check.status, Status::Ok, "{check:?}");
    }

    #[test]
    fn a_stream_on_another_clock_or_none_is_named() {
        let leaders = BTreeMap::from([(0, gm(1))]);
        let other = stream("A", "239.69.1.1", &refclk(2, 0), "L24/48000/2", "1");
        assert!(stream_problems(&other, &leaders)[0].contains("but 00-1D-C1-FF-FE-00-00-01 leads"));
        let none = stream("B", "239.69.1.2", "", "L24/48000/2", "1");
        assert!(stream_problems(&none, &leaders)[0].contains("no reference clock"));
        let elsewhere = stream("C", "239.69.1.3", &refclk(1, 5), "L24/48000/2", "1");
        assert!(stream_problems(&elsewhere, &leaders)[0].contains("domain 5"));
    }

    #[test]
    fn settings_outside_aes67s_must_are_named() {
        let leaders = BTreeMap::new();
        let s = stream("A", "239.69.1.1", &refclk(1, 0), "L24/96000/2", "0.25");
        let problems = stream_problems(&s, &leaders);
        assert_eq!(problems.len(), 2, "{problems:?}");
        assert!(problems[0].contains("96000 Hz"));
        assert!(problems[1].contains("0.250 ms"));
        let wide = stream("W", "239.69.1.1", &refclk(1, 0), "L24/48000/16", "1");
        assert!(stream_problems(&wide, &leaders)
            .iter()
            .any(|p| p.contains("16 channels")));
    }

    #[test]
    fn two_streams_on_one_group_fail_and_one_name_twice_warns() {
        let leaders = BTreeMap::new();
        let a = stream("Same", "239.69.1.1", &refclk(1, 0), "L24/48000/2", "1");
        let b = stream("Same", "239.69.1.1", &refclk(1, 0), "L24/48000/2", "1");
        let check = check(&[seen(a, 1, "a"), seen(b, 2, "b")], &[], &leaders, 5, None);
        assert_eq!(check.status, Status::Fail);
        assert!(check
            .details
            .iter()
            .any(|l| l.contains("2 streams send to 239.69.1.1:5004")));
        assert!(check.details.iter().any(|l| l.contains("NAME@ADDRESS")));
    }

    #[test]
    fn nothing_heard_is_skipped_on_a_short_run_and_warned_on_a_long_one() {
        let leaders = BTreeMap::new();
        assert_eq!(check(&[], &[], &leaders, 5, None).status, Status::Skip);
        assert_eq!(check(&[], &[], &leaders, 130, None).status, Status::Warn);
        let left = vec!["\"X\" encoding L32".to_string()];
        assert_eq!(check(&[], &left, &leaders, 5, None).status, Status::Warn);
    }
}
