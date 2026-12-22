// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! The replay harness: a real ptp4l 4.4 log, and simulated runs written as
//! ptp4l prints them, read back and replayed through both servos.

use anyway_ptp_servo::replay::{self, ReplayConfig};
use anyway_ptp_servo::{report, sim, KalmanConfig, KalmanServo, PiConfig, PiServo, StampSource};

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
