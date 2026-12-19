// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! `anyway receive` of a stream sent twice (SMPTE ST 2022-7): which legs
//! its description names and where each is received, and how the legs
//! are said in the status line, at the start and at the end.
//!
//! The merging itself is the library's
//! (`ReceiveSession::start_redundant`); this is only the command's part.

use std::net::Ipv4Addr;

use anyway_stream::proto::sdp::{Sdp, StreamInfo};
use anyway_stream::proto::text::shown;
use anyway_stream::receive_session::{Leg, LegCounts, LegState, ReceiverClass};

/// The most legs a stream is received on (the library's limit).
pub const MOST_LEGS: usize = 4;

/// The receiver class `--redundancy-class` names: `a` (and `d`, whose
/// 150 µs bound a Class A receiver meets) or `b`.
pub fn class_of(name: &str) -> ReceiverClass {
    match name {
        "b" => ReceiverClass::B,
        _ => ReceiverClass::A,
    }
}

/// The class's letter.
pub fn class_name(class: ReceiverClass) -> &'static str {
    match class {
        ReceiverClass::B => "B",
        ReceiverClass::C => "C",
        _ => "A",
    }
}

/// How a described stream is to be received.
#[derive(Debug)]
pub struct Plan {
    /// Its legs, primary first, each on its interface: none to receive one
    /// leg as before.
    pub legs: Option<Vec<Leg>>,
    /// What to say first, if anything.
    pub note: Option<String>,
    /// The group's first leg, for a stream sent twice: what is received
    /// alone (`--primary-only`, or when the legs cannot be received
    /// together).
    pub primary: Option<StreamInfo>,
}

/// The legs of the stream sent twice that `stream` is a leg of, as
/// `sdp`'s DUP group names them (ST 2110-10 clause 8.5), in the group's
/// order: the first on `interface`, the others on `secondary` (or
/// `interface` too: two groups on one network). Each leg takes its own
/// section's sources (`Leg::from_sdp`). `primary_only`: the first leg
/// alone, as before ST 2022-7. A stream in no DUP group is received on
/// one leg, and `secondary` is then said to be unused. A DUP group that
/// cannot be read as one stream (legs that differ, a missing mid) is said
/// and its first leg received alone. `any_source` (a stream found by
/// name, which one leg receives from any source): a leg whose group and
/// port no other leg shares is joined for any source, not its section's
/// sources, so a stale source filter does not silence it.
pub fn plan(
    sdp: &Sdp,
    stream: &StreamInfo,
    interface: Ipv4Addr,
    secondary: Option<Ipv4Addr>,
    primary_only: bool,
    any_source: bool,
) -> Plan {
    let is_leg = |s: &StreamInfo| (s.destination, s.port) == (stream.destination, stream.port);
    let mut broken = None;
    let mut found = None;
    for group in sdp.duplicates() {
        match group {
            Ok(pair) if pair.streams().iter().any(is_leg) => {
                found = Some(pair);
                break;
            }
            Ok(_) => {}
            Err(error) => {
                broken.get_or_insert(error);
            }
        }
    }
    let Some(pair) = found else {
        let note = match (broken, secondary) {
            (Some(error), _) => Some(format!(
                "receive: the description's duplicate group (ST 2022-7) cannot be received \
                 as one stream ({error}); receiving one leg only."
            )),
            (None, Some(_)) => Some(
                "receive: the stream is not sent twice (no a=group:DUP in its description); \
                 --secondary-interface is not used."
                    .to_string(),
            ),
            (None, None) => None,
        };
        return Plan {
            legs: None,
            note,
            primary: None,
        };
    };
    let primary = Some(pair.streams()[0].clone());
    if primary_only {
        return Plan {
            legs: None,
            note: Some(format!(
                "receive: the stream is sent on {} legs (ST 2022-7); --primary-only: \
                 receiving the first alone.",
                pair.streams().len()
            )),
            primary,
        };
    }
    let count = pair.streams().len();
    let legs: Vec<Leg> = pair
        .streams()
        .iter()
        .take(MOST_LEGS)
        .enumerate()
        .map(|(n, leg)| {
            let on = if n == 0 {
                interface
            } else {
                secondary.unwrap_or(interface)
            };
            let shared = pair
                .streams()
                .iter()
                .filter(|s| (s.destination, s.port) == (leg.destination, leg.port))
                .count()
                > 1;
            if any_source && !shared {
                Leg::new(on, leg)
            } else {
                Leg::from_sdp(on, sdp, leg)
            }
        })
        .collect();
    let note = (count > MOST_LEGS).then(|| {
        format!("receive: the stream is sent on {count} legs; the first {MOST_LEGS} are received.")
    });
    Plan {
        legs: Some(legs),
        note,
        primary,
    }
}

/// A leg's letter, as the session's events name it.
pub fn leg_name(leg: usize) -> char {
    (b'A' + leg.min(25) as u8) as char
}

/// What is said at the start: the legs, where each comes in, the class
/// and what it allows.
pub fn start_line(legs: &[Leg], class: ReceiverClass, allowance_ms: f64) -> String {
    let each: Vec<String> = legs
        .iter()
        .enumerate()
        .map(|(n, leg)| {
            let sources = if leg.sources.is_empty() {
                String::new()
            } else {
                let from: Vec<String> = leg.sources.iter().map(|s| s.to_string()).collect();
                format!(" from {}", from.join(", "))
            };
            format!(
                "{} {}:{}{sources} on {}",
                leg_name(n),
                leg.stream.destination,
                leg.stream.port,
                leg.interface
            )
        })
        .collect();
    format!(
        "ST 2022-7: {} legs, Class {} (the legs may differ by up to {} ms; the network is \
         allowed {allowance_ms:.0} ms): {}",
        legs.len(),
        class_name(class),
        class.pd_bound_ns(false) / 1_000_000,
        each.join("; ")
    )
}

/// The packets of the stream a leg did not bring: its own loss, and what
/// it missed while silent or while its interface was away. A silence is
/// booked when the leg is heard again, so a leg silent now shows what it
/// missed up to its last silence (its state says it is silent).
pub fn missed(counts: &LegCounts) -> u64 {
    counts.lost + counts.silent + counts.away
}

fn state_word(state: Option<LegState>) -> &'static str {
    match state {
        Some(LegState::Active) => "",
        Some(LegState::Silent) => " silent",
        Some(LegState::Absent) => " never heard",
        Some(LegState::Disagrees) => " disagrees",
        _ => " ?",
    }
}

/// The status line's part for the legs, after everything else it says:
/// each leg's state (when not active) and the stream's packets it missed
/// so far, the packets one leg alone brought (so filled in for the
/// others), and whether the stream is protected now.
pub fn status_text(legs: &[(LegCounts, Option<LegState>)], protected: bool) -> String {
    let each: Vec<String> = legs
        .iter()
        .enumerate()
        .map(|(n, (counts, state))| {
            format!(
                "{}{} {} missed",
                leg_name(n),
                state_word(*state),
                missed(counts)
            )
        })
        .collect();
    let filled: u64 = legs.iter().map(|(counts, _)| counts.only_here).sum();
    format!(
        " | legs {} | {filled} filled in | {}",
        each.join(" / "),
        if protected {
            "protected"
        } else {
            "NOT protected"
        }
    )
}

/// What is said of each leg at the end.
pub fn summary_lines(legs: &[LegCounts]) -> Vec<String> {
    legs.iter()
        .enumerate()
        .map(|(n, counts)| {
            let mut line = format!(
                "Leg {}: {} packets, {} played from it first, {} missed ({} lost, {} while \
                 silent, {} while its interface was away), {} filled in for the other legs.",
                leg_name(n),
                counts.packets,
                counts.first,
                missed(counts),
                counts.lost,
                counts.silent,
                counts.away,
                counts.only_here
            );
            let other = counts.ssrc_differs + counts.timestamp_differs + counts.payload_differs;
            if other > 0 {
                line.push_str(&format!(
                    " {other} of its packets did not match the stream (another sender, \
                     timestamp base or payload)."
                ));
            }
            line
        })
        .collect()
}

/// A stream's place in a stream sent twice, for `anyway discover`: its
/// leg's index and the number of legs, when `sdp_text`'s DUP group names
/// it.
pub fn leg_of(sdp_text: &str, stream: &StreamInfo) -> Option<(usize, usize)> {
    let sdp = Sdp::parse(sdp_text).ok()?;
    sdp.duplicates().into_iter().flatten().find_map(|pair| {
        let at = pair
            .streams()
            .iter()
            .position(|s| (s.destination, s.port) == (stream.destination, stream.port))?;
        Some((at, pair.streams().len()))
    })
}

/// What `anyway discover` adds to the line of a stream sent twice: the
/// other legs' addresses.
pub fn discovery_note(sdp_text: &str, stream: &StreamInfo) -> Option<String> {
    let (_, count) = leg_of(sdp_text, stream)?;
    let sdp = Sdp::parse(sdp_text).ok()?;
    let pair = sdp.duplicates().into_iter().flatten().find(|pair| {
        pair.streams()
            .iter()
            .any(|s| (s.destination, s.port) == (stream.destination, stream.port))
    })?;
    let others: Vec<String> = pair
        .streams()
        .iter()
        .zip(pair.mids())
        .skip(1)
        .map(|(s, mid)| format!("{} {}:{}", shown(mid), s.destination, s.port))
        .collect();
    Some(format!(
        "  [ST 2022-7, {count} legs; also {}]",
        others.join(", ")
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    const HERE: Ipv4Addr = Ipv4Addr::new(192, 0, 2, 10);
    const THERE: Ipv4Addr = Ipv4Addr::new(198, 51, 100, 10);

    /// A stream sent twice, as `anyway send --secondary-interface` writes
    /// it: two sections in a DUP group, each with its own source filter.
    fn pair_text() -> String {
        "v=0\r\no=- 78 1 IN IP4 192.0.2.5\r\ns=Pair\r\nt=0 0\r\n\
         a=group:DUP primary secondary\r\n\
         m=audio 5004 RTP/AVP 97\r\nc=IN IP4 239.69.0.5/32\r\n\
         a=source-filter: incl IN IP4 239.69.0.5 192.0.2.5\r\n\
         a=rtpmap:97 L24/48000/2\r\na=ptime:1\r\na=mid:primary\r\n\
         m=audio 5006 RTP/AVP 97\r\nc=IN IP4 239.70.0.6/32\r\n\
         a=source-filter: incl IN IP4 239.70.0.6 198.51.100.5\r\n\
         a=rtpmap:97 L24/48000/2\r\na=ptime:1\r\na=mid:secondary\r\n"
            .to_string()
    }

    fn one_text() -> String {
        "v=0\r\no=- 79 1 IN IP4 192.0.2.5\r\ns=One\r\nt=0 0\r\n\
         m=audio 5004 RTP/AVP 97\r\nc=IN IP4 239.69.0.7/32\r\n\
         a=rtpmap:97 L24/48000/2\r\na=ptime:1\r\n"
            .to_string()
    }

    fn first(sdp: &Sdp) -> StreamInfo {
        sdp.streams().remove(0)
    }

    #[test]
    fn a_dup_description_is_received_on_both_legs_each_on_its_interface() {
        let sdp = Sdp::parse(&pair_text()).unwrap();
        let plan = plan(&sdp, &first(&sdp), HERE, Some(THERE), false, false);
        let legs = plan.legs.expect("two legs");
        assert_eq!(plan.note, None);
        assert_eq!(legs.len(), 2);
        assert_eq!(
            (
                legs[0].interface,
                legs[0].stream.destination,
                legs[0].stream.port
            ),
            (HERE, Ipv4Addr::new(239, 69, 0, 5), 5004)
        );
        assert_eq!(
            (
                legs[1].interface,
                legs[1].stream.destination,
                legs[1].stream.port
            ),
            (THERE, Ipv4Addr::new(239, 70, 0, 6), 5006)
        );
        // Each leg's own section's sources.
        assert_eq!(legs[0].sources, [Ipv4Addr::new(192, 0, 2, 5)]);
        assert_eq!(legs[1].sources, [Ipv4Addr::new(198, 51, 100, 5)]);
        // No second interface: both legs on the one (design ruling 6).
        let plan = super::plan(&sdp, &first(&sdp), HERE, None, false, false);
        let legs = plan.legs.unwrap();
        assert_eq!((legs[0].interface, legs[1].interface), (HERE, HERE));
        // Found by its second leg: the same pair, primary first.
        let second = sdp.streams().remove(1);
        let legs = super::plan(&sdp, &second, HERE, None, false, false)
            .legs
            .unwrap();
        assert_eq!(legs[0].stream.destination, Ipv4Addr::new(239, 69, 0, 5));
    }

    #[test]
    fn found_by_name_a_leg_of_its_own_group_takes_any_source() {
        let sdp = Sdp::parse(&pair_text()).unwrap();
        let legs = plan(&sdp, &first(&sdp), HERE, None, false, true)
            .legs
            .unwrap();
        assert!(legs[0].sources.is_empty() && legs[1].sources.is_empty());
        // Two legs on one group and port: their sources tell them apart.
        let text = pair_text()
            .replace("239.70.0.6", "239.69.0.5")
            .replace("m=audio 5006", "m=audio 5004");
        let sdp = Sdp::parse(&text).unwrap();
        let legs = plan(&sdp, &first(&sdp), HERE, None, false, true)
            .legs
            .unwrap();
        assert_eq!(legs[0].sources, [Ipv4Addr::new(192, 0, 2, 5)]);
        assert_eq!(legs[1].sources, [Ipv4Addr::new(198, 51, 100, 5)]);
    }

    #[test]
    fn the_primary_is_the_groups_first_leg_whatever_the_section_order() {
        let text = pair_text().replace(
            "a=group:DUP primary secondary",
            "a=group:DUP secondary primary",
        );
        let sdp = Sdp::parse(&text).unwrap();
        let plan = plan(&sdp, &first(&sdp), HERE, None, true, false);
        assert_eq!(
            plan.primary.unwrap().destination,
            Ipv4Addr::new(239, 70, 0, 6)
        );
    }

    #[test]
    fn primary_only_and_a_stream_sent_once_take_one_leg_and_say_why() {
        let sdp = Sdp::parse(&pair_text()).unwrap();
        let plan = plan(&sdp, &first(&sdp), HERE, Some(THERE), true, false);
        assert!(plan.legs.is_none());
        assert!(plan.note.unwrap().contains("--primary-only"));
        let sdp = Sdp::parse(&one_text()).unwrap();
        let plan = super::plan(&sdp, &first(&sdp), HERE, None, false, false);
        assert!(plan.legs.is_none() && plan.note.is_none());
        let plan = super::plan(&sdp, &first(&sdp), HERE, Some(THERE), false, false);
        assert!(plan.legs.is_none());
        assert!(plan.note.unwrap().contains("not sent twice"));
    }

    #[test]
    fn a_dup_group_that_cannot_be_one_stream_takes_one_leg_and_says_why() {
        // The second leg at another rate (ST 2022-7 clause 6: the copies
        // are alike).
        let text = pair_text().replacen(
            "a=rtpmap:97 L24/48000/2\r\na=ptime:1\r\na=mid:secondary",
            "a=rtpmap:97 L24/96000/2\r\na=ptime:1\r\na=mid:secondary",
            1,
        );
        let sdp = Sdp::parse(&text).unwrap();
        let plan = plan(&sdp, &first(&sdp), HERE, None, false, false);
        assert!(plan.legs.is_none());
        let note = plan.note.unwrap();
        assert!(note.contains("cannot be received as one stream"), "{note}");
        assert!(note.contains("secondary"), "{note}");
    }

    #[test]
    fn more_legs_than_received_take_the_first_four() {
        let mut text = "v=0\r\no=- 80 1 IN IP4 192.0.2.5\r\ns=Five\r\nt=0 0\r\n\
                        a=group:DUP l1 l2 l3 l4 l5\r\n"
            .to_string();
        for n in 1..=5 {
            text.push_str(&format!(
                "m=audio 5004 RTP/AVP 97\r\nc=IN IP4 239.69.0.{n}/32\r\n\
                 a=rtpmap:97 L24/48000/2\r\na=ptime:1\r\na=mid:l{n}\r\n"
            ));
        }
        let sdp = Sdp::parse(&text).unwrap();
        let plan = plan(&sdp, &first(&sdp), HERE, None, false, false);
        assert_eq!(plan.legs.unwrap().len(), MOST_LEGS);
        assert!(plan.note.unwrap().contains("first 4"));
    }

    #[test]
    fn the_class_flag_names_a_class() {
        assert_eq!(class_of("a"), ReceiverClass::A);
        assert_eq!(class_of("d"), ReceiverClass::A);
        assert_eq!(class_of("b"), ReceiverClass::B);
    }

    #[test]
    fn the_start_line_names_each_leg_its_interface_and_the_class() {
        let sdp = Sdp::parse(&pair_text()).unwrap();
        let legs = plan(&sdp, &first(&sdp), HERE, Some(THERE), false, false)
            .legs
            .unwrap();
        assert_eq!(
            start_line(&legs, ReceiverClass::A, 20.0),
            "ST 2022-7: 2 legs, Class A (the legs may differ by up to 10 ms; the network is \
             allowed 20 ms): A 239.69.0.5:5004 from 192.0.2.5 on 192.0.2.10; \
             B 239.70.0.6:5006 from 198.51.100.5 on 198.51.100.10"
        );
    }

    #[test]
    fn the_status_says_each_legs_misses_the_fill_ins_and_protection() {
        let mut a = LegCounts::default();
        a.only_here = 3;
        let mut b = LegCounts::default();
        b.lost = 3;
        b.silent = 1000;
        assert_eq!(
            status_text(
                &[(a, Some(LegState::Active)), (b, Some(LegState::Active))],
                true
            ),
            " | legs A 0 missed / B 1003 missed | 3 filled in | protected"
        );
        assert_eq!(
            status_text(
                &[(a, Some(LegState::Active)), (b, Some(LegState::Silent))],
                false
            ),
            " | legs A 0 missed / B silent 1003 missed | 3 filled in | NOT protected"
        );
        assert_eq!(
            status_text(
                &[(a, Some(LegState::Active)), (b, Some(LegState::Absent))],
                false
            ),
            " | legs A 0 missed / B never heard 1003 missed | 3 filled in | NOT protected"
        );
        let lines = summary_lines(&[a, b]);
        assert_eq!(lines.len(), 2);
        assert!(
            lines[1].starts_with("Leg B: 0 packets, 0 played from it first, 1003 missed (3 lost, 1000 while silent, 0 while its interface was away)"),
            "{}",
            lines[1]
        );
    }

    #[test]
    fn discover_marks_a_stream_sent_twice_once() {
        let text = pair_text();
        let sdp = Sdp::parse(&text).unwrap();
        let streams = sdp.streams();
        assert_eq!(leg_of(&text, &streams[0]), Some((0, 2)));
        assert_eq!(leg_of(&text, &streams[1]), Some((1, 2)));
        assert_eq!(
            discovery_note(&text, &streams[0]).unwrap(),
            "  [ST 2022-7, 2 legs; also secondary 239.70.0.6:5006]"
        );
        let one = one_text();
        let stream = Sdp::parse(&one).unwrap().streams().remove(0);
        assert_eq!(leg_of(&one, &stream), None);
        assert_eq!(discovery_note(&one, &stream), None);
    }
}
