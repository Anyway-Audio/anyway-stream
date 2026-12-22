// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! The analyzer on captures made here: each fault is put in on purpose
//! and must come out as its figure and its verdict.

mod common;

use anyway_analyzer::{
    analyze_capture, CaptureClock, CaptureError, Level, Options, RateFrom, ReferenceKind, Report,
    SenderTiming, Verdict,
};
use anyway_stream_proto::sdp::RefClock;
use common::*;

fn analyze(capture: &Capture, descriptions: &[&str]) -> Report {
    analyze_capture(&capture.pcap(), descriptions, Options::default()).expect("a capture")
}

fn verdict<'a>(verdicts: &'a [Verdict], check: &str) -> &'a Verdict {
    verdicts
        .iter()
        .find(|v| v.check == check)
        .unwrap_or_else(|| panic!("no verdict {check} among {verdicts:#?}"))
}

fn level(verdicts: &[Verdict], check: &str) -> Level {
    verdict(verdicts, check).level
}

/// A stream whose timestamps are PTP time, sent 2 packet times after
/// its samples and seen 300 µs later; a leader the capture clock is 5 ms
/// ahead of; the stream's description announced by SAP.
fn clean() -> (Capture, Rtp, Leader) {
    let mut capture = Capture::default();
    let leader = Leader {
        capture_minus_ptp_ns: 5 * MS,
        ..Leader::default()
    };
    leader.run(&mut capture, START, 5 * SECOND);
    let rtp = Rtp {
        first_timestamp: Rtp::default().timestamp_at(START + 100 * MS - 5 * MS),
        ..Rtp::default()
    };
    announce(
        &mut capture,
        START + 20 * MS,
        rtp.source,
        &rtp.info().to_sdp(),
    );
    rtp.run(
        &mut capture,
        START + 100 * MS + 2 * MS + 300_000,
        4500,
        |_| Some(0),
    );
    (capture, rtp, leader)
}

#[test]
fn a_clean_stream_and_leader_pass_every_check() {
    let (capture, _, _) = clean();
    let report = analyze(&capture, &[]);
    assert_eq!(report.streams.len(), 1, "{report}");
    let s = &report.streams[0];
    let m = &s.measures;
    assert_eq!(m.packets, 4500);
    assert_eq!(m.frames_per_packet, Some(48));
    assert_eq!(
        (m.sample_rate, m.sample_rate_from),
        (Some(48_000), RateFrom::Description)
    );
    assert_eq!(m.packet_time_ns, Some(MS as u64));
    assert_eq!(
        (m.sequence.lost, m.sequence.reordered, m.sequence.duplicates),
        (0, 0, 0)
    );
    assert_eq!((m.intervals.min_ns, m.intervals.max_ns), (MS, MS));
    assert_eq!(m.ts_df.as_ref().unwrap().max_ns, 0);
    assert_eq!(m.ts_df.as_ref().unwrap().periods, 4);
    assert_eq!(s.sender_timing, Some(SenderTiming::Strict));
    assert_eq!(s.st2110_30_levels, vec!["A"]);
    let d = s.description.as_ref().unwrap();
    assert_eq!(
        (d.from.as_str(), d.channels, d.encoding.as_str()),
        ("sap", 2, "L24")
    );

    // The RTP timestamps against the leader in the capture: 2 ms of
    // sender delay and 300 µs of network, the capture clock's 5 ms taken out.
    let reference = s.time_reference.as_ref().unwrap();
    assert_eq!(reference.kind, ReferenceKind::PtpInCapture);
    assert_eq!(reference.domain, Some(DOMAIN));
    assert_eq!(reference.capture_minus_reference_ns, 5 * MS);
    let latency = s.timestamp_latency.unwrap();
    assert!(
        (latency.mean_ns - 2_300_000.0).abs() < 21_000.0,
        "{latency:?}"
    );

    assert_eq!(report.ptp.len(), 1);
    let p = &report.ptp[0];
    assert_eq!(p.domain, DOMAIN);
    assert_eq!(p.capture_minus_ptp_ns, Some(5 * MS));
    assert_eq!(p.path_delay_ns, Some(100_000));
    assert_eq!(p.profile.name, "AES67 media profile");
    assert_eq!(p.leader_change_count, 0);
    assert_eq!(
        p.grandmaster.as_deref(),
        Some(clock(1).to_string().as_str())
    );
    let port = &p.ports[0];
    assert_eq!(
        (port.log_announce_interval, port.log_sync_interval),
        (Some(1), Some(-3))
    );
    assert!(port.two_step);
    assert_eq!(port.sync_intervals.min_ns, 125 * MS);
    let a = port.announce.as_ref().unwrap();
    assert_eq!(
        (a.clock_class, a.ptp_timescale, a.time_traceable),
        (6, true, true)
    );

    for (about, v) in report.verdicts() {
        assert!(v.level <= Level::Info, "{about}: {v:?}");
        assert!(!v.text.is_empty());
    }
    for check in [
        "sequence",
        "sender_timing",
        "rtp_timestamp",
        "dscp",
        "datagram_size",
        "sdp_payload_type",
        "sdp_packet_time",
        "sdp_sample_rate",
        "sdp_channels",
        "sdp_ts_refclk",
        "sdp_mediaclk",
        "sdp_source",
        "sdp_ttl",
    ] {
        assert_eq!(level(&s.verdicts, check), Level::Pass, "{check}");
    }
    for check in [
        "ptp_announce_interval",
        "ptp_sync_interval",
        "ptp_delay_responses",
        "ptp_leader_changes",
        "ptp_master_contested",
        "ptp_time_steps",
        "ptp_dscp",
    ] {
        assert_eq!(level(&p.verdicts, check), Level::Pass, "{check}");
    }
    assert!(report.worst <= Level::Info);
    assert!(report.descriptions_unmatched.is_empty());
}

#[test]
fn every_verdict_that_holds_a_bound_names_a_clause() {
    let (capture, _, _) = clean();
    let report = analyze(&capture, &[]);
    for (about, v) in report.verdicts() {
        // Only the TTL has no clause: none bounds it.
        assert!(!v.clauses.is_empty() || v.check == "ttl", "{about}: {v:?}");
    }
}

#[test]
fn the_report_reads_the_same_from_pcap_pcapng_and_json() {
    let (capture, _, _) = clean();
    let from_pcap = analyze(&capture, &[]);
    let from_pcapng =
        analyze_capture(&capture.pcapng(), &[], Options::default()).expect("a pcapng capture");
    assert_eq!(from_pcap, from_pcapng);
    let json = serde_json::to_string(&from_pcap).unwrap();
    let back: Report = serde_json::from_str(&json).unwrap();
    assert_eq!(back, from_pcap);
    let value: serde_json::Value = serde_json::from_str(&json).unwrap();
    assert_eq!(value["schema"], 1);
    assert_eq!(value["streams"][0]["frames_per_packet"], 48);
    assert_eq!(value["streams"][0]["sender_timing"], "strict");
    assert_eq!(value["streams"][0]["source"], "192.0.2.10");
    assert_eq!(value["ptp"][0]["delay_mechanism"], "end_to_end");
    let text = from_pcap.to_string();
    assert!(
        text.contains("stream 192.0.2.10 -> 239.69.1.1:5004 \"Test stream\""),
        "{text}"
    );
    assert!(text.contains("PTP domain 110"), "{text}");
    assert!(text.contains("AES67-2023 7.5"), "{text}");
}

#[test]
fn a_microsecond_pcap_reads_to_the_microsecond() {
    let (capture, _, _) = clean();
    let report = analyze_capture(&capture.pcap_with(0xa1b2_c3d4, 1), &[], Options::default())
        .expect("a capture");
    let m = &report.streams[0].measures;
    assert_eq!(m.packets, 4500);
    assert!((m.intervals.mean_ns - MS as f64).abs() < 1.0);
    assert_eq!(report.capture.first_ns, START);
}

#[test]
fn what_is_not_a_capture_or_breaks_off_is_an_error() {
    assert_eq!(
        analyze_capture(b"not a capture at all", &[], Options::default()),
        Err(CaptureError::NotACapture)
    );
    assert_eq!(
        analyze_capture(b"", &[], Options::default()),
        Err(CaptureError::NotACapture)
    );
    let (capture, _, _) = clean();
    let bytes = capture.pcap();
    let cut = &bytes[..bytes.len() - 7];
    assert!(matches!(
        analyze_capture(cut, &[], Options::default()),
        Err(CaptureError::Malformed(_))
    ));
    // A link type not read here: its frames are counted, nothing else.
    let report = analyze_capture(
        &capture.pcap_with(0xa1b2_3c4d, 147),
        &[],
        Options::default(),
    )
    .unwrap();
    assert_eq!(report.capture.unknown_link, report.capture.frames);
    assert!(report.streams.is_empty());
}

#[test]
fn a_description_that_differs_from_the_wire_fails_each_point() {
    let (capture, rtp, _) = clean();
    // Given by hand, it stands over the announcement in the capture.
    let mut info = rtp.info();
    info.payload_type = 98;
    info.channels = 8;
    info.frames_per_packet = 6;
    info.sample_rate = 96_000;
    info.ref_clock = RefClock::Ptp {
        grandmaster: clock(9),
        domain: DOMAIN,
    };
    info.media_clock_offset = None;
    info.source = Some(FOLLOWER_ADDRESS);
    info.ttl = 4;
    let sdp = info.to_sdp();
    let report = analyze(&capture, &[&sdp]);
    let s = &report.streams[0];
    assert_eq!(s.description.as_ref().unwrap().from, "given");
    for check in [
        "sdp_payload_type",
        "sdp_packet_time",
        "sdp_sample_rate",
        "sdp_channels",
        "sdp_mediaclk",
    ] {
        assert_eq!(level(&s.verdicts, check), Level::Fail, "{check}: {report}");
    }
    for check in ["sdp_ts_refclk", "sdp_source", "sdp_ttl"] {
        assert_eq!(level(&s.verdicts, check), Level::Warn, "{check}: {report}");
    }
    assert!(verdict(&s.verdicts, "sdp_sample_rate")
        .text
        .contains("48000.0 Hz"));
    assert_eq!(report.worst, Level::Fail);
}

#[test]
fn a_description_with_no_clock_lines_fails_them() {
    let (capture, rtp, _) = clean();
    let sdp: String = rtp
        .info()
        .to_sdp()
        .lines()
        .filter(|l| !l.starts_with("a=ts-refclk") && !l.starts_with("a=mediaclk"))
        .map(|l| format!("{l}\r\n"))
        .collect();
    let report = analyze(&capture, &[&sdp]);
    let s = &report.streams[0];
    assert_eq!(level(&s.verdicts, "sdp_ts_refclk"), Level::Fail);
    assert_eq!(level(&s.verdicts, "sdp_mediaclk"), Level::Fail);
}

#[test]
fn a_description_of_a_stream_not_in_the_capture_is_listed() {
    let (capture, rtp, _) = clean();
    let mut info = rtp.info();
    info.name = "Absent".into();
    info.destination = std::net::Ipv4Addr::new(239, 69, 9, 9);
    let report = analyze(&capture, &[&info.to_sdp()]);
    assert_eq!(report.descriptions_unmatched, vec!["Absent"]);
}

#[test]
fn loss_reordering_and_duplicates_are_counted_apart() {
    let mut capture = Capture::default();
    let rtp = Rtp::default();
    // Lost: 100, 101, 102 and 2000. Late by 2.5 packet times: 500. Twice: 700.
    rtp.run(&mut capture, START, 3000, |n| match n {
        100..=102 | 2000 => None,
        500 => Some(2_500_000),
        _ => Some(0),
    });
    rtp.put(&mut capture, 700, START + 700 * MS + 10_000);
    let report = analyze(&capture, &[&rtp.info().to_sdp()]);
    let q = &report.streams[0].measures.sequence;
    assert_eq!(
        (q.expected, q.lost, q.reordered, q.duplicates),
        (3000, 4, 1, 1)
    );
    assert_eq!((q.gaps, q.longest_gap, q.restarts), (3, 3, 0));
    assert_eq!(level(&report.streams[0].verdicts, "sequence"), Level::Fail);
    assert_eq!(report.streams[0].measures.packets, 2997);
}

#[test]
fn sender_timing_is_classed_by_the_delay_factor() {
    // Packets in bursts of 4 every 4 ms: 3 packet times of variation,
    // within AES67's 17 but over the 1 a sender should keep.
    let mut capture = Capture::default();
    let rtp = Rtp::default();
    rtp.run(&mut capture, START, 3000, |n| {
        Some(-i64::from(n % 4) * MS + i64::from(n % 4) * 1000)
    });
    let report = analyze(&capture, &[&rtp.info().to_sdp()]);
    let s = &report.streams[0];
    assert_eq!(s.sender_timing, Some(SenderTiming::Loose));
    assert_eq!(level(&s.verdicts, "sender_timing"), Level::Warn);
    let max = s.measures.ts_df.as_ref().unwrap().max_ns;
    assert!((2_990_000..=3_010_000).contains(&max), "{max}");

    // One packet 20 ms late: beyond the bound.
    let mut capture = Capture::default();
    rtp.run(&mut capture, START, 3000, |n| {
        Some(if n == 1500 { 20 * MS } else { 0 })
    });
    let report = analyze(&capture, &[&rtp.info().to_sdp()]);
    let s = &report.streams[0];
    assert_eq!(s.sender_timing, Some(SenderTiming::Beyond));
    assert_eq!(level(&s.verdicts, "sender_timing"), Level::Fail);
    assert!(verdict(&s.verdicts, "sender_timing")
        .text
        .contains("17.000 ms"));

    // At 125 µs the bound is 17 packet times, 2.125 ms: 3 ms late fails.
    let fast = Rtp {
        frames: 6,
        ..Rtp::default()
    };
    let mut capture = Capture::default();
    fast.run(&mut capture, START, 16_000, |n| {
        Some(if n == 9000 { 3 * MS } else { 0 })
    });
    let report = analyze(&capture, &[&fast.info().to_sdp()]);
    let s = &report.streams[0];
    assert_eq!(s.measures.packet_time_ns, Some(125_000));
    assert_eq!(s.sender_timing, Some(SenderTiming::Beyond));
    assert!(verdict(&s.verdicts, "sender_timing")
        .text
        .contains("2.125 ms"));
    assert_eq!(s.st2110_30_levels, vec!["B"]);
}

#[test]
fn the_interval_histogram_counts_every_interval() {
    let mut capture = Capture::default();
    let rtp = Rtp::default();
    rtp.run(&mut capture, START, 1000, |n| {
        Some(if n % 100 == 50 { 400_000 } else { 0 })
    });
    let report = analyze(&capture, &[&rtp.info().to_sdp()]);
    let h = &report.streams[0].measures.interval_histogram;
    assert_eq!(h.counts.iter().sum::<u64>(), 999);
    let at = |edge: i64| h.counts[h.edges_ns.iter().position(|e| *e == edge).unwrap()];
    // 10 late packets: each makes one interval of 1.4 ms and one of 0.6 ms.
    assert_eq!(at(1_500_000), 10);
    assert_eq!(at(750_000), 10);
    assert_eq!(at(1_000_000), 979);
}

#[test]
fn with_no_description_the_rate_and_format_come_from_the_wire() {
    let mut capture = Capture::default();
    let rtp = Rtp {
        channels: 8,
        ..Rtp::default()
    };
    rtp.run(&mut capture, START, 2000, |_| Some(0));
    let report = analyze(&capture, &[]);
    let s = &report.streams[0];
    assert!(s.description.is_none());
    assert_eq!(s.measures.sample_rate_from, RateFrom::Measured);
    assert_eq!(s.measures.sample_rate, Some(48_000));
    let guesses: Vec<(String, u32)> = s
        .format_guesses
        .iter()
        .map(|g| (g.encoding.clone(), g.channels))
        .collect();
    assert_eq!(
        guesses,
        vec![
            ("L16".to_string(), 12),
            ("L24".to_string(), 8),
            ("AM824".to_string(), 6)
        ]
    );
    assert_eq!(level(&s.verdicts, "sdp_missing"), Level::Info);
    // No PTP in the capture and nothing said of its clock: not measured.
    assert_eq!(level(&s.verdicts, "rtp_timestamp"), Level::NotMeasured);
    assert!(s.timestamp_latency.is_none());
    assert_eq!(s.sender_timing, Some(SenderTiming::Strict));
}

#[test]
fn the_capture_clock_can_stand_for_ptp_time_when_it_is_said_to_be_utc() {
    // Timestamps are PTP time: 37 s ahead of the capture's UTC clock.
    let mut capture = Capture::default();
    let rtp = Rtp {
        first_timestamp: Rtp::default().timestamp_at(START + 37 * SECOND),
        ..Rtp::default()
    };
    rtp.run(&mut capture, START + MS, 2000, |_| Some(0));
    let mut options = Options::default();
    options.capture_clock = CaptureClock::Utc;
    let report = analyze_capture(&capture.pcap(), &[&rtp.info().to_sdp()], options).unwrap();
    let s = &report.streams[0];
    assert_eq!(
        s.time_reference.as_ref().unwrap().kind,
        ReferenceKind::CaptureClockUtc
    );
    let latency = s.timestamp_latency.unwrap();
    assert!(
        (latency.mean_ns - 1_000_000.0).abs() < 21_000.0,
        "{latency:?}"
    );
    assert_eq!(level(&s.verdicts, "rtp_timestamp"), Level::Pass);
}

#[test]
fn timestamps_not_taken_from_the_reference_are_said_so() {
    let (mut capture, _, _) = clean();
    // A second stream whose timestamps began at a random value.
    let stray = Rtp {
        destination: std::net::Ipv4Addr::new(239, 69, 1, 2),
        ssrc: 0x0bad_c10c,
        first_timestamp: 123_456_789,
        ..Rtp::default()
    };
    stray.run(&mut capture, START + 100 * MS, 3000, |_| Some(0));
    let report = analyze(&capture, &[&stray.info().to_sdp()]);
    let s = report
        .streams
        .iter()
        .find(|s| s.measures.ssrc == 0x0bad_c10c)
        .unwrap();
    assert_eq!(level(&s.verdicts, "rtp_timestamp"), Level::Warn, "{report}");
}

#[test]
fn dscp_and_datagram_size_are_held_to_their_clauses() {
    let mut capture = Capture::default();
    // 64 channels of L24 at 1 ms: 9216 bytes of payload, far over a datagram.
    let rtp = Rtp {
        dscp: 0,
        channels: 11,
        ..Rtp::default()
    };
    rtp.run(&mut capture, START, 1000, |_| Some(0));
    let report = analyze(&capture, &[&rtp.info().to_sdp()]);
    let s = &report.streams[0];
    assert_eq!(level(&s.verdicts, "dscp"), Level::Warn);
    // 48 × 11 × 3 = 1584 bytes of payload: over both limits.
    assert_eq!(s.measures.udp_size_max, 1584 + 12 + 8);
    assert_eq!(level(&s.verdicts, "datagram_size"), Level::Fail);
}

#[test]
fn two_legs_of_one_stream_give_their_skew_and_what_came_on_neither() {
    let mut capture = Capture::default();
    let first = Rtp::default();
    let second = Rtp {
        source: std::net::Ipv4Addr::new(198, 51, 100, 10),
        destination: std::net::Ipv4Addr::new(239, 70, 1, 1),
        ..Rtp::default()
    };
    // The second leg is 2 ms behind. Packet 1000 is lost on the first
    // leg only, 1500 on the second only, 2000 on both.
    first.run(&mut capture, START, 3000, |n| {
        (n != 1000 && n != 2000).then_some(0)
    });
    second.run(&mut capture, START + 2 * MS, 3000, |n| {
        (n != 1500 && n != 2000).then_some(i64::from(n % 3) * 100_000)
    });
    let report = analyze(&capture, &[]);
    assert_eq!(report.streams.len(), 2);
    assert_eq!(report.redundant.len(), 1, "{report}");
    let r = &report.redundant[0];
    assert_eq!(r.ssrc, 0x1234_5678);
    assert_eq!(r.legs[0].destination, GROUP);
    assert_eq!(r.lost_on_both, 1);
    assert_eq!((r.skew.min_ns, r.skew.max_ns), (2 * MS, 2 * MS + 200_000));
    assert_eq!(r.path_differential_ns, 2_200_000);
    assert_eq!(r.receiver_class.as_deref(), Some("A"));
    assert_eq!(r.only_second, 1);
    assert!(r.matched >= 2980, "{r:?}");
    assert_eq!(level(&r.verdicts, "st2022_7_skew"), Level::Info);
    assert_eq!(level(&r.verdicts, "st2022_7_recovery"), Level::Fail);
    assert!(verdict(&r.verdicts, "st2022_7_skew")
        .text
        .contains("class A"));
}

#[test]
fn a_change_of_leader_is_seen_and_three_in_ten_minutes_is_thrashing() {
    let mut capture = Capture::default();
    let one = Leader::default();
    let two = Leader {
        port: port(2),
        address: std::net::Ipv4Addr::new(192, 0, 2, 2),
        grandmaster: clock(2),
        ..Leader::default()
    };
    one.run(&mut capture, START, 10 * SECOND);
    two.run(&mut capture, START + 10 * SECOND, 10 * SECOND);
    let report = analyze(&capture, &[]);
    let p = &report.ptp[0];
    assert_eq!(p.leader_change_count, 1);
    assert_eq!(p.leader_changes[0].port, format!("{}-1", clock(2)));
    assert_eq!(
        p.grandmaster.as_deref(),
        Some(clock(2).to_string().as_str())
    );
    assert_eq!(level(&p.verdicts, "ptp_leader_changes"), Level::Warn);
    assert_eq!(p.ports.len(), 2);

    one.run_numbered(&mut capture, START + 20 * SECOND, 10 * SECOND, 1000);
    two.run_numbered(&mut capture, START + 30 * SECOND, 10 * SECOND, 1000);
    let report = analyze(&capture, &[]);
    let p = &report.ptp[0];
    assert_eq!(p.leader_change_count, 3);
    assert_eq!(level(&p.verdicts, "ptp_leader_changes"), Level::Fail);
    assert!(verdict(&p.verdicts, "ptp_leader_changes")
        .text
        .contains("thrashing"));
}

#[test]
fn a_port_identity_used_from_two_addresses_is_contested() {
    let mut capture = Capture::default();
    let leader = Leader::default();
    leader.run(&mut capture, START, 5 * SECOND);
    let other = Leader {
        address: std::net::Ipv4Addr::new(192, 0, 2, 66),
        ..Leader::default()
    };
    other.announce(&mut capture, START + 2 * SECOND + MS, 500);
    let report = analyze(&capture, &[]);
    let p = &report.ptp[0];
    assert_eq!(level(&p.verdicts, "ptp_master_contested"), Level::Fail);
    assert_eq!(p.ports[0].addresses.len(), 2);
}

#[test]
fn a_step_of_the_leaders_time_is_seen_with_its_size() {
    let mut capture = Capture::default();
    let before = Leader::default();
    let after = Leader {
        // The leader's time jumps 5 ms forward: the capture clock is
        // now 5 ms behind it.
        capture_minus_ptp_ns: -5 * MS,
        ..Leader::default()
    };
    before.run(&mut capture, START, 5 * SECOND);
    after.run_numbered(&mut capture, START + 5 * SECOND, 5 * SECOND, 1000);
    let report = analyze(&capture, &[]);
    let p = &report.ptp[0];
    assert_eq!(p.time_step_count, 1);
    assert_eq!(p.time_steps[0].by_ns, 5 * MS);
    assert_eq!(level(&p.verdicts, "ptp_time_steps"), Level::Warn);
    assert_eq!(p.leader_change_count, 0);
}

#[test]
fn syncs_faster_than_stated_and_requests_unanswered_are_flagged() {
    let mut capture = Capture::default();
    let leader = Leader::default();
    for n in 0..20u16 {
        leader.announce(&mut capture, START + i64::from(n) * 2 * SECOND, n);
    }
    // States 8 a second (logSyncInterval -3), sends 16.
    for n in 0..(16 * 30u16) {
        leader.sync(&mut capture, START + i64::from(n) * 62_500_000, n);
    }
    for n in 0..20u16 {
        leader.delay(
            &mut capture,
            START + i64::from(n) * SECOND + 50 * MS,
            port(0x20),
            n,
            n % 4 != 0,
        );
    }
    let report = analyze(&capture, &[]);
    let p = &report.ptp[0];
    let ratio = p.ports[0].sync_rate_ratio_max.unwrap();
    assert!((ratio - 2.0).abs() < 0.05, "{ratio}");
    assert_eq!(level(&p.verdicts, "ptp_excess_traffic"), Level::Warn);
    assert_eq!(level(&p.verdicts, "ptp_sync_interval"), Level::Warn);
    assert_eq!(p.delay_requests_unanswered, 5);
    assert_eq!(level(&p.verdicts, "ptp_delay_responses"), Level::Warn);
}

#[test]
fn a_leader_with_st_2059_2s_values_is_guessed_as_that_profile() {
    let mut capture = Capture::default();
    let leader = Leader {
        domain: 127,
        log_announce: 0,
        log_sync: -3,
        dscp: 0,
        ..Leader::default()
    };
    leader.run(&mut capture, START, 5 * SECOND);
    let report = analyze(&capture, &[]);
    let p = &report.ptp[0];
    assert_eq!(p.domain, 127);
    assert!(p.profile.fits.contains(&"SMPTE ST 2059-2".to_string()));
    assert_eq!(p.profile.name, "SMPTE ST 2059-2", "{:?}", p.profile);
    assert_eq!(level(&p.verdicts, "ptp_dscp"), Level::Warn);
}

#[test]
fn syncs_alone_give_an_offset_that_holds_the_path_delay() {
    let mut capture = Capture::default();
    let leader = Leader {
        capture_minus_ptp_ns: -3 * MS,
        ..Leader::default()
    };
    for n in 0..40u16 {
        leader.sync(&mut capture, START + i64::from(n) * 125 * MS, n);
    }
    let report = analyze(&capture, &[]);
    let p = &report.ptp[0];
    assert_eq!(p.capture_minus_ptp_ns, Some(-3 * MS + 100_000));
    assert_eq!(p.path_delay_ns, None);
    assert_eq!(level(&p.verdicts, "ptp_path_delay"), Level::NotMeasured);
    assert_eq!(level(&p.verdicts, "ptp_leader"), Level::Warn);
}

#[test]
fn traffic_that_is_not_a_stream_is_counted_and_not_reported() {
    let mut capture = Capture::default();
    for n in 0..50 {
        // Starts with 0x80 like RTP, but nothing follows in order.
        let mut junk = vec![0x80, 0x61, (n * 37) as u8, (n * 91) as u8];
        junk.extend_from_slice(&[0; 40]);
        capture.udp(START + n * MS, SENDER, GROUP, 6000, 0, &junk);
        capture.udp(START + n * MS + 1, SENDER, GROUP, 7000, 0, b"hello");
    }
    let report = analyze(&capture, &[]);
    assert!(report.streams.is_empty(), "{report}");
    assert_eq!(report.capture.other_udp, 100);
    assert_eq!(report.capture.datagrams, 100);
    assert_eq!(report.worst, Level::NotMeasured);
}

#[test]
fn times_and_timestamps_at_the_ends_of_their_ranges_overflow_nothing() {
    use anyway_analyzer::{Analyzer, LinkType};
    let mut capture = Capture::default();
    let leader = Leader {
        capture_minus_ptp_ns: i64::MIN / 2,
        ..Leader::default()
    };
    leader.run(&mut capture, START, 3 * SECOND);
    Rtp::default().run(&mut capture, START, 100, |_| Some(0));
    let mut analyzer = Analyzer::new(Options::default());
    let times = [i64::MIN, -1, 0, i64::MAX, 5, i64::MAX - 1, i64::MIN + 1];
    let mut frames = capture.frames.clone();
    frames.sort_by_key(|(t, _)| *t);
    for (n, (_, frame)) in frames.iter().enumerate() {
        analyzer.frame(LinkType::Ethernet, times[n % times.len()], frame);
    }
    analyzer.unknown_link(i64::MAX);
    let report = analyzer.report();
    assert_eq!(report.capture.frames, frames.len() as u64 + 1);
    assert!(!report.to_string().is_empty());
}
