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
    // Cut off in its first packet: nothing to report.
    assert!(matches!(
        analyze_capture(&bytes[..40], &[], Options::default()),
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
        destination: std::net::Ipv4Addr::new(239, 69, 1, 2).into(),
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
        source: std::net::Ipv4Addr::new(198, 51, 100, 10).into(),
        destination: std::net::Ipv4Addr::new(239, 70, 1, 1).into(),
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
        address: std::net::Ipv4Addr::new(192, 0, 2, 2).into(),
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
        address: std::net::Ipv4Addr::new(192, 0, 2, 66).into(),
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
    // The mean is to be within 30 % of the stated interval: a "shall".
    assert_eq!(level(&p.verdicts, "ptp_sync_interval"), Level::Fail);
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

#[test]
fn a_stream_and_ptp_over_ipv6_are_measured_as_over_ipv4() {
    let mut capture = Capture::default();
    let leader = Leader {
        address: "2001:db8::1".parse().unwrap(),
        capture_minus_ptp_ns: 5 * MS,
        ..Leader::default()
    };
    leader.run(&mut capture, START, 5 * SECOND);
    let rtp = Rtp {
        source: "2001:db8::10".parse().unwrap(),
        destination: "ff3e::4501:1".parse().unwrap(),
        first_timestamp: Rtp::default().timestamp_at(START + 100 * MS - 5 * MS),
        ..Rtp::default()
    };
    rtp.run(&mut capture, START + 100 * MS, 4000, |n| {
        (n != 1000).then_some(2 * MS + 300_000)
    });
    let report = analyze(&capture, &[]);
    assert_eq!(report.capture.ipv6, report.capture.datagrams);
    assert_eq!(report.streams.len(), 1);
    let s = &report.streams[0];
    assert_eq!(s.measures.source, rtp.source);
    assert_eq!(s.measures.destination, rtp.destination);
    assert_eq!(s.measures.sequence.lost, 1);
    assert_eq!(s.measures.dscp[0].value, 34);
    assert_eq!(s.measures.packet_time_ns, Some(1_000_000));
    assert_eq!(s.sender_timing, Some(SenderTiming::Strict));
    assert_eq!(level(&s.verdicts, "sequence"), Level::Fail);
    let reference = s
        .time_reference
        .as_ref()
        .expect("the leader in the capture");
    assert_eq!(reference.kind, ReferenceKind::PtpInCapture);
    let p = &report.ptp[0];
    assert_eq!(p.domain, DOMAIN);
    assert_eq!(p.ports[0].addresses, vec![leader.address]);
    assert_eq!(p.path_delay_ns, Some(100_000));
    assert_eq!(p.capture_minus_ptp_ns, Some(5 * MS));
    let text = report.to_string();
    assert!(text.contains("2001:db8::10"), "{text}");
    let json = serde_json::to_string(&report).unwrap();
    let again: Report = serde_json::from_str(&json).unwrap();
    assert_eq!(again.streams[0].measures.source, rtp.source);
    assert_eq!(again.ptp[0].ports, p.ports);
}

#[test]
fn a_sender_that_stops_and_begins_again_is_measured_in_each_run() {
    // 3000 packets, 5 s of nothing, then 3000 more from a new sequence
    // number and a new timestamp base.
    let mut capture = Capture::default();
    let rtp = Rtp::default();
    rtp.run(&mut capture, START, 3000, |_| Some(0));
    let again = Rtp {
        first_sequence: 20_000,
        first_timestamp: 3_000_000_000,
        ..Rtp::default()
    };
    again.run(&mut capture, START + 8 * SECOND, 3000, |_| Some(0));
    let report = analyze(&capture, &[&rtp.info().to_sdp()]);
    assert_eq!(report.streams.len(), 1);
    let s = &report.streams[0];
    assert_eq!(s.measures.sequence.restarts, 1);
    assert_eq!(s.measures.sequence.lost, 0);
    assert_eq!(s.measures.discontinuities, 1);
    let hz = s.measures.measured_rate_hz.unwrap();
    assert!((hz - 48_000.0).abs() < 1.0, "{hz}");
    assert_eq!(level(&s.verdicts, "sdp_sample_rate"), Level::Pass);
    assert_eq!(s.sender_timing, Some(SenderTiming::Strict));
    assert_eq!(level(&s.verdicts, "sender_timing"), Level::Pass);
    assert!(
        s.measures.intervals.max_ns <= 1_000_000,
        "{:?}",
        s.measures.intervals
    );
    let v = verdict(&s.verdicts, "continuity");
    assert_eq!(v.level, Level::Warn);
    assert!(v.text.contains("1 time"), "{}", v.text);
}

#[test]
fn a_capture_clock_that_steps_does_not_fail_a_good_senders_timing() {
    for step in [-50 * MS, -2 * MS, 3 * SECOND] {
        let mut capture = Capture {
            as_put: true,
            ..Capture::default()
        };
        let rtp = Rtp::default();
        rtp.run(&mut capture, START, 6000, |n| {
            Some(if n >= 3000 { step } else { 0 })
        });
        let report = analyze(&capture, &[&rtp.info().to_sdp()]);
        let s = &report.streams[0];
        assert_eq!(s.measures.sequence.lost, 0, "step {step}");
        assert_eq!(s.measures.discontinuities, 1, "step {step}");
        assert_eq!(s.sender_timing, Some(SenderTiming::Strict), "step {step}");
        assert_eq!(level(&s.verdicts, "sender_timing"), Level::Pass);
        assert_eq!(level(&s.verdicts, "sdp_sample_rate"), Level::Pass);
        let hz = s.measures.measured_rate_hz.unwrap();
        assert!((hz - 48_000.0).abs() < 1.0, "step {step}: {hz}");
        assert_eq!(level(&s.verdicts, "continuity"), Level::Warn);
    }
    // A clean stream has none.
    let (capture, _, _) = clean();
    let report = analyze(&capture, &[]);
    let s = &report.streams[0];
    assert_eq!(s.measures.discontinuities, 0);
    assert_eq!(level(&s.verdicts, "continuity"), Level::Pass);
}

#[test]
fn a_long_loss_fails_as_loss_and_is_not_a_restart() {
    let mut capture = Capture::default();
    let rtp = Rtp::default();
    rtp.run(&mut capture, START, 10_000, |n| {
        (!(2000..5500).contains(&n)).then_some(0)
    });
    let report = analyze(&capture, &[&rtp.info().to_sdp()]);
    let s = &report.streams[0];
    assert_eq!(s.measures.sequence.lost, 3500);
    assert_eq!(s.measures.sequence.restarts, 0);
    assert_eq!(level(&s.verdicts, "sequence"), Level::Fail);
    assert_eq!(level(&s.verdicts, "sdp_sample_rate"), Level::Pass);
}

#[test]
fn forty_eight_samples_at_44_1_khz_is_the_required_packet_time() {
    let mut capture = Capture::default();
    let rtp = Rtp {
        rate: 44_100,
        ..Rtp::default()
    };
    rtp.run(&mut capture, START, 2000, |_| Some(0));
    let report = analyze(&capture, &[&rtp.info().to_sdp()]);
    let v = verdict(&report.streams[0].verdicts, "packet_time");
    assert!(v.text.contains("7.2.1"), "{}", v.text);
    assert!(v.text.contains("1.088 ms"), "{}", v.text);
    let slow = Rtp {
        frames: 192,
        channels: 1,
        ..Rtp::default()
    };
    let mut capture = Capture::default();
    slow.run(&mut capture, START, 500, |_| Some(0));
    let report = analyze(&capture, &[&slow.info().to_sdp()]);
    let v = verdict(&report.streams[0].verdicts, "packet_time");
    assert!(v.text.contains("7.2.2"), "{}", v.text);
}

#[test]
fn nine_intervals_in_ten_are_to_be_within_30_percent_of_the_stated_one() {
    // Announces stated every 2 s whose mean is 2 s, but one interval in
    // five is 1 s and the next 3 s: 60 % are within 30 %.
    let mut capture = Capture::default();
    let leader = Leader::default();
    let mut at = START;
    for n in 0..60u16 {
        leader.announce(&mut capture, at, n);
        at += match n % 5 {
            0 => SECOND,
            1 => 3 * SECOND,
            _ => 2 * SECOND,
        };
    }
    for n in 0..(8 * 120u16) {
        leader.sync(&mut capture, START + i64::from(n) * 125 * MS, n);
    }
    let report = analyze(&capture, &[]);
    let p = &report.ptp[0];
    let v = verdict(&p.verdicts, "ptp_announce_interval");
    assert_eq!(v.level, Level::Fail, "{}", v.text);
    assert!(v.text.contains("59 % of 59 intervals"), "{}", v.text);
    assert_eq!(level(&p.verdicts, "ptp_sync_interval"), Level::Pass);
    assert_eq!(
        verdict(&p.verdicts, "ptp_excess_traffic").clauses,
        vec!["IEEE 1588-2019 9.5.9.2"]
    );
}

#[test]
fn a_payload_over_aes67s_1440_bytes_fails_within_the_udp_limit() {
    // 241 frames of 2 channels of L24: 1446 bytes of payload, in a
    // stream whose description allows the Extended UDP Size Limit, so
    // that only AES67's limit on the payload is passed.
    let mut capture = Capture::default();
    let rtp = Rtp {
        frames: 241,
        ..Rtp::default()
    };
    rtp.run(&mut capture, START, 300, |_| Some(0));
    let sdp = format!("{}a=fmtp:97 MAXUDP=8960\r\n", rtp.info().to_sdp());
    let report = analyze(&capture, &[&sdp]);
    let s = &report.streams[0];
    assert_eq!(s.measures.udp_size_max, 1446 + 12 + 8);
    let v = verdict(&s.verdicts, "datagram_size");
    assert!(v.text.contains("limit 8960"), "{}", v.text);
    assert_eq!(v.level, Level::Fail, "{}", v.text);
}

#[test]
fn a_capture_clock_that_drifts_does_not_bend_the_path_delay() {
    // The capture clock runs 50 ppm fast against the leader for 60 s:
    // 3 ms by the end. The path is 100 us each way throughout.
    let mut capture = Capture::default();
    let leader = Leader::default();
    let drift = |at: i64| (at - START) / 20_000;
    let mut n = 0u16;
    let mut at = START;
    while at < START + 60 * SECOND {
        let here = Leader {
            capture_minus_ptp_ns: drift(at),
            ..leader.clone()
        };
        if n.is_multiple_of(16) {
            here.announce(&mut capture, at, n / 16);
        }
        here.sync(&mut capture, at + 10 * MS, n);
        if n % 8 == 4 {
            here.delay(&mut capture, at + 50 * MS, port(0x20), n / 8, true);
        }
        n += 1;
        at += 125 * MS;
    }
    let report = analyze(&capture, &[]);
    let p = &report.ptp[0];
    let path = p.path_delay_ns.expect("Delay_Resps were seen");
    assert!((path - 100_000).abs() <= 2_000, "{path}");
    // The offset given is the newest: what the capture clock is ahead by
    // at the end.
    let offset = p.capture_minus_ptp_ns.unwrap();
    assert!((offset - 3_000_000).abs() <= 60_000, "{offset}");
}

#[test]
fn streams_that_share_an_ssrc_are_a_pair_only_when_their_packets_are_the_same() {
    let second_group: std::net::IpAddr = std::net::Ipv4Addr::new(239, 70, 1, 1).into();
    // One device, one SSRC for both of its streams, the timestamps of
    // both from the same clock, each with its own sequence numbers.
    let mut capture = Capture::default();
    let one = Rtp::default();
    let other = Rtp {
        destination: second_group,
        first_sequence: 30_000,
        ..Rtp::default()
    };
    one.run(&mut capture, START, 3000, |_| Some(0));
    other.run(&mut capture, START, 3000, |_| Some(150_000));
    let report = analyze(&capture, &[]);
    assert_eq!(report.streams.len(), 2);
    assert!(report.redundant.is_empty(), "{:?}", report.redundant);
    assert_ne!(report.worst, Level::Fail, "{report}");

    // The same headers, but other audio: two streams, not one sent twice.
    let mut capture = Capture::default();
    let other = Rtp {
        destination: second_group,
        fill: 0x55,
        ..Rtp::default()
    };
    one.run(&mut capture, START, 3000, |_| Some(0));
    other.run(&mut capture, START, 3000, |_| Some(150_000));
    let report = analyze(&capture, &[]);
    assert!(report.redundant.is_empty(), "{:?}", report.redundant);

    // One stream sent twice, the second leg 200 ms behind the first:
    // further apart than the packets kept of a stream that is alone.
    let mut capture = Capture::default();
    let leg = Rtp {
        destination: second_group,
        ..Rtp::default()
    };
    one.run(&mut capture, START, 3000, |_| Some(0));
    leg.run(&mut capture, START, 3000, |_| Some(200 * MS));
    let report = analyze(&capture, &[]);
    assert_eq!(report.redundant.len(), 1);
    let r = &report.redundant[0];
    assert_eq!(r.receiver_class.as_deref(), Some("C"));
    assert!(r.matched >= 2500, "{r:?}");
    assert_eq!(r.skew.min_ns, 200 * MS);
}

#[test]
fn junk_on_ten_thousand_ports_does_not_hide_a_stream_and_is_said() {
    // Datagrams that read as RTP to 10 000 ports, two to each, and a
    // real stream that begins when 5000 of those flows have been seen.
    let mut capture = Capture::default();
    for n in 0..10_000i64 {
        for k in 0..2i64 {
            let mut junk = vec![0x80, 0x61, (n * 37 + k * 91) as u8, (n * 11) as u8];
            junk.extend_from_slice(&[n as u8; 40]);
            capture.udp(
                START + n * 200_000 + k,
                SENDER,
                GROUP,
                10_000 + n as u16,
                0,
                &junk,
            );
        }
    }
    let rtp = Rtp::default();
    rtp.run(&mut capture, START + SECOND, 1000, |_| Some(50_000));
    let report = analyze(&capture, &[]);
    assert_eq!(report.streams.len(), 1, "{report}");
    let s = &report.streams[0];
    assert_eq!(s.measures.packets, 1000);
    assert_eq!(s.measures.sequence.lost, 0);
    assert_eq!(s.sender_timing, Some(SenderTiming::Strict));
    assert_eq!(report.capture.rtp, 1000);
    assert_eq!(report.capture.other_udp, 20_000);
    assert_eq!(report.capture.flows_not_followed, 0);
    assert!(
        report.capture.flows_evicted >= 10_000 - 4096,
        "{:?}",
        report.capture
    );
    let text = report.to_string();
    assert!(
        text.contains("flows that showed no stream were dropped"),
        "{text}"
    );
}

#[test]
fn a_capture_that_breaks_off_is_reported_as_far_as_it_goes_with_a_note() {
    let (capture, _, _) = clean();
    let whole = analyze(&capture, &[]);
    assert!(!whole.capture.cut_short);
    assert!(!whole.to_string().contains("breaks off"));
    for bytes in [capture.pcap(), capture.pcapng()] {
        let cut = &bytes[..bytes.len() - 7];
        let report = analyze_capture(cut, &[], Options::default()).expect("what came before");
        assert!(report.capture.cut_short);
        assert_eq!(report.capture.frames, whole.capture.frames - 1);
        assert_eq!(report.streams.len(), 1);
        assert!(report.to_string().contains("breaks off"), "{report}");
    }
}

#[test]
fn a_snap_length_of_0_and_times_in_binary_fractions_are_read() {
    let (capture, _, _) = clean();
    let whole = analyze(&capture, &[]);
    // pcap: a snap length of 0, which some writers give for "no limit".
    let mut bytes = capture.pcap();
    bytes[16..20].copy_from_slice(&[0; 4]);
    let report = analyze_capture(&bytes, &[], Options::default()).expect("a capture");
    assert_eq!(report.capture.frames, whole.capture.frames);
    assert_eq!(report.capture.truncated, 0);
    assert_eq!(report.streams.len(), 1);
    // pcapng: if_tsresol with its top bit set is a power of 2, here
    // 2^-29 s. The counts written as nanoseconds then mean that many
    // 2^-29 s.
    let mut bytes = capture.pcapng();
    let option = [9u8, 0, 1, 0, 9, 0, 0, 0];
    let at = bytes
        .windows(8)
        .position(|w| w == option)
        .expect("the if_tsresol option");
    bytes[at + 4] = 0x80 | 29;
    let report = analyze_capture(&bytes, &[], Options::default()).expect("a capture");
    let expected = ((i128::from(START) * 1_000_000_000) >> 29) as i64;
    assert!(
        (report.capture.first_ns - expected).abs() <= 2,
        "{} against {expected}",
        report.capture.first_ns
    );
    assert_eq!(report.capture.frames, whole.capture.frames);
    // Finer than a nanosecond is not read, and the error says so.
    bytes[at + 4] = 0x80 | 30;
    match analyze_capture(&bytes, &[], Options::default()) {
        Err(CaptureError::Malformed(why)) => assert!(why.contains("if_tsresol"), "{why}"),
        other => panic!("{other:?}"),
    }
}

#[test]
fn a_bound_that_is_this_tools_own_is_labelled_so() {
    let (capture, _, _) = clean();
    let report = analyze(&capture, &[]);
    let own: Vec<&str> = report
        .verdicts()
        .into_iter()
        .filter(|(_, v)| v.own_bound)
        .map(|(_, v)| v.check.as_str())
        .collect();
    for check in [
        "sequence",
        "continuity",
        "rtp_timestamp",
        "sdp_sample_rate",
        "ttl",
        "ptp_excess_traffic",
        "ptp_delay_responses",
        "ptp_leader_changes",
        "ptp_master_contested",
        "ptp_time_steps",
    ] {
        assert!(own.contains(&check), "{check} among {own:?}");
    }
    for check in [
        "sender_timing",
        "datagram_size",
        "dscp",
        "ptp_sync_interval",
    ] {
        assert!(!own.contains(&check), "{check}");
    }
    let text = report.to_string();
    assert!(text.contains("this tool's own bound"), "{text}");
    let json = serde_json::to_value(&report).unwrap();
    assert_eq!(json["streams"][0]["verdicts"][0]["own_bound"], true);
}

#[test]
fn the_timestamps_are_held_against_the_domain_the_description_names_and_no_other() {
    use anyway_stream_proto::sdp::StreamInfo;
    // Domain 110 with a capture clock 5 ms ahead, domain 111 (fewer
    // Syncs) with one 50 ms ahead. The stream's timestamps are domain
    // 111's time.
    let mut capture = Capture::default();
    let main = Leader {
        capture_minus_ptp_ns: 5 * MS,
        ..Leader::default()
    };
    let other = Leader {
        port: port(2),
        address: std::net::Ipv4Addr::new(192, 0, 2, 2).into(),
        grandmaster: clock(2),
        domain: 111,
        log_sync: -1,
        capture_minus_ptp_ns: 50 * MS,
        ..Leader::default()
    };
    main.run(&mut capture, START, 5 * SECOND);
    other.run(&mut capture, START, 5 * SECOND);
    let rtp = Rtp {
        first_timestamp: Rtp::default().timestamp_at(START + 100 * MS - 50 * MS),
        ..Rtp::default()
    };
    rtp.run(&mut capture, START + 100 * MS, 4000, |_| Some(2 * MS));
    let named = |domain: u8| -> String {
        StreamInfo {
            ref_clock: RefClock::Ptp {
                grandmaster: clock(2),
                domain,
            },
            ..rtp.info()
        }
        .to_sdp()
    };
    let report = analyze(&capture, &[&named(111)]);
    let s = &report.streams[0];
    let reference = s.time_reference.as_ref().unwrap();
    assert_eq!(reference.domain, Some(111));
    assert!(!reference.domain_assumed);
    let latency = s.timestamp_latency.unwrap();
    assert!((latency.mean_ns - 2.0e6).abs() < 1_000.0, "{latency:?}");
    assert_eq!(level(&s.verdicts, "rtp_timestamp"), Level::Pass);

    // A domain that is not in the capture: not held against another's.
    let report = analyze(&capture, &[&named(112)]);
    let s = &report.streams[0];
    assert!(s.time_reference.is_none(), "{:?}", s.time_reference);
    let v = verdict(&s.verdicts, "rtp_timestamp");
    assert_eq!(v.level, Level::NotMeasured);
    assert!(v.text.contains("domain 112"), "{}", v.text);

    // No description: the domain with the most Syncs, and said so.
    let report = analyze(&capture, &[]);
    let s = &report.streams[0];
    let reference = s.time_reference.as_ref().unwrap();
    assert_eq!(reference.domain, Some(110));
    assert!(reference.domain_assumed);
    assert!(verdict(&s.verdicts, "rtp_timestamp")
        .text
        .contains("the domain with the most Syncs"));
}

#[test]
fn sender_timing_does_not_pass_on_less_than_a_whole_period() {
    let mut capture = Capture::default();
    let rtp = Rtp::default();
    rtp.run(&mut capture, START, 600, |_| Some(0));
    let report = analyze(&capture, &[&rtp.info().to_sdp()]);
    let s = &report.streams[0];
    assert_eq!(s.sender_timing, Some(SenderTiming::Strict));
    let v = verdict(&s.verdicts, "sender_timing");
    assert_eq!(v.level, Level::Info, "{}", v.text);
    assert!(v.text.contains("less than one whole period"), "{}", v.text);
    // A fault shows however short the capture.
    let mut capture = Capture::default();
    rtp.run(&mut capture, START, 600, |n| {
        Some(if n == 300 { 20 * MS } else { 0 })
    });
    let report = analyze(&capture, &[&rtp.info().to_sdp()]);
    assert_eq!(
        level(&report.streams[0].verdicts, "sender_timing"),
        Level::Fail
    );
}

#[test]
fn descriptions_that_do_not_read_or_have_no_room_are_said() {
    let (mut capture, rtp, _) = clean();
    // A SAP announcement whose payload is not a session description.
    announce(
        &mut capture,
        START + 30 * MS,
        rtp.source,
        "v=0\r\nnot a description\r\n",
    );
    let report =
        analyze_capture(&capture.pcap(), &["neither is this"], Options::default()).unwrap();
    assert_eq!(report.capture.descriptions_unread, 2);
    assert_eq!(report.capture.descriptions_dropped, 0);
    let text = report.to_string();
    assert!(
        text.contains("2 session description(s) did not read"),
        "{text}"
    );

    // 4200 descriptions of as many streams: 4096 are kept.
    let mut analyzer = anyway_analyzer::Analyzer::new(Options::default());
    for n in 0..4200u32 {
        let mut info = rtp.info();
        info.destination = std::net::Ipv4Addr::new(239, 80, (n >> 8) as u8, n as u8);
        analyzer.describe(&info.to_sdp()).unwrap();
    }
    let report = analyzer.report();
    assert_eq!(report.capture.descriptions_dropped, 104);
    assert!(report
        .to_string()
        .contains("104 session description(s) were left out"));
}
