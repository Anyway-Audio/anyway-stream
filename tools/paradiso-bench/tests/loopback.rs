// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! Both roles in one process, on loopback: a listener on a thread and a
//! runner, running a shortened `quick` plan (3 s a stream), once clean,
//! once with each fault injected into what the runner sends, once with a
//! second sender on the listener's group, and interrupted on each side.
//!
//! Built only with the `test-hooks` feature, ignored by default, and each
//! test does nothing unless `PARADISO_PTP_TESTS=1`, as the library's
//! `tests/ptp_master.rs`:
//!
//! `PARADISO_PTP_TESTS=1 cargo test -p paradiso-bench --features test-hooks --test loopback -- --ignored --nocapture`
//!
//! PTP runs through the library's test hook: loopback only (it refuses
//! any other interface), high ports and a group of the test's own, and a
//! multicast time to live of 0. The listener is allowed to serve, as on a
//! LAN with no master, and becomes the clock of last resort; the runner
//! follows only, and follows it. (With both allowed, the one that served
//! first and then yielded was seen, under heavy load, not to lock again
//! within 30 s: a matter for the library's PTP, not this tool.) The streams are sent with the multicast
//! interface pinned to 127.0.0.1, so they stay on this machine; the
//! control channel is TCP on 127.0.0.1, and SAP is listened to on
//! 127.0.0.1 only. The second sender is bound to 127.0.0.2 with a
//! multicast time to live of 0 (skipped where loopback has no second
//! address). Nothing leaves the machine.

use std::net::{Ipv4Addr, SocketAddrV4};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;
use std::time::Instant;

use paradiso::net::LinkKind;
use paradiso::ptp_service::TestNetwork;

use paradiso_bench::clock;
use paradiso_bench::heard::SapListener;
use paradiso_bench::listen::{self, ListenConfig, SessionEnd};
use paradiso_bench::plan::{PlanKind, PlanOptions};
use paradiso_bench::report::{Outcome, Report, StepReport};
use paradiso_bench::run::{self, RunConfig};
use paradiso_bench::stream::Faults;
use paradiso_bench::subnet::PeerRule;
use paradiso_bench::wire::is_send_group;

/// Long enough past the PTP step (about 9 s here) that the first stream
/// waits for it, short enough for a test.
const SAP_WAIT: Duration = Duration::from_secs(12);

fn enabled() -> bool {
    let on = std::env::var("PARADISO_PTP_TESTS").is_ok_and(|v| v == "1");
    if !on {
        eprintln!("skipped: set PARADISO_PTP_TESTS=1 to run");
    }
    on
}

/// Which side a test interrupts, as Ctrl-C would, 1.5 s into the first
/// stream's sending.
#[derive(Clone, Copy, PartialEq)]
enum Interrupt {
    None,
    Runner,
    Listener,
}

/// What a run came to: the report, the listener's end, and the groups the
/// runner heard announced.
struct Ran {
    report: Report,
    end: SessionEnd,
    heard: Vec<Ipv4Addr>,
}

/// Runs the plan with a listener on loopback; PTP on ports from `base`.
fn bench(base: u16, control_port: u16, faults: Faults) -> (Report, SessionEnd) {
    let ran = bench_with(
        base,
        control_port,
        faults,
        Faults::default(),
        Interrupt::None,
    );
    (ran.report, ran.end)
}

fn bench_interrupted(
    base: u16,
    control_port: u16,
    faults: Faults,
    interrupt: Interrupt,
) -> (Report, SessionEnd) {
    let ran = bench_with(base, control_port, faults, Faults::default(), interrupt);
    (ran.report, ran.end)
}

/// How far behind the PTP clock both sides' players read in these tests:
/// 40 ms, not the 10 ms of a real run. A shared CI runner can take the
/// processor from a sending thread for several milliseconds even with
/// real-time scheduling (a hypervisor does not ask); at 10 ms a stall of
/// about 5 ms plays a frame or two of silence, and the clean direction of
/// a test fails for the runner, not for the code. At 40 ms only a stall
/// of over 30 ms does. Real runs keep 10 ms and fail on any silence; so
/// do these, on any silence a lost or wrong packet makes.
const TEST_LINK_OFFSET_FRAMES: u32 = 1_920;

fn bench_with(
    base: u16,
    control_port: u16,
    mut faults: Faults,
    mut listener_faults: Faults,
    interrupt: Interrupt,
) -> Ran {
    for faults in [&mut faults, &mut listener_faults] {
        faults
            .link_offset_frames
            .get_or_insert(TEST_LINK_OFFSET_FRAMES);
    }
    let network = TestNetwork {
        group: Ipv4Addr::new(239, 255, 81, (base % 200) as u8),
        event_port: base,
        general_port: base + 1,
        // Loopback reads `Unknown`, which serving refuses: the test says
        // it is wired, as the library's own PTP tests do.
        link: Some(LinkKind::Wired),
    };
    let interface = Ipv4Addr::LOCALHOST;
    let (runner_stop, listener_stop) = (
        Arc::new(AtomicBool::new(false)),
        Arc::new(AtomicBool::new(false)),
    );
    let target = match interrupt {
        Interrupt::None => None,
        Interrupt::Runner => Some(runner_stop.clone()),
        Interrupt::Listener => Some(listener_stop.clone()),
    };
    let fired = Arc::new(AtomicBool::new(false));
    let say = Arc::new({
        move |line: &str| {
            eprintln!("{line}");
            let first = line.contains("under way") && !fired.swap(true, Ordering::Relaxed);
            if let (Some(stop), true) = (&target, first) {
                let stop = stop.clone();
                std::thread::spawn(move || {
                    std::thread::sleep(Duration::from_millis(1_500));
                    stop.store(true, Ordering::Relaxed);
                });
            }
        }
    });
    let peers = PeerRule::for_interface(interface, false).unwrap();
    let (listener_sap, runner_sap) = (
        SapListener::start(interface).unwrap(),
        SapListener::start(interface).unwrap(),
    );
    let listener = ListenConfig {
        interface,
        port: control_port,
        token: Some("loopback-token".into()),
        allow_serve: true,
        starter: clock::test_starter(network),
        stop: listener_stop,
        once: true,
        max_session: listen::session_limit(None, true).unwrap(),
        pause: listen::PAUSE,
        peers,
        heard: listener_sap.heard.clone(),
        say: say.clone(),
        faults: listener_faults,
    };
    let listening = std::thread::spawn(move || listen::listen(&listener));
    std::thread::sleep(Duration::from_millis(300));
    let runner = RunConfig {
        interface,
        peer: SocketAddrV4::new(interface, control_port),
        plan: PlanKind::Quick,
        options: PlanOptions {
            stream_seconds: Some(3),
            ..PlanOptions::default()
        },
        token: Some("loopback-token".into()),
        allow_serve: false,
        starter: clock::test_starter(network),
        stop: runner_stop,
        peers,
        heard: runner_sap.heard.clone(),
        sap_wait: SAP_WAIT,
        say,
        faults,
    };
    let report = run::run(&runner);
    println!("{}", report.text());
    // Where real-time scheduling is given (CI sets this), a stream sent
    // without it is a broken setup, not a result: a sending thread
    // refused it stalled 4.3 ms once and its stream played silence.
    if std::env::var("PARADISO_EXPECT_REALTIME").is_ok_and(|v| v == "1") {
        for step in &report.steps {
            assert_ne!(
                step.sender_realtime,
                Some(false),
                "{}: its sending thread was refused real-time scheduling",
                step.key
            );
        }
    }
    let end = listening
        .join()
        .unwrap()
        .expect("the listener ran")
        .expect("a session ended");
    Ran {
        report,
        end,
        heard: runner_sap.heard.groups(),
    }
}

fn step<'a>(report: &'a Report, key: &str) -> &'a StepReport {
    report
        .steps
        .iter()
        .find(|s| s.key == key)
        .unwrap_or_else(|| panic!("no step {key}"))
}

fn figure(step: &StepReport, key: &str) -> String {
    step.figures
        .iter()
        .find(|f| f.key == key)
        .unwrap_or_else(|| panic!("no figure {key} in {}", step.name))
        .value
        .clone()
}

fn number(step: &StepReport, key: &str) -> u64 {
    figure(step, key)
        .parse()
        .unwrap_or_else(|_| panic!("{key} is not a number"))
}

#[test]
#[ignore = "PTP and streams on loopback; set PARADISO_PTP_TESTS=1 and pass --ignored"]
fn a_quick_plan_on_loopback_passes_with_every_sample_exact() {
    if !enabled() {
        return;
    }
    let Ran { report, end, heard } = bench_with(
        42_110,
        47_167,
        Faults::default(),
        Faults::default(),
        Interrupt::None,
    );
    assert_eq!(report.outcome(), Outcome::Pass, "{}", report.text());
    // Each stream's group was picked only after both sides had listened to
    // SAP for the whole wait (whether or not a "Waiting" line was printed:
    // it is not when the listeners had already listened long enough), and
    // SAP was heard: at least the streams of this run, announced on
    // loopback.
    for key in ["stream_a_to_b_2ch", "stream_b_to_a_2ch"] {
        let listened: f64 = figure(step(&report, key), "sap_listened_s")
            .parse()
            .expect("sap_listened_s is a number");
        assert!(listened >= SAP_WAIT.as_secs_f64(), "{key}: {listened}");
    }
    assert!(heard.iter().any(|g| is_send_group(*g)), "{heard:?}");
    for key in ["stream_a_to_b_2ch", "stream_b_to_a_2ch"] {
        let s = step(&report, key);
        let expected = number(s, "frames_expected");
        // 3 s of 48 kHz, to the packet.
        assert!((142_000..=146_000).contains(&expected), "{key}: {expected}");
        assert_eq!(number(s, "frames_correct"), expected, "{key}");
        assert_eq!(number(s, "frames_wrong"), 0, "{key}");
        assert_eq!(number(s, "frames_missing"), 0, "{key}");
        assert_eq!(number(s, "packets_sent"), expected / 48, "{key}");
        assert_eq!(number(s, "packets_received"), expected / 48, "{key}");
        assert_eq!(figure(s, "played_silence_ms"), "0.0", "{key}");
        assert_eq!(figure(s, "timing"), "ptp", "{key}");
        assert_eq!(number(s, "foreign_packets"), 0, "{key}");
        // Each side's PTP events during the stream are reported.
        figure(s, "a_ptp_events");
        figure(s, "b_ptp_events");
    }
    let ptp = step(&report, "ptp");
    assert_eq!(figure(ptp, "a_grandmaster"), figure(ptp, "b_grandmaster"));
    // B took over as the clock of last resort; A followed it.
    assert!(figure(ptp, "b_ptp_events").contains("took over"));
    assert!(figure(ptp, "a_ptp_events").contains("followed a master"));
    assert!(figure(ptp, "a_ptp_events").contains("locked"));
    // Each side's receiver counters are in the report: A followed B, so it
    // received and heard announces; B received A's delay requests (and its
    // own messages, looped back). On loopback nothing is off-link or of
    // another domain, and nothing was refused.
    for side in ["a", "b"] {
        assert!(number(ptp, &format!("{side}_ptp_received")) > 0, "{side}");
        assert_eq!(number(ptp, &format!("{side}_ptp_off_link")), 0, "{side}");
        assert_eq!(
            number(ptp, &format!("{side}_ptp_other_discards")),
            0,
            "{side}"
        );
        assert_eq!(
            figure(ptp, &format!("{side}_ptp_last_refusal")),
            "none",
            "{side}"
        );
        figure(ptp, &format!("{side}_ptp_unchecked"));
    }
    assert!(number(ptp, "a_ptp_announces") > 0);
    // Each datagram is counted once: received is the sum of where each
    // went (a live snapshot may be ahead by what was in flight, at most
    // one per receiving thread).
    for side in ["a", "b"] {
        let n = |key: &str| number(ptp, &format!("{side}_{key}"));
        let sum = n("ptp_off_link") + n("ptp_other_discards") + n("ptp_accepted");
        let received = n("ptp_received");
        assert!(
            received >= sum && received - sum <= 2,
            "{side}: received {received}, accounted for {sum}"
        );
        // Our own Announces are not counted as heard from others.
        assert!(n("ptp_accepted") >= n("ptp_announces") + n("ptp_own_announces"));
        // Arrival and expected interface index agree on loopback. Where
        // the system does not say a datagram's arrival interface (Windows
        // here), there is no arrival index, and what is let through is
        // counted as unchecked instead.
        let arrival = figure(ptp, &format!("{side}_ptp_arrival_ifindex"));
        if arrival == "n/a" {
            assert!(
                n("ptp_unchecked") > 0,
                "{side}: no arrival index, none unchecked"
            );
        } else {
            assert_eq!(
                arrival,
                figure(ptp, &format!("{side}_ptp_expected_ifindex")),
                "{side}"
            );
        }
    }
    // A followed B: it heard Syncs and measured them; B served, and heard
    // its own Announces back without counting them as another clock's.
    assert!(number(ptp, "a_ptp_syncs") > 0);
    assert!(number(ptp, "a_ptp_follower_syncs") > 0);
    assert_eq!(figure(ptp, "a_ptp_follower_state"), "locked");
    assert_eq!(figure(ptp, "a_ptp_follower_master"), "yes");
    assert!(number(ptp, "b_ptp_own_announces") > 0);
    assert_eq!(number(ptp, "b_ptp_announces"), 0);
    // The listener's own PTP figures carry the same counters.
    let own = end.ptp.as_ref().expect("the listener's own PTP figures");
    assert!(own.rx_received > 0 && own.rx_own_announces > 0, "{own:?}");
    assert_eq!(own.rx_off_link, 0, "{own:?}");
    // The listener printed the same report, and its own view passed.
    assert!(end.passed(), "{end:?}");
    assert_eq!(end.report.join("\n") + "\n", report.text());
}

#[test]
#[ignore = "PTP and streams on loopback; set PARADISO_PTP_TESTS=1 and pass --ignored"]
fn a_dropped_packet_on_the_senders_side_is_counted_lost_and_fails() {
    if !enabled() {
        return;
    }
    let faults = Faults {
        drop_one_in: Some(500),
        ..Faults::default()
    };
    let (report, end) = bench(42_120, 47_168, faults);
    assert_eq!(report.outcome(), Outcome::Fail, "{}", report.text());
    let s = step(&report, "stream_a_to_b_2ch");
    assert_eq!(s.outcome, Outcome::Fail);
    let sent = number(s, "packets_sent");
    // One in 500, the 250th of each 500: 6 in 3 s of 3,000 packets.
    let dropped = (sent + 250) / 500;
    assert!(dropped >= 5, "{sent} sent");
    assert_eq!(number(s, "packets_lost"), dropped, "{}", report.text());
    assert_eq!(number(s, "packets_received"), sent - dropped);
    assert_eq!(number(s, "frames_missing"), dropped * 48);
    assert_eq!(number(s, "missing_gaps"), dropped);
    assert_eq!(number(s, "frames_wrong"), 0);
    assert_eq!(
        number(s, "frames_correct") + dropped * 48,
        number(s, "frames_expected")
    );
    // A player would have played each as a millisecond of silence, the
    // packets missing.
    assert_eq!(
        figure(s, "played_silence_missing_ms"),
        format!("{:.1}", dropped as f64)
    );
    assert!(s.reasons.iter().any(|r| r.contains("were not received")));
    assert!(s.reasons.iter().any(|r| r.contains("packets missing")));
    // The counts of the two ends agree: the network lost them.
    assert!(
        !s.reasons.iter().any(|r| r.contains("do not agree")),
        "{:?}",
        s.reasons
    );
    // The other way was clean. Its figures, in frames, if not: on CI
    // once it failed on a silence of under 0.05 ms (a frame or two) that
    // the text could not name.
    assert_eq!(
        step(&report, "stream_b_to_a_2ch").outcome,
        Outcome::Pass,
        "{}",
        report.machine()
    );
    assert!(!end.passed());
}

#[test]
#[ignore = "PTP and streams on loopback; set PARADISO_PTP_TESTS=1 and pass --ignored"]
fn a_flipped_sample_on_the_senders_side_is_named_corrupt_and_fails() {
    if !enabled() {
        return;
    }
    let faults = Faults {
        flip_in_packet: Some(1_000),
        ..Faults::default()
    };
    let (report, _) = bench(42_130, 47_169, faults);
    assert_eq!(report.outcome(), Outcome::Fail, "{}", report.text());
    let s = step(&report, "stream_a_to_b_2ch");
    assert_eq!(s.outcome, Outcome::Fail);
    assert_eq!(number(s, "frames_wrong"), 1);
    assert_eq!(number(s, "wrong_corrupt"), 1);
    assert_eq!(number(s, "wrong_shifted"), 0);
    assert_eq!(number(s, "frames_missing"), 0);
    assert_eq!(number(s, "packets_lost"), 0);
    // Frame 7 of packet 1,000, on the last channel (1).
    let at: Vec<String> = figure(s, "wrong_at").split('/').map(String::from).collect();
    assert_eq!(at[1], "1");
    assert_eq!(s.reasons.len(), 1, "{:?}", s.reasons);
    assert!(s.reasons[0].contains("1 frames held wrong audio: 1 corrupt"));
    assert_eq!(step(&report, "stream_b_to_a_2ch").outcome, Outcome::Pass);
}

#[test]
#[ignore = "PTP and streams on loopback; set PARADISO_PTP_TESTS=1 and pass --ignored"]
fn ctrl_c_on_either_side_stops_both_promptly_and_keeps_what_was_measured() {
    if !enabled() {
        return;
    }
    // The runner interrupted: its stream stops, the listener is told and
    // its session ends with the runner's goodbye.
    let began = Instant::now();
    let (report, end) = bench_interrupted(42_140, 47_170, Faults::default(), Interrupt::Runner);
    let s = step(&report, "stream_a_to_b_2ch");
    assert_eq!(report.outcome(), Outcome::Stopped, "{}", report.text());
    assert_eq!(s.outcome, Outcome::Stopped);
    assert!(
        s.reasons[0].contains("interrupted (Ctrl-C) on A"),
        "{:?}",
        s.reasons
    );
    // Something was measured before the stop.
    assert!(number(s, "packets_sent") > 500, "{}", report.text());
    assert_eq!(step(&report, "stream_b_to_a_2ch").outcome, Outcome::NotRun);
    assert_eq!(end.error, None, "{end:?}");
    assert!(!end.passed());
    eprintln!(
        "runner interrupted: done in {:.1} s",
        began.elapsed().as_secs_f64()
    );

    // The listener interrupted: it tells the runner, whose step stops.
    let (report, end) = bench_interrupted(42_150, 47_171, Faults::default(), Interrupt::Listener);
    let s = step(&report, "stream_a_to_b_2ch");
    assert_eq!(s.outcome, Outcome::Stopped, "{}", report.text());
    assert!(
        s.reasons[0].contains("the listener was interrupted"),
        "{:?}",
        s.reasons
    );
    assert!(number(s, "packets_sent") > 500, "{}", report.text());
    assert_eq!(end.error.as_deref(), Some("interrupted"));
}

#[test]
#[ignore = "PTP and streams on loopback; set PARADISO_PTP_TESTS=1 and pass --ignored"]
fn a_second_sender_on_the_group_is_left_out_and_only_counted() {
    if !enabled() {
        return;
    }
    let second = Ipv4Addr::new(127, 0, 0, 2);
    if std::net::UdpSocket::bind((second, 0)).is_err() {
        eprintln!("no second loopback address here: skipped");
        return;
    }
    let listener_faults = Faults {
        foreign_from: Some(second),
        ..Faults::default()
    };
    let ran = bench_with(
        42_160,
        47_172,
        Faults::default(),
        listener_faults,
        Interrupt::None,
    );
    let report = ran.report;
    assert_eq!(report.outcome(), Outcome::Pass, "{}", report.text());
    let s = step(&report, "stream_a_to_b_2ch");
    // About 3,000 packets from 127.0.0.2 in 3 s: none checked, timed or
    // counted as the stream's.
    let foreign = number(s, "foreign_packets");
    assert!(foreign > 1_000, "{foreign}: {}", report.text());
    assert_eq!(number(s, "frames_wrong"), 0);
    assert_eq!(number(s, "packets_received"), number(s, "packets_sent"));
    assert_eq!(
        number(s, "arrival_packets"),
        number(s, "packets_received"),
        "only the peer's packets are timed"
    );
    assert!(!s.warnings.iter().any(|w| w.contains("another sender")));
    assert_eq!(
        number(step(&report, "stream_b_to_a_2ch"), "foreign_packets"),
        0
    );
}
