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
//!     --oscillator W,R  the Kalman servo's model (Allan deviations at 1 s)
//!     --steer N         the Kalman servo's steering time, in intervals
//! anyway-servo log SCENARIO [--seed N]  a simulated PI run, as ptp4l prints it
//! anyway-servo bench [options]        servos and read rates on the modelled
//!                                     Pi 5 system clock (`bench`), true error
//!     --rates R,R,...   reads per second (default 1,2,4,8,16)
//!     --seconds S       each run (default 3600); --seeds N (default 8)
//!     --noise NS        read noise (default 18); --rwfm A (default 1.75e-9)
//! ```

use anyway_ptp_servo::metrics::Summary;
use anyway_ptp_servo::replay::{self, ReplayConfig};
use anyway_ptp_servo::report;
use anyway_ptp_servo::{
    bench, AdaptiveConfig, AdaptiveServo, KalmanConfig, KalmanServo, PiConfig, PiServo, Servo,
    StampSource,
};
use std::process::ExitCode;

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let result = match args.first().map(String::as_str) {
        Some("sim") => sim(&args[1..]),
        Some("replay") => replay_cmd(&args[1..]),
        Some("log") => log_cmd(&args[1..]),
        Some("bench") => bench_cmd(&args[1..]),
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
    let mut kcfg = KalmanConfig::default();
    if let Some(v) = value(args, "--oscillator") {
        let (w, r) = v
            .split_once(',')
            .ok_or("--oscillator WFM,RWFM: two Allan deviations at 1 s")?;
        kcfg.wfm_adev_1s = w.parse().map_err(|e| format!("--oscillator: {e}"))?;
        kcfg.rwfm_adev_1s = r.parse().map_err(|e| format!("--oscillator: {e}"))?;
    }
    if let Some(v) = value(args, "--steer") {
        kcfg.steer_intervals = v.parse().map_err(|e| format!("--steer: {e}"))?;
    }
    let mut kalman = KalmanServo::new(kcfg, source, free.start_freq_ppb);
    let rp = replay::replay(&free, &mut pi, source);
    let rk = replay::replay(&free, &mut kalman, source);
    let mut adaptive = AdaptiveServo::new(AdaptiveConfig::default(), source, free.start_freq_ppb);
    let ra = replay::replay(&free, &mut adaptive, source);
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
            "recorded",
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
    runs.push((
        "adaptive (replayed)",
        replay::summarize_offsets(&ra.error_ns, &ra.freq_ppb, i, warmup),
    ));
    table(&runs);
    println!();
    println!("Measured offsets (noise included; a servo that chases noise looks better here), after {warmup} s:");
    let mut runs = Vec::new();
    if !free.free_running {
        runs.push((
            "recorded",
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
    runs.push((
        "adaptive (replayed)",
        replay::summarize_offsets(&ra.offset_ns, &ra.freq_ppb, i, warmup),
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

/// The servos `bench` compares: name and a maker taking the interval.
type Maker = Box<dyn Fn(f64) -> Box<dyn Servo>>;

fn bench_cmd(args: &[String]) -> Result<(), String> {
    let num = |name: &str, default: f64| -> Result<f64, String> {
        value(args, name)
            .map(|v| v.parse::<f64>().map_err(|e| format!("{name}: {e}")))
            .transpose()
            .map(|v| v.unwrap_or(default))
    };
    let rates: Vec<f64> = value(args, "--rates")
        .unwrap_or("1,2,4,8,16")
        .split(',')
        .map(|r| r.parse::<f64>().map_err(|e| format!("--rates: {e}")))
        .collect::<Result<_, _>>()?;
    let seconds = num("--seconds", 3600.0)?;
    let seeds = num("--seeds", 8.0)? as u64;
    let mut model = bench::ClockModel::PI5_SYSTEM_CLOCK;
    model.read_noise_ns = num("--noise", model.read_noise_ns)?;
    model.rwfm_adev_1s = num("--rwfm", model.rwfm_adev_1s)?;
    let warmup = 120.0;
    let source = StampSource::Hardware;
    let kalman = |w: f64, r: f64, steer: f64, adapt: bool| -> Maker {
        Box::new(move |_| {
            Box::new(KalmanServo::new(
                KalmanConfig {
                    wfm_adev_1s: w,
                    rwfm_adev_1s: r,
                    steer_intervals: steer,
                    adapt_process_noise: adapt,
                    ..KalmanConfig::default()
                },
                source,
                0.0,
            ))
        })
    };
    let servos: Vec<(&str, Maker)> = vec![
        (
            "PI (phc2sys defaults)",
            Box::new(move |_| Box::new(PiServo::new(PiConfig::default(), source, 0.0))),
        ),
        (
            "Kalman, crystal (phc sys before)",
            kalman(1e-9, 3e-9, 4.0, true),
        ),
        (
            "Kalman told the model (a bound)",
            kalman(1e-12, model.rwfm_adev_1s, 1.0, false),
        ),
        (
            "adaptive",
            Box::new(move |_| Box::new(AdaptiveServo::new(AdaptiveConfig::default(), source, 0.0))),
        ),
    ];
    println!(
        "Modelled system clock: read noise {} ns, random-walk FM {:e} at 1 s; {seconds} s x {seeds} seeds, after {warmup} s; true error.",
        model.read_noise_ns, model.rwfm_adev_1s
    );
    println!("| Servo | reads/s | median ns | p99 ns | p99.9 ns | max ns | RMS ns | settle 100 ns s (worst) |");
    println!("|---|---:|---:|---:|---:|---:|---:|---:|");
    for (name, make) in &servos {
        for &rate in &rates {
            let interval = 1.0 / rate;
            let mut all = Vec::new();
            let mut settle: Option<f64> = Some(0.0);
            for seed in 1..=seeds {
                let free = bench::synthetic(&model, interval, seconds, seed);
                let mut servo = make(interval);
                let run = replay::replay(&free, servo.as_mut(), source);
                let t = bench::tail(&run.error_ns, interval, warmup, 100.0);
                settle = match (settle, t.settle_s) {
                    (Some(a), Some(b)) => Some(a.max(b)),
                    _ => None,
                };
                let skip = (warmup / interval) as usize;
                all.extend_from_slice(&run.error_ns[skip..]);
            }
            let t = bench::tail(&all, interval, 0.0, 100.0);
            println!(
                "| {name} | {rate} | {:.1} | {:.1} | {:.1} | {:.1} | {:.1} | {} |",
                t.median_ns,
                t.p99_ns,
                t.p999_ns,
                t.max_ns,
                t.rms_ns,
                settle.map_or("never".into(), |s| format!("{s:.1}"))
            );
        }
    }
    Ok(())
}
