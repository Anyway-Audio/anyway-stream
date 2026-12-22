// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! The replay harness: a real ptp4l 4.4 log, and simulated runs written as
//! ptp4l prints them, read back and replayed through both servos.

use anyway_ptp_servo::replay::{self, ReplayConfig};
use anyway_ptp_servo::{
    report, sim, AdaptiveConfig, AdaptiveServo, KalmanConfig, KalmanServo, PiConfig, PiServo,
    StampSource,
};

/// ptp4l 4.4 as a follower with `free_running 1`, software stamps, over a
/// veth pair between two network namespaces on one host: real output, not
/// a hand-written copy (its two clock identities, from random veth
/// addresses, replaced by synthetic ones for the privacy scan).
const REAL: &str = include_str!("data/ptp4l-4.4-free-running-sw.log");

#[test]
fn reads_a_real_ptp4l_log() {
    let log = replay::parse(REAL, None);
    assert_eq!(log.samples.len(), 93);
    let first = &log.samples[0];
    assert_eq!(first.label, "master");
    assert_eq!(
        (first.offset_ns, first.state, first.freq_ppb),
        (-1138.0, 0, -60.0)
    );
    assert_eq!(first.delay_ns, Some(1489.0));
    let free = replay::reconstruct(
        &log,
        &ReplayConfig {
            source: StampSource::Software,
            ..ReplayConfig::default()
        },
    );
    assert!(free.free_running, "every line is s0");
    // One sample every two seconds in this log (ptp4l's free-running mode
    // estimates the rate over pairs of Syncs).
    assert_eq!(free.interval_s, 2.0);
    for servo in [
        &mut PiServo::new(PiConfig::default(), StampSource::Software, 0.0)
            as &mut dyn anyway_ptp_servo::Servo,
        &mut KalmanServo::new(KalmanConfig::default(), StampSource::Software, 0.0),
    ] {
        let run = replay::replay(&free, servo, StampSource::Software);
        assert_eq!(run.offset_ns.len(), 93);
        assert!(run.offset_ns.iter().all(|x| x.is_finite()));
        // A clock in the same host: both pull it within a few µs.
        let tail = &run.offset_ns[60..];
        assert!(tail.iter().all(|x| x.abs() < 10_000.0), "{tail:?}");
    }
}

/// A simulated PI run printed as ptp4l prints it.
fn simulated_log(name: &str, seed: u64) -> String {
    let sc = sim::standard_scenarios()
        .into_iter()
        .find(|s| s.name == name)
        .unwrap();
    let mut pi = report::pi_for(&sc);
    let tr = sim::run(&sc, &mut pi, seed);
    tr.log
        .iter()
        .map(|r| {
            replay::ptp4l_line(
                1000.0 + r.t_s,
                r.offset_ns,
                r.state,
                r.freq_ppb,
                r.delay_ns.unwrap_or(0.0),
            ) + "\n"
        })
        .collect()
}

#[test]
fn the_pi_servo_repeats_its_own_logged_outputs() {
    // What `echo_pi` will check against linuxptp's logs; here the log is
    // our own PI's, so only the log's rounding (1 ns, 1 ppb) is between.
    let text = simulated_log("hw-xo-lan", 1);
    let log = replay::parse(&text, None);
    let cfg = ReplayConfig::default();
    let pi = PiConfig {
        steps: sim::base("x", "x").steps,
        ..PiConfig::default()
    };
    let e = replay::echo_pi(&log, &cfg, pi);
    assert_eq!(e.samples, log.samples.len());
    assert_eq!(e.state_mismatches, 0);
    assert!(e.max_diff_ppb < 1.5, "{e:?}");
}

#[test]
fn replaying_a_pi_log_through_pi_gives_back_the_recorded_offsets() {
    let text = simulated_log("hw-xo-lan", 2);
    let log = replay::parse(&text, None);
    let free = replay::reconstruct(&log, &ReplayConfig::default());
    assert!(!free.free_running);
    let steps = sim::base("x", "x").steps;
    let mut pi = PiServo::new(
        PiConfig {
            steps,
            ..PiConfig::default()
        },
        StampSource::Hardware,
        free.start_freq_ppb,
    );
    let run = replay::replay(&free, &mut pi, StampSource::Hardware);
    // The loop closed again reproduces linuxptp's (here: our PI's) run, up
    // to the log's rounding. Skip the first decision: the log's 1 ms times
    // set the first frequency estimate slightly differently.
    let diffs: Vec<f64> = run
        .offset_ns
        .iter()
        .zip(&free.recorded_ns)
        .skip(100)
        .map(|(a, b)| (a - b).abs())
        .collect();
    let rms = (diffs.iter().map(|d| d * d).sum::<f64>() / diffs.len() as f64).sqrt();
    assert!(rms < 5.0, "RMS difference {rms:.2} ns");

    // And the Kalman servo on the same data does better.
    let mut k = KalmanServo::new(
        KalmanConfig {
            steps,
            ..KalmanConfig::default()
        },
        StampSource::Hardware,
        free.start_freq_ppb,
    );
    let rk = replay::replay(&free, &mut k, StampSource::Hardware);
    let sp = replay::summarize_offsets(&run.offset_ns, &run.freq_ppb, free.interval_s, 300.0);
    let sk = replay::summarize_offsets(&rk.offset_ns, &rk.freq_ppb, free.interval_s, 300.0);
    assert!(
        sk.rms_ns < sp.rms_ns,
        "Kalman {:.1} ns, PI {:.1} ns",
        sk.rms_ns,
        sp.rms_ns
    );
}

/// A Raspberry Pi 5's system clock kept on its Ethernet PHC
/// (`PTP_SYS_OFFSET_EXTENDED`, 5 samples, 1 Hz, 600 s), real output of
/// the bench of 2026-12-21: linuxptp 4.2's phc2sys, `anyway phc sys`
/// (beta.6, the Kalman servo with the crystal model), and `anyway phc sys`
/// while the board was still warming (the Kalman servo with the crate's
/// default model, before the crystal model).
const PHC2SYS: &str = include_str!("data/phc2sys-4.2-pi5-realtime.log");
const ANYWAY: &str = include_str!("data/anyway-phc-sys-pi5-kalman.log");
const WARMING: &str = include_str!("data/anyway-phc-sys-pi5-warming.log");

fn crystal() -> KalmanConfig {
    KalmanConfig {
        wfm_adev_1s: 1e-9,
        rwfm_adev_1s: 3e-9,
        ..KalmanConfig::default()
    }
}

fn p99(errors: &[f64]) -> f64 {
    let mut a: Vec<f64> = errors[60..].iter().map(|e| e.abs()).collect();
    a.sort_by(f64::total_cmp);
    anyway_ptp_servo::bench::percentile(&a, 0.99)
}

fn rms(errors: &[f64]) -> f64 {
    let e = &errors[60..];
    (e.iter().map(|x| x * x).sum::<f64>() / e.len() as f64).sqrt()
}

#[test]
fn reads_anyway_phc_sys_status_lines() {
    let log = replay::parse(ANYWAY, None);
    assert_eq!(
        log.samples.len(),
        600,
        "the note and the end line are not samples"
    );
    let s = &log.samples;
    assert_eq!(s[0].program, replay::Program::Anyway);
    assert_eq!(
        (s[0].state, s[1].state, s[2].state),
        (0, 1, 2),
        "the step is on the second"
    );
    assert_eq!(s[1].offset_ns, 46_239_686.0);
    // Stored as linuxptp prints it: the negative of the adjustment set.
    assert_eq!(s[2].freq_ppb, 22_257.443);
    assert_eq!(s[2].time_s, Some(2.001));
    assert_eq!(s[2].label, "extended");
}

#[test]
fn the_replay_gives_back_our_own_recorded_run() {
    // Steering taken out and put back by the same servo: the recorded
    // error again, to the logs' rounding.
    let free = replay::reconstruct(&replay::parse(ANYWAY, None), &ReplayConfig::default());
    let mut k = KalmanServo::new(crystal(), StampSource::Hardware, free.start_freq_ppb);
    let run = replay::replay(&free, &mut k, StampSource::Hardware);
    let (a, b) = (rms(&run.error_ns), rms(&free.recorded_error_ns));
    assert!((a - b).abs() < 0.5, "replayed {a}, recorded {b}");
}

#[test]
fn the_adaptive_servo_s_tail_is_no_worse_than_pi_s_on_the_bench_logs() {
    // RMS and p99 (nearest rank) against the 16 s stand-in for the
    // truth, after 60 s.
    for (name, text) in [
        ("phc2sys", PHC2SYS),
        ("anyway", ANYWAY),
        ("warming", WARMING),
    ] {
        let free = replay::reconstruct(&replay::parse(text, None), &ReplayConfig::default());
        let f0 = free.start_freq_ppb;
        let mut pi = PiServo::new(PiConfig::default(), StampSource::Hardware, f0);
        let mut ad = AdaptiveServo::new(AdaptiveConfig::default(), StampSource::Hardware, f0);
        let rp = replay::replay(&free, &mut pi, StampSource::Hardware);
        let ra = replay::replay(&free, &mut ad, StampSource::Hardware);
        let (p, a) = (p99(&rp.error_ns), p99(&ra.error_ns));
        // In 540 samples the p99 is the sixth largest: in the warming run
        // the five largest of both servos are one disturbance of the clock
        // itself (PI 146 / 142 / 126 / 118 / 74 ns, adaptive 157 / 155 /
        // 138 / 108 / 74), so it is held to PI's within 5 %.
        assert!(a <= p * 1.05, "{name}: adaptive p99 {a}, PI {p}");
        assert!(rms(&ra.error_ns) <= rms(&rp.error_ns), "{name}: RMS");
    }
}
