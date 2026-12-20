// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! The standard scenarios: the Kalman servo at least as good as the PI on
//! each, except where listed with the reason; and `RESULTS.md` showing
//! what the code gives.

use anyway_ptp_servo::metrics::Summary;
use anyway_ptp_servo::report::{self, Row};
use std::sync::OnceLock;

fn rows() -> &'static [Row] {
    static ROWS: OnceLock<Vec<Row>> = OnceLock::new();
    ROWS.get_or_init(report::standard_rows)
}

/// Where the Kalman servo is worse, and why. Each must still be true (the
/// test fails if one is no longer needed, so the list stays honest), and
/// each is in `RESULTS.md`'s "Where PI does better".
const EXCEPTIONS: &[(&str, &str, &str)] = &[
    (
        "hw-xo-leader-step",
        "rms",
        "the Kalman waits for eight samples (1 s) before it believes a 100 µs step, PI follows the first",
    ),
    ("hw-xo-leader-step", "tdev_1s", "the same wait"),
    ("hw-xo-leader-step", "tdev_10s", "the same wait"),
    ("hw-xo-leader-step", "tdev_100s", "the same wait"),
    (
        "hw-xo-temp",
        "tdev_100s",
        "the Kalman follows a frequency ramp more slowly than PI's high gain does, over the 120 s of the step",
    ),
    (
        "hw-xo-lan-told-tcxo",
        "tdev_100s",
        "told a TCXO's stability, the Kalman trusts its frequency too long and lets the crystal's wander through",
    ),
];

fn excepted(scenario: &str, metric: &str) -> bool {
    EXCEPTIONS
        .iter()
        .any(|(s, m, _)| *s == scenario && *m == metric)
}

/// (metric, PI's value, Kalman's value) for the figures compared: smaller
/// is better for each. `None` (never locked) counts as infinitely long.
fn figures(pi: &Summary, k: &Summary) -> Vec<(String, f64, f64)> {
    let never = |x: Option<f64>| x.unwrap_or(f64::INFINITY);
    let mut v = vec![
        ("rms".to_string(), pi.rms_ns, k.rms_ns),
        ("p99".to_string(), pi.p99_ns, k.p99_ns),
        ("max".to_string(), pi.max_ns, k.max_ns),
        (
            "lock_1us".to_string(),
            never(pi.lock_1us_s),
            never(k.lock_1us_s),
        ),
        (
            "lock_100ns".to_string(),
            never(pi.lock_100ns_s),
            never(k.lock_100ns_s),
        ),
    ];
    for (i, tau) in ["1s", "10s", "100s"].iter().enumerate() {
        v.push((format!("mtie_{tau}"), pi.mtie_ns[i], k.mtie_ns[i]));
        v.push((format!("tdev_{tau}"), pi.tdev_ns[i], k.tdev_ns[i]));
    }
    for (i, (p, q)) in pi.recovery_s.iter().zip(&k.recovery_s).enumerate() {
        v.push((format!("recovery_1us_{i}"), never(p.0), never(q.0)));
    }
    let worst = |s: &Summary| s.holdover.iter().map(|h| h.0.abs()).fold(0.0, f64::max);
    if !pi.holdover.is_empty() {
        v.push(("holdover".to_string(), worst(pi), worst(k)));
    }
    v
}

#[test]
fn the_kalman_servo_is_at_least_as_good_as_pi_on_every_standard_scenario() {
    let mut failures = Vec::new();
    let mut still_needed = vec![false; EXCEPTIONS.len()];
    for r in rows() {
        for (metric, pi, k) in figures(&r.pi, &r.kalman) {
            // Equal within 2 % and 1 ns (or one tick for times) counts as
            // equal: the same sample can set both servos' peak.
            let worse = k > pi * 1.02 + 1.0 && !(pi.is_infinite() && k.is_infinite());
            let name = r.scenario.name;
            if let Some(i) = EXCEPTIONS
                .iter()
                .position(|(s, m, _)| *s == name && *m == metric)
            {
                still_needed[i] |= worse;
                continue;
            }
            if worse && !excepted(name, &metric) {
                failures.push(format!("{name}: {metric}: Kalman {k:.2}, PI {pi:.2}"));
            }
        }
    }
    for (i, needed) in still_needed.iter().enumerate() {
        if !needed {
            failures.push(format!(
                "exception {:?} no longer needed: remove it here and in RESULTS.md",
                (EXCEPTIONS[i].0, EXCEPTIONS[i].1)
            ));
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

#[test]
fn the_kalman_servo_announces_a_holdover_bound_that_covers_the_error() {
    let r = rows()
        .iter()
        .find(|r| r.scenario.name == "hw-tcxo-holdover")
        .unwrap();
    assert_eq!(r.kalman.holdover.len(), report::SEEDS.len());
    for (err, predicted) in &r.kalman.holdover {
        let sigma = predicted.expect("the Kalman servo predicts its holdover error");
        assert!(
            err.abs() < 3.0 * sigma,
            "error {err:.0} ns against 1σ {sigma:.0} ns"
        );
    }
    // PI has no such prediction.
    assert!(r.pi.holdover.iter().all(|h| h.1.is_none()));
}

#[test]
fn results_md_shows_what_the_code_gives() {
    // A Windows checkout may have turned the file's line ends into CRLF.
    let text = include_str!("../RESULTS.md").replace("\r\n", "\n");
    let generated = report::generated(rows());
    assert!(
        text.contains(&generated),
        "RESULTS.md is out of date: run `cargo run -p anyway-ptp-servo --release -- sim --write`"
    );
}
