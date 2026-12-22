// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! `anyway-servo`: runs the simulator's standard scenarios, or replays a
//! recorded ptp4l / ts2phc / phc2sys log, through the PI and Kalman servos.
//!
//! ```text
//! anyway-servo sim [--write]          table of the standard scenarios
//!                                     (--write: update RESULTS.md)
//! anyway-servo replay LOG [options]   both servos on a recorded log
//!     --label TEXT      only lines whose label contains TEXT (e.g. /dev/ptp0)
//!     --source hw|sw|pps  stamp source (default hw)
//!     --interval S      sample interval (default: from the log)
//!     --free-running    the log is from free_running 1 (default: from states)
//!     --warmup S        seconds before figures count (default 60)
//!     --no-snap         keep the log's millisecond times
//!     --smooth S        window of the stand-in for the truth (default 16)
//! anyway-servo log SCENARIO [--seed N]  a simulated PI run, as ptp4l prints it
//! ```

use anyway_ptp_servo::metrics::Summary;
use anyway_ptp_servo::replay::{self, ReplayConfig};
use anyway_ptp_servo::report;
use anyway_ptp_servo::{KalmanConfig, KalmanServo, PiConfig, PiServo, StampSource};
use std::process::ExitCode;

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let result = match args.first().map(String::as_str) {
        Some("sim") => sim(&args[1..]),
        Some("replay") => replay_cmd(&args[1..]),
        Some("log") => log_cmd(&args[1..]),
        _ => Err(
            "usage: anyway-servo sim [--write] | replay LOG [options] | log SCENARIO [--seed N]"
                .into(),
        ),
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("anyway-servo: {e}");
            ExitCode::FAILURE
        }
    }
}

fn sim(args: &[String]) -> Result<(), String> {
    let rows = report::standard_rows();
    let generated = report::generated(&rows);
    if args.iter().any(|a| a == "--write") {
        let path = concat!(env!("CARGO_MANIFEST_DIR"), "/RESULTS.md");
        let text = std::fs::read_to_string(path).map_err(|e| format!("{path}: {e}"))?;
        let new = report::splice(&text, &generated).ok_or(format!("{path}: markers not found"))?;
        std::fs::write(path, new).map_err(|e| format!("{path}: {e}"))?;
        println!("wrote {path}");
    } else {
        println!("{generated}");
    }
    Ok(())
}

fn value<'a>(args: &'a [String], name: &str) -> Option<&'a str> {
    args.iter()
        .position(|a| a == name)
        .and_then(|i| args.get(i + 1))
        .map(String::as_str)
}

fn replay_cmd(args: &[String]) -> Result<(), String> {
    let path = args.first().ok_or("replay: which log?")?;
    let text = std::fs::read_to_string(path).map_err(|e| format!("{path}: {e}"))?;
    let label = value(args, "--label");
    let source = match value(args, "--source").unwrap_or("hw") {
        "hw" => StampSource::Hardware,
        "sw" => StampSource::Software,
        "pps" => StampSource::Pps,
        other => return Err(format!("--source {other}: hw, sw or pps")),
    };
    let smooth_s = value(args, "--smooth")
        .map(|v| v.parse::<f64>().map_err(|e| format!("--smooth: {e}")))
        .transpose()?
        .unwrap_or(16.0);
    let interval_s = value(args, "--interval")
        .map(|v| v.parse::<f64>().map_err(|e| format!("--interval: {e}")))
        .transpose()?;
    let warmup = value(args, "--warmup")
        .map(|v| v.parse::<f64>().map_err(|e| format!("--warmup: {e}")))
        .transpose()?
        .unwrap_or(60.0);
    let cfg = ReplayConfig {
        interval_s,
        snap_to_grid: !args.iter().any(|a| a == "--no-snap"),
        free_running: args.iter().any(|a| a == "--free-running").then_some(true),
        source,
        smooth_s,
    };
    let log = replay::parse(&text, label);
    if log.samples.is_empty() {
        return Err(format!(
            "{path}: no per-sample lines{}",
            if log.summary_lines > 0 {
                " (only rms summaries: record with summary_interval equal to logSyncInterval)"
            } else {
                ""
            }
        ));
    }
    let free = replay::reconstruct(&log, &cfg);
    println!(
        "{path}: {} samples, interval {} s, {}; {} summary lines skipped",
        log.samples.len(),
        free.interval_s,
        if free.free_running {
            "free-running"
        } else {
            "steered by linuxptp"
        },
        log.summary_lines
    );
    if !free.free_running {
        let e = replay::echo_pi(&log, &cfg, PiConfig::default());
        println!(
            "PI against linuxptp's own outputs: max {:.2} ppb, RMS {:.3} ppb, {} state differences in {} samples",
            e.max_diff_ppb, e.rms_diff_ppb, e.state_mismatches, e.samples
        );
    }
    let mut pi = PiServo::new(PiConfig::default(), source, free.start_freq_ppb);
    let mut kalman = KalmanServo::new(KalmanConfig::default(), source, free.start_freq_ppb);
    let rp = replay::replay(&free, &mut pi, source);
    let rk = replay::replay(&free, &mut kalman, source);
    let rec_freq: Vec<f64> = log.samples.iter().map(|s| -s.freq_ppb).collect();
    let i = free.interval_s;
    println!();
    println!(
        "Error against a {} s two-sided line fit to the unsteered clock (the stand-in for the truth), after {warmup} s:",
        cfg.smooth_s
    );
    let mut runs = Vec::new();
    if !free.free_running {
        runs.push((
            "linuxptp (recorded)",
            replay::summarize_offsets(&free.recorded_error_ns, &rec_freq, i, warmup),
        ));
    }
    runs.push((
        "PI (replayed)",
        replay::summarize_offsets(&rp.error_ns, &rp.freq_ppb, i, warmup),
    ));
    runs.push((
        "Kalman (replayed)",
        replay::summarize_offsets(&rk.error_ns, &rk.freq_ppb, i, warmup),
    ));
    table(&runs);
    println!();
    println!("Measured offsets (noise included; a servo that chases noise looks better here), after {warmup} s:");
    let mut runs = Vec::new();
    if !free.free_running {
        runs.push((
            "linuxptp (recorded)",
            replay::summarize_offsets(&free.recorded_ns, &rec_freq, i, warmup),
        ));
    }
    runs.push((
        "PI (replayed)",
        replay::summarize_offsets(&rp.offset_ns, &rp.freq_ppb, i, warmup),
    ));
    runs.push((
        "Kalman (replayed)",
        replay::summarize_offsets(&rk.offset_ns, &rk.freq_ppb, i, warmup),
    ));
    table(&runs);
    Ok(())
}

/// The runs of one replay share the interval and the length, so the
/// first one's measured taus label the columns.
fn table(runs: &[(&str, Summary)]) {
    header(runs.first().map_or(&[][..], |r| r.1.taus_s.as_slice()));
    for (name, s) in runs {
        row(name, s);
    }
}

fn header(taus_s: &[f64]) {
    let taus = if taus_s.is_empty() {
        "(none measurable)".to_string()
    } else {
        taus_s
            .iter()
            .map(|t| format!("{t}"))
            .collect::<Vec<_>>()
            .join("/")
    };
    println!(
        "| Run | RMS ns | p99 ns | max ns | MTIE {taus} s ns | TDEV {taus} s ns | Δf RMS ppb |"
    );
    println!("|---|---:|---:|---:|---:|---:|---:|");
}

fn row(name: &str, s: &Summary) {
    let j = |v: &[f64]| {
        v.iter()
            .map(|x| format!("{x:.1}"))
            .collect::<Vec<_>>()
            .join(" / ")
    };
    println!(
        "| {name} | {:.1} | {:.1} | {:.1} | {} | {} | {:.2} |",
        s.rms_ns,
        s.p99_ns,
        s.max_ns,
        j(&s.mtie_ns),
        j(&s.tdev_ns),
        s.freq_step_rms_ppb
    );
}

fn log_cmd(args: &[String]) -> Result<(), String> {
    let name = args.first().ok_or("log: which scenario?")?;
    let seed = value(args, "--seed")
        .map(|v| v.parse::<u64>().map_err(|e| format!("--seed: {e}")))
        .transpose()?
        .unwrap_or(1);
    let sc = anyway_ptp_servo::sim::standard_scenarios()
        .into_iter()
        .find(|s| s.name == name.as_str())
        .ok_or_else(|| format!("no scenario {name}"))?;
    let mut pi = report::pi_for(&sc);
    let tr = anyway_ptp_servo::sim::run(&sc, &mut pi, seed);
    for r in &tr.log {
        println!(
            "{}",
            replay::ptp4l_line(
                1000.0 + r.t_s,
                r.offset_ns,
                r.state,
                r.freq_ppb,
                r.delay_ns.unwrap_or(0.0)
            )
        );
    }
    Ok(())
}
