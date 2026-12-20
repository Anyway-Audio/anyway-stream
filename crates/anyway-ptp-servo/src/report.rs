// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! Both servos over the standard scenarios, and the table in `RESULTS.md`.

use crate::metrics::{combine, recoveries, summarize, Summary, TAUS_S};
use crate::sim::{run, standard_scenarios, Event, Scenario};
use crate::{KalmanConfig, KalmanServo, PiConfig, PiServo, Servo};
use std::fmt::Write;

/// The seeds every scenario is run with.
pub const SEEDS: [u64; 3] = [1, 2, 3];

/// The PI servo as a scenario uses it: ptp4l's defaults, the scenario's
/// step policy, stamps from the scenario's source.
pub fn pi_for(sc: &Scenario) -> PiServo {
    PiServo::new(
        PiConfig {
            steps: sc.steps,
            ..PiConfig::default()
        },
        sc.source,
        0.0,
    )
}

/// The Kalman servo as a scenario uses it: its defaults, the scenario's
/// step policy, and the noise of the oscillator it is told it has.
pub fn kalman_for(sc: &Scenario) -> KalmanServo {
    KalmanServo::new(
        KalmanConfig {
            steps: sc.steps,
            wfm_adev_1s: sc.stated.wfm_adev_1s,
            rwfm_adev_1s: sc.stated.rwfm_adev_1s,
            ..KalmanConfig::default()
        },
        sc.source,
        0.0,
    )
}

/// The times recovery is measured from: each leader or path step, and the
/// end of each outage, in order.
pub fn event_times(sc: &Scenario) -> Vec<f64> {
    let mut v: Vec<f64> = sc
        .events
        .iter()
        .map(|e| match *e {
            Event::DelayStep { at_s, .. } | Event::LeaderStep { at_s, .. } => at_s,
            Event::Outage { to_s, .. } => to_s,
        })
        .collect();
    v.sort_by(|a, b| a.total_cmp(b));
    v
}

/// One servo over one scenario and `seeds`, combined.
pub fn evaluate(
    sc: &Scenario,
    make: &dyn Fn(&Scenario) -> Box<dyn Servo>,
    seeds: &[u64],
) -> Summary {
    let settle_end = sc
        .events
        .iter()
        .map(|e| e.start_s())
        .chain(sc.oscillator.temp_step.map(|t| t.at_s))
        .fold(sc.duration_s, f64::min);
    let runs: Vec<Summary> = seeds
        .iter()
        .map(|seed| {
            let mut servo = make(sc);
            let tr = run(sc, servo.as_mut(), *seed);
            let mut s = summarize(&tr.tie_ns, &tr.freq_ppb, tr.dt_s, sc.warmup_s, settle_end);
            s.holdover = tr.holdovers.iter().map(|h| (h.1, h.2)).collect();
            s.recovery_s = recoveries(&tr.tie_ns, tr.dt_s, &event_times(sc));
            s
        })
        .collect();
    combine(&runs)
}

/// The figures of both servos for one scenario.
#[derive(Clone, Debug)]
pub struct Row {
    /// The scenario.
    pub scenario: Scenario,
    /// The PI servo's figures.
    pub pi: Summary,
    /// The Kalman servo's figures.
    pub kalman: Summary,
}

/// Every standard scenario, both servos.
pub fn standard_rows() -> Vec<Row> {
    standard_scenarios()
        .into_iter()
        .map(|sc| {
            let pi = evaluate(&sc, &|s| Box::new(pi_for(s)), &SEEDS);
            let kalman = evaluate(&sc, &|s| Box::new(kalman_for(s)), &SEEDS);
            Row {
                scenario: sc,
                pi,
                kalman,
            }
        })
        .collect()
}

fn ns(x: f64) -> String {
    if x >= 100.0 {
        format!("{:.0}", x)
    } else if x >= 10.0 {
        format!("{:.1}", x)
    } else {
        format!("{:.2}", x)
    }
}

fn secs(x: Option<f64>) -> String {
    match x {
        Some(v) => format!("{:.1}", v),
        None => "never".into(),
    }
}

/// The table of `RESULTS.md`, between its markers.
pub fn markdown(rows: &[Row]) -> String {
    let mut out = String::new();
    let taus: Vec<String> = TAUS_S.iter().map(|t| format!("{t:.0}")).collect();
    let _ = writeln!(
        out,
        "| Scenario | Servo | RMS ns | p99 ns | max ns | MTIE {} s ns | TDEV {} s ns | lock 1 µs / 100 ns s | recovery 1 µs / 100 ns s | holdover error (1σ predicted) ns | Δf RMS ppb |",
        taus.join("/"),
        taus.join("/")
    );
    let _ = writeln!(
        out,
        "|---|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|"
    );
    for r in rows {
        for (name, s) in [("PI", &r.pi), ("Kalman", &r.kalman)] {
            let mtie: Vec<String> = s.mtie_ns.iter().map(|v| ns(*v)).collect();
            let tdev: Vec<String> = s.tdev_ns.iter().map(|v| ns(*v)).collect();
            let hold = if s.holdover.is_empty() {
                "–".to_string()
            } else {
                s.holdover
                    .iter()
                    .map(|(e, p)| match p {
                        Some(p) => format!("{} ({})", ns(e.abs()), ns(*p)),
                        None => ns(e.abs()),
                    })
                    .collect::<Vec<_>>()
                    .join(", ")
            };
            let rec = if s.recovery_s.is_empty() {
                "–".to_string()
            } else {
                s.recovery_s
                    .iter()
                    .map(|(a, b)| format!("{} / {}", secs(*a), secs(*b)))
                    .collect::<Vec<_>>()
                    .join(", ")
            };
            let _ = writeln!(
                out,
                "| `{}` | {} | {} | {} | {} | {} | {} | {} / {} | {} | {} | {} |",
                r.scenario.name,
                name,
                ns(s.rms_ns),
                ns(s.p99_ns),
                ns(s.max_ns),
                mtie.join(" / "),
                tdev.join(" / "),
                secs(s.lock_1us_s),
                secs(s.lock_100ns_s),
                rec,
                hold,
                ns(s.freq_step_rms_ppb),
            );
        }
    }
    out
}

/// The scenarios' descriptions, as a list for `RESULTS.md`.
pub fn scenario_list(rows: &[Row]) -> String {
    let mut out = String::new();
    for r in rows {
        let s = &r.scenario;
        let _ = writeln!(
            out,
            "- `{}`: {}; {:.0} s at {} s intervals, warm-up {:.0} s, start {:.0} µs off.",
            s.name,
            s.description,
            s.duration_s,
            s.interval_s,
            s.warmup_s,
            s.initial_offset_ns / 1000.0
        );
    }
    out
}

/// The marker lines in `RESULTS.md` around the generated part.
pub const BEGIN: &str =
    "<!-- BEGIN GENERATED: cargo run -p anyway-ptp-servo --release -- sim --write -->";
/// The end marker.
pub const END: &str = "<!-- END GENERATED -->";

/// The generated part of `RESULTS.md`, markers included.
pub fn generated(rows: &[Row]) -> String {
    format!(
        "{BEGIN}\n\n{}\n{}\n{END}",
        markdown(rows),
        scenario_list(rows)
    )
}
