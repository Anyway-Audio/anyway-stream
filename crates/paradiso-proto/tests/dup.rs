// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! Duplicated streams in a session description: a session-level
//! `a=group:DUP` naming media sections by `a=mid` (RFC 5888, RFC 7104;
//! ST 2110-10 clause 8.5). The descriptions here are written for the
//! tests; no third-party one is involved.

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;
use std::fmt;

use paradiso_proto::ptp::ClockIdentity;
use paradiso_proto::sdp::{DupError, DupField, Duplicates, Group, Sdp, MAX_MEDIA, MAX_MID_LEN};

// Counts the allocations made by the current thread.
struct Counting;

thread_local! {
    static COUNT: Cell<usize> = const { Cell::new(0) };
}

unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let _ = COUNT.try_with(|c| c.set(c.get() + 1));
        unsafe { System.alloc(layout) }
    }
    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        unsafe { System.dealloc(ptr, layout) }
    }
}

#[global_allocator]
static ALLOCATOR: Counting = Counting;

/// A fixed buffer to write into.
struct Buffer {
    bytes: [u8; 8192],
    len: usize,
}

impl fmt::Write for Buffer {
    fn write_str(&mut self, s: &str) -> fmt::Result {
        let end = self.len + s.len();
        if end > self.bytes.len() {
            return Err(fmt::Error);
        }
        self.bytes[self.len..end].copy_from_slice(s.as_bytes());
        self.len = end;
        Ok(())
    }
}

const GM_A: &str = "00-1D-C1-FF-FE-12-34-56";
const GM_B: &str = "00-0B-72-FF-FE-00-00-09";

fn leg(mid: &str, group: &str, port: u16, source: &str, extra: &str, clock: &str) -> String {
    format!(
        "m=audio {port} RTP/AVP 97\r\n\
         c=IN IP4 {group}/32\r\n\
         a=rtpmap:97 L24/48000/2\r\n\
         a=recvonly\r\n\
         a=ptime:1\r\n\
         a=ts-refclk:ptp=IEEE1588-2008:{clock}:0\r\n\
         a=mediaclk:direct=1000\r\n\
         a=source-filter: incl IN IP4 {group} {source}\r\n\
         a=mid:{mid}\r\n{extra}"
    )
}

fn head(group_line: &str) -> String {
    format!("v=0\r\no=- 77 5 IN IP4 192.0.2.50\r\ns=Pair\r\nt=0 0\r\n{group_line}")
}

fn primary() -> String {
    leg("primary", "239.69.1.1", 5004, "192.0.2.50", "", GM_A)
}
fn secondary() -> String {
    leg("secondary", "239.69.2.1", 5006, "198.51.100.50", "", GM_B)
}

fn pair() -> String {
    head("a=group:DUP primary secondary\r\n") + &primary() + &secondary()
}

fn dups(text: &str) -> Vec<Result<Duplicates, DupError>> {
    Sdp::parse(text).unwrap().duplicates()
}

fn only(text: &str) -> Result<Duplicates, DupError> {
    let mut all = dups(text);
    assert_eq!(all.len(), 1, "{all:?}");
    all.remove(0)
}

#[test]
fn a_pair_gives_one_duplicates_with_legs_in_mid_order() {
    let d = only(&pair()).unwrap();
    assert_eq!(d.mids(), ["primary", "secondary"]);
    assert_eq!(d.streams().len(), 2);
    assert_eq!(d.streams()[0].port, 5004);
    assert_eq!(d.streams()[1].port, 5006);
    assert_eq!(d.streams()[0].destination.to_string(), "239.69.1.1");
    assert_eq!(d.streams()[1].source.unwrap().to_string(), "198.51.100.50");
    // Two grandmasters are allowed.
    assert_ne!(d.streams()[0].ref_clock, d.streams()[1].ref_clock);

    // The sections in the other order: the group still says which is first.
    let swapped = head("a=group:DUP primary secondary\r\n") + &secondary() + &primary();
    let e = only(&swapped).unwrap();
    assert_eq!(e.mids(), ["primary", "secondary"]);
    assert_eq!(e.streams(), d.streams());
    let reversed = head("a=group:DUP secondary primary\r\n") + &primary() + &secondary();
    let r = only(&reversed).unwrap();
    assert_eq!(r.mids(), ["secondary", "primary"]);
    assert_eq!(r.streams()[0].port, 5006);
}

#[test]
fn a_missing_mid_is_an_error() {
    let text = head("a=group:DUP primary tertiary\r\n") + &primary() + &secondary();
    assert_eq!(only(&text), Err(DupError::MissingMid("tertiary".into())));
}

#[test]
fn legs_that_disagree_are_refused_each_with_its_reason() {
    let base = |second: String| head("a=group:DUP primary secondary\r\n") + &primary() + &second;
    let change = |from: &str, to: &str| base(secondary().replace(from, to));
    let mismatch = |text: String| match only(&text) {
        Err(DupError::Mismatch { mid, field }) => {
            assert_eq!(mid, "secondary");
            field
        }
        other => panic!("{other:?}"),
    };
    assert_eq!(
        mismatch(change("L24/48000/2", "L24/96000/2")),
        DupField::SampleRate
    );
    assert_eq!(
        mismatch(change("L24/48000/2", "L24/48000/8")),
        DupField::Channels
    );
    assert_eq!(
        mismatch(change("L24/48000/2", "L16/48000/2")),
        DupField::Encoding
    );
    assert_eq!(
        mismatch(base(
            secondary()
                .replace("RTP/AVP 97", "RTP/AVP 98")
                .replace("rtpmap:97", "rtpmap:98")
        )),
        DupField::PayloadType
    );
    assert_eq!(
        mismatch(change("ptime:1", "ptime:0.25")),
        DupField::PacketTime
    );
    assert_eq!(
        mismatch(change("mediaclk:direct=1000", "mediaclk:direct=2000")),
        DupField::MediaClock
    );
    // Each reason has words.
    for field in [DupField::SampleRate, DupField::MediaClock] {
        let e = DupError::Mismatch {
            mid: "x\u{1b}".into(),
            field,
        };
        let text = e.to_string();
        assert!(!text.is_empty() && !text.contains('\u{1b}'), "{text}");
    }
}

#[test]
fn legs_with_one_destination_and_one_source_are_refused() {
    let second = leg("secondary", "239.69.1.1", 5004, "192.0.2.50", "", GM_B);
    let text = head("a=group:DUP primary secondary\r\n") + &primary() + &second;
    assert!(matches!(
        only(&text),
        Err(DupError::SameDestinationAndSource { .. })
    ));
    // The same destination from another source is the shared-group form
    // (RFC 7104 clause 4.1): taken.
    let second = leg("secondary", "239.69.1.1", 5004, "198.51.100.50", "", GM_B);
    let text = head("a=group:DUP primary secondary\r\n") + &primary() + &second;
    assert!(only(&text).is_ok());
    // Another group from one source is the other form: taken.
    let second = leg("secondary", "239.69.2.1", 5004, "192.0.2.50", "", GM_B);
    let text = head("a=group:DUP primary secondary\r\n") + &primary() + &second;
    assert!(only(&text).is_ok());
    // Another port alone is not: ST 2110-10 clause 8.5 tells duplicates
    // apart by source or destination address, and a port is neither.
    let second = leg("secondary", "239.69.1.1", 5006, "192.0.2.50", "", GM_B);
    let text = head("a=group:DUP primary secondary\r\n") + &primary() + &second;
    assert!(matches!(
        only(&text),
        Err(DupError::SameDestinationAndSource { .. })
    ));
}

#[test]
fn a_section_that_is_not_audio_paradiso_decodes_is_refused() {
    let video = "m=video 5008 RTP/AVP 96\r\nc=IN IP4 239.69.3.1/32\r\na=mid:secondary\r\n";
    let text = head("a=group:DUP primary secondary\r\n") + &primary() + video;
    assert_eq!(only(&text), Err(DupError::NotDecodable("secondary".into())));
    let big = secondary().replace("L24/48000/2", "L24/48000/257");
    let text = head("a=group:DUP primary secondary\r\n") + &primary() + &big;
    assert_eq!(only(&text), Err(DupError::OverLimit("secondary".into())));
}

#[test]
fn a_leg_of_an_unknown_encoding_is_still_not_decodable() {
    let odd = secondary().replace("L24/48000/2", "L32/48000/2");
    let text = head("a=group:DUP primary secondary\r\n") + &primary() + &odd;
    assert_eq!(only(&text), Err(DupError::NotDecodable("secondary".into())));
}

#[test]
fn three_legs_are_accepted_and_other_groups_are_not_duplicates() {
    let third = leg("tertiary", "239.69.3.1", 5008, "203.0.113.50", "", GM_A);
    let text =
        head("a=group:DUP primary secondary tertiary\r\n") + &primary() + &secondary() + &third;
    let d = only(&text).unwrap();
    assert_eq!(d.mids(), ["primary", "secondary", "tertiary"]);
    assert_eq!(d.streams().len(), 3);

    let text = head("a=group:LS primary secondary\r\na=group:BUNDLE primary\r\n")
        + &primary()
        + &secondary();
    let sdp = Sdp::parse(&text).unwrap();
    assert!(sdp.duplicates().is_empty());
    let groups = sdp.groups();
    assert_eq!(groups.len(), 2);
    assert_eq!(groups[0].semantics, "LS");
    assert_eq!(groups[0].mids, ["primary", "secondary"]);
    assert_eq!(groups[1].semantics, "BUNDLE");
    let _: &Group = &groups[0];
}

#[test]
fn a_dup_group_that_is_not_a_pair_is_an_error_not_a_panic() {
    // One member, none, a mid twice, a mid on two sections.
    let one = head("a=group:DUP primary\r\n") + &primary() + &secondary();
    assert_eq!(only(&one), Err(DupError::TooFewLegs { legs: 1 }));
    let none = head("a=group:DUP\r\n") + &primary();
    assert_eq!(only(&none), Err(DupError::TooFewLegs { legs: 0 }));
    let twice = head("a=group:DUP primary primary\r\n") + &primary() + &secondary();
    assert_eq!(only(&twice), Err(DupError::DuplicateMid("primary".into())));
    let clash = head("a=group:DUP primary secondary\r\n")
        + &primary()
        + &leg("primary", "239.69.2.1", 5006, "198.51.100.50", "", GM_B);
    assert_eq!(only(&clash), Err(DupError::DuplicateMid("primary".into())));
}

#[test]
fn a_mid_at_session_level_names_no_section() {
    let text = head("a=mid:primary\r\na=mid:secondary\r\na=group:DUP primary secondary\r\n")
        + &primary().replace("a=mid:primary", "a=mid:p1")
        + &secondary().replace("a=mid:secondary", "a=mid:s1");
    assert_eq!(only(&text), Err(DupError::MissingMid("primary".into())));
    // With no mid on a section at all the group is not used either.
    let bare = head("a=mid:primary\r\na=group:DUP primary secondary\r\n")
        + &primary().replace("a=mid:primary\r\n", "")
        + &secondary();
    assert_eq!(only(&bare), Err(DupError::SectionWithoutMid));
    let sdp = Sdp::parse(&bare).unwrap();
    assert_eq!(sdp.media[0].mid(), None);
}

#[test]
fn media_mid_reads_the_sections_own_line() {
    let sdp = Sdp::parse(&pair()).unwrap();
    assert_eq!(sdp.media[0].mid(), Some("primary"));
    assert_eq!(sdp.media[1].mid(), Some("secondary"));
    let text = head("") + "m=audio 5004 RTP/AVP 97\r\na=mid:\r\na=mid: x\r\n";
    assert_eq!(Sdp::parse(&text).unwrap().media[0].mid(), None);
}

#[test]
fn a_group_over_the_bounds_is_left_out_of_groups_and_refused_by_duplicates() {
    let many: String = (0..=MAX_MEDIA).map(|i| format!(" m{i}")).collect();
    let long = "x".repeat(MAX_MID_LEN + 1);
    let fits = "y".repeat(MAX_MID_LEN);
    for line in [
        format!("a=group:DUP{many}\r\n"),
        format!("a=group:DUP primary {long}\r\n"),
    ] {
        let text = head(&line) + &primary() + &secondary();
        let sdp = Sdp::parse(&text).unwrap(); // still parses
        assert_eq!(sdp.streams().len(), 2);
        assert!(sdp.groups().is_empty());
        assert_eq!(sdp.duplicates(), [Err(DupError::GroupTooLarge)]);
    }
    let text = head(&format!("a=group:DUP primary {fits}\r\n")) + &primary() + &secondary();
    let sdp = Sdp::parse(&text).unwrap();
    assert_eq!(sdp.groups()[0].mids[1], fits);
    assert_eq!(sdp.duplicates(), [Err(DupError::MissingMid(fits.clone()))]);
}

#[test]
fn to_sdp_reads_back_equal() {
    for text in [
        pair(),
        head("a=group:DUP secondary primary\r\n") + &secondary() + &primary(),
        head("a=group:DUP primary secondary tertiary\r\n")
            + &primary()
            + &secondary()
            + &leg("tertiary", "239.69.3.1", 5008, "203.0.113.50", "", GM_A),
    ] {
        let d = only(&text).unwrap();
        let written = d.to_sdp();
        assert!(written.contains("a=group:DUP "), "{written}");
        let back = Sdp::parse(&written).unwrap();
        assert_eq!(back.duplicates(), [Ok(d.clone())], "{written}");
        // Two or more streams, and nothing left out.
        assert_eq!(back.streams(), d.streams());
        assert!(back.left_out().is_empty());
        // Written again, the same bytes.
        assert_eq!(back.duplicates().remove(0).unwrap().to_sdp(), written);
    }
}

#[test]
fn a_leg_without_source_filter_or_clock_round_trips() {
    let plain = |mid: &str, group: &str| {
        format!(
            "m=audio 5004 RTP/AVP 97\r\nc=IN IP4 {group}\r\na=rtpmap:97 L24/48000/2\r\na=mid:{mid}\r\n"
        )
    };
    let text =
        head("a=group:DUP a b\r\n") + &plain("a", "239.69.1.1/32") + &plain("b", "239.69.2.1");
    let d = only(&text).unwrap();
    assert_eq!(d.streams()[0].source, None);
    assert_eq!(d.streams()[1].ttl, 1);
    assert_eq!(Sdp::parse(&d.to_sdp()).unwrap().duplicates(), [Ok(d)]);
}

#[test]
fn a_description_without_a_group_is_untouched() {
    let single = "v=0\r\no=- 1 1 IN IP4 192.0.2.1\r\ns=x\r\nc=IN IP4 239.69.0.1/32\r\nt=0 0\r\n\
                  m=audio 5004 RTP/AVP 97\r\na=rtpmap:97 L24/48000/2\r\na=mid:a\r\n";
    let sdp = Sdp::parse(single).unwrap();
    assert!(sdp.groups().is_empty());
    assert!(sdp.duplicates().is_empty());
    assert_eq!(sdp.streams().len(), 1);
    // The existing writer's bytes for a stream do not change.
    assert_eq!(
        sdp.streams()[0].to_sdp(),
        "v=0\r\no=- 1 1 IN IP4 192.0.2.1\r\ns=x\r\nc=IN IP4 239.69.0.1/32\r\nt=0 0\r\n\
         m=audio 5004 RTP/AVP 97\r\na=rtpmap:97 L24/48000/2\r\na=recvonly\r\na=ptime:1\r\n"
    );
}

#[test]
fn streams_and_left_out_still_see_two_streams() {
    let sdp = Sdp::parse(&pair()).unwrap();
    assert_eq!(sdp.streams().len(), 2);
    assert!(sdp.left_out().is_empty());
    assert!(sdp
        .attributes
        .iter()
        .any(|a| a.name == "group" && a.value.as_deref() == Some("DUP primary secondary")));
}

#[test]
fn the_writer_allocates_nothing() {
    let d = only(&pair()).unwrap();
    let mut buffer = Buffer {
        bytes: [0; 8192],
        len: 0,
    };
    let before = COUNT.with(Cell::get);
    d.write_sdp(&mut buffer).unwrap();
    assert_eq!(COUNT.with(Cell::get), before, "allocated while writing");
    assert_eq!(
        std::str::from_utf8(&buffer.bytes[..buffer.len]).unwrap(),
        d.to_sdp()
    );
}

#[test]
fn new_runs_the_checks_the_reader_runs() {
    let d = only(&pair()).unwrap();
    let (mids, streams) = (d.mids().to_vec(), d.streams().to_vec());
    assert_eq!(Duplicates::new(mids.clone(), streams.clone()).unwrap(), d);
    let build =
        |m: Vec<&str>, s: Vec<_>| Duplicates::new(m.into_iter().map(String::from).collect(), s);

    assert_eq!(
        build(vec!["a"], streams[..1].to_vec()),
        Err(DupError::TooFewLegs { legs: 1 })
    );
    assert_eq!(build(vec![], vec![]), Err(DupError::TooFewLegs { legs: 0 }));
    assert_eq!(
        build(vec!["a", "b", "c"], streams.clone()),
        Err(DupError::LegCountDiffers)
    );
    assert_eq!(
        build(vec!["a", "a"], streams.clone()),
        Err(DupError::DuplicateMid("a".into()))
    );
    // A mid a reader could not read back.
    for bad in ["", "a b", "a\r\nv=0", &"z".repeat(MAX_MID_LEN + 1)] {
        assert_eq!(
            build(vec!["a", bad], streams.clone()),
            Err(DupError::BadMid(bad.into())),
            "{bad:?}"
        );
    }
    let many: Vec<_> = (0..=MAX_MEDIA).map(|i| streams[i % 2].clone()).collect();
    let names: Vec<String> = (0..=MAX_MEDIA).map(|i| format!("m{i}")).collect();
    assert_eq!(Duplicates::new(names, many), Err(DupError::GroupTooLarge));
    // Legs that differ.
    let mut other = streams.clone();
    other[1].sample_rate = 96_000;
    assert_eq!(
        build(vec!["a", "b"], other),
        Err(DupError::Mismatch {
            mid: "b".into(),
            field: DupField::SampleRate
        })
    );
    let mut other = streams.clone();
    other[1].session_id += 1;
    assert_eq!(
        build(vec!["a", "b"], other),
        Err(DupError::Mismatch {
            mid: "b".into(),
            field: DupField::Session
        })
    );
    let mut same = streams.clone();
    same[1].destination = same[0].destination;
    same[1].port = same[0].port;
    same[1].source = same[0].source;
    assert!(matches!(
        build(vec!["a", "b"], same),
        Err(DupError::SameDestinationAndSource { .. })
    ));
}

#[test]
fn a_description_written_always_reads_back() {
    // Whatever new accepts is written to text that reads back equal.
    let d = only(&pair()).unwrap();
    let mut streams = d.streams().to_vec();
    streams[1].ttl = 7;
    streams[0].name = "Pair with spaces".into();
    streams[1].name = streams[0].name.clone();
    let e = Duplicates::new(vec!["x1".into(), "x2".into()], streams).unwrap();
    assert_eq!(Sdp::parse(&e.to_sdp()).unwrap().duplicates(), [Ok(e)]);
}

#[test]
fn the_semantics_token_is_not_case_sensitive() {
    // RFC 5888 clause 5 writes its semantics as ABNF quoted strings, which
    // RFC 5234 clause 2.3 makes case-insensitive.
    for word in ["dup", "Dup", "DUP"] {
        let text = head(&format!("a=group:{word} primary secondary\r\n")) + &pair_sections();
        assert!(only(&text).is_ok(), "{word}");
    }
    let text = head("a=group:dup primary secondary\r\n") + &pair_sections();
    // The semantics are kept as written by groups().
    assert_eq!(Sdp::parse(&text).unwrap().groups()[0].semantics, "dup");
}

fn pair_sections() -> String {
    primary() + &secondary()
}

#[test]
fn one_mid_may_be_in_two_groups() {
    // RFC 5888 clause 6: an m line may appear in more than one group.
    let third = leg("tertiary", "239.69.3.1", 5008, "203.0.113.50", "", GM_A);
    let text = head("a=group:DUP primary secondary\r\na=group:DUP primary tertiary\r\n")
        + &primary()
        + &secondary()
        + &third;
    let all = dups(&text);
    assert_eq!(all.len(), 2);
    assert_eq!(all[0].as_ref().unwrap().mids(), ["primary", "secondary"]);
    assert_eq!(all[1].as_ref().unwrap().mids(), ["primary", "tertiary"]);
}

#[test]
fn every_section_must_have_a_mid_for_any_grouping() {
    // RFC 5888 clause 6: with an m line that has no mid, no grouping.
    let stray = "m=audio 5010 RTP/AVP 97\r\nc=IN IP4 239.69.9.1/32\r\na=rtpmap:97 L24/48000/2\r\n";
    let text = head("a=group:DUP primary secondary\r\n") + &primary() + &secondary() + stray;
    assert_eq!(only(&text), Err(DupError::SectionWithoutMid));
    // A mid of the right name at session level does not count as one.
    assert_eq!(Sdp::parse(&text).unwrap().streams().len(), 3);
}

#[test]
fn legs_to_one_destination_need_a_source_each() {
    // Same group and port: without a source filter on a leg, that leg
    // would take both copies.
    let first = leg("primary", "239.69.1.1", 5004, "192.0.2.50", "", GM_A);
    let nofilter = |mid: &str| {
        leg(mid, "239.69.1.1", 5004, "198.51.100.50", "", GM_B)
            .lines()
            .filter(|l| !l.starts_with("a=source-filter"))
            .collect::<Vec<_>>()
            .join("\r\n")
            + "\r\n"
    };
    let text = head("a=group:DUP primary secondary\r\n") + &first + &nofilter("secondary");
    assert!(matches!(
        only(&text),
        Err(DupError::SameDestinationAndSource { .. })
    ));
    let text = head("a=group:DUP secondary primary\r\n") + &nofilter("secondary") + &first;
    assert!(matches!(
        only(&text),
        Err(DupError::SameDestinationAndSource { .. })
    ));
}

#[test]
fn only_so_many_groups_are_read() {
    let sections: String = (0..MAX_MEDIA)
        .map(|i| {
            leg(
                &format!("m{i}"),
                &format!("239.69.{i}.1"),
                5004,
                "192.0.2.50",
                "",
                GM_A,
            )
        })
        .collect();
    let lines: String = (0..1000)
        .map(|i| format!("a=group:DUP m{} m{}\r\n", i % 16, (i + 1) % 16))
        .collect();
    let all = dups(&(head(&lines) + &sections));
    assert!(all.len() <= MAX_MEDIA + 1, "{}", all.len());
    assert_eq!(all.last(), Some(&Err(DupError::TooMany)));
    // The ones read are right.
    assert!(all[0].is_ok());
    // And a description with exactly the legs allowed has no such entry.
    let lines: String = (0..MAX_MEDIA / 2)
        .map(|i| format!("a=group:DUP m{} m{}\r\n", 2 * i, 2 * i + 1))
        .collect();
    let all = dups(&(head(&lines) + &sections));
    assert_eq!(all.len(), MAX_MEDIA / 2);
    assert!(all.iter().all(Result::is_ok));
}

#[test]
fn both_legs_follow_a_new_grandmaster() {
    let mut d = only(&pair()).unwrap();
    let a = ClockIdentity::parse(GM_A).unwrap();
    let b = ClockIdentity::parse(GM_B).unwrap();
    let before = d.to_sdp();
    // Leg one already names A, leg two names B: following A changes leg two.
    assert!(d.follow_grandmaster(a));
    assert!(!d.follow_grandmaster(a));
    assert_eq!(d.streams()[0].ref_clock, d.streams()[1].ref_clock);
    assert_eq!(d.streams()[0].session_version, 6);
    assert_eq!(d.streams()[1].session_version, 6);
    let after = d.to_sdp();
    assert_ne!(after, before);
    assert!(after.contains(" 77 6 IN IP4"));
    assert_eq!(Sdp::parse(&after).unwrap().duplicates(), [Ok(d.clone())]);
    assert!(d.follow_grandmaster(b));
    assert_eq!(d.streams()[0].session_version, 7);
    assert_eq!(d.streams()[1].session_version, 7);
}
