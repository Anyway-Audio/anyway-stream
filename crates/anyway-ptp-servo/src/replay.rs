// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! Replaying recorded linuxptp logs through both servos.
//!
//! Reads the per-sample lines ptp4l, ts2phc and phc2sys print:
//!
//! ```text
//! ptp4l[5678.901]: master offset        -12 s2 freq   +1234 path delay       567
//! ts2phc[5678.000]: /dev/ptp0 offset          3 s2 freq      -5
//! phc2sys[5678.250]: CLOCK_REALTIME phc offset   -20 s2 freq +4321 delay   990
//! ```
//!
//! with the monotonic time in the brackets (output to stdout, `-m`) or
//! after the process id (`ptp4l[1234]: [5678.901] ...` in the journal).
//! Summary lines (`rms ... max ...`, printed when `summary_interval` is
//! longer than the sync interval) carry no per-sample data and are counted,
//! not used: record with `summary_interval` equal to `logSyncInterval`.
//!
//! **Closing the loop again.** A recorded offset is the clock's error under
//! linuxptp's own steering. Taking out what linuxptp did (each `freq` it
//! set, held until the next sample, and each step) leaves the error of the
//! clock as if nothing had been done: [`reconstruct`]. A servo is then run
//! on that as on a real clock: its own frequency and steps are added back
//! in, and it sees what it would have measured ([`replay`]). This is exact
//! for noise that does not depend on the steering (oscillator, stamps,
//! network), which is all of it to first order; the logs' rounding (1 ns,
//! 1 ppb, 1 ms of time) adds a little. A log from a free-running clock
//! (`free_running 1`, every line `s0`) needs nothing taken out.
//!
//! **Checking the PI servo against linuxptp.** [`echo_pi`] feeds the
//! recorded offsets, as they were, to [`PiServo`] and compares its output
//! with the `freq` linuxptp printed for each: the gate "PI matches linuxptp
//! within noise" (study 5.6, stage 4).

use crate::metrics::{summarize, Summary};
use crate::{PiConfig, PiServo, Sample, Servo, ServoState, StampSource};

/// Which program printed a line.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Program {
    /// ptp4l.
    Ptp4l,
    /// ts2phc.
    Ts2phc,
    /// phc2sys.
    Phc2sys,
    /// Anyway Stream's `anyway phc sys` (or `anyway ptp sys`): its status
    /// lines, `t=... offset_ns=... freq_ppb=... steps=...`.
    Anyway,
}

/// One per-sample line.
#[derive(Clone, Debug, PartialEq)]
pub struct LogSample {
    /// The program.
    pub program: Program,
    /// Monotonic seconds, when the line has them.
    pub time_s: Option<f64>,
    /// What came before `offset`: `master`, a clock or interface name,
    /// `CLOCK_REALTIME phc`.
    pub label: String,
    /// The offset printed, ns (local minus reference).
    pub offset_ns: f64,
    /// The servo state printed (0 unlocked, 1 jump, 2 locked, 3 and 4 the
    /// later "locked stable" and holdover states of some versions).
    pub state: u8,
    /// The `freq` printed, ppb: linuxptp's servo output, the opposite of the
    /// adjustment it set (see the crate's sign conventions).
    pub freq_ppb: f64,
    /// The path delay printed, ns, if any.
    pub delay_ns: Option<f64>,
}

/// A parsed log.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Log {
    /// The per-sample lines, in order.
    pub samples: Vec<LogSample>,
    /// Summary (`rms`) lines seen and not used.
    pub summary_lines: usize,
}

fn program_of(line: &str) -> Option<(Program, usize)> {
    for (name, p) in [
        ("ptp4l[", Program::Ptp4l),
        ("ts2phc[", Program::Ts2phc),
        ("phc2sys[", Program::Phc2sys),
    ] {
        if let Some(i) = line.find(name) {
            return Some((p, i + name.len()));
        }
    }
    None
}

/// The value of `name=` in an `anyway` status line.
fn field<'a>(line: &'a str, name: &str) -> Option<&'a str> {
    line.split_whitespace()
        .find_map(|t| t.strip_prefix(name)?.strip_prefix('='))
}

/// An `anyway phc sys` status line, with the steps it has made so far:
///
/// ```text
/// t=5.001 state=locked offset_ns=129 mean_ns=107.8 ... freq_ppb=-22278.563 ... steps=1 ...
/// ```
///
/// `offset_ns` is system clock minus reference (as linuxptp's), and
/// `freq_ppb` is the adjustment set (positive = faster), so it is stored
/// negated, as linuxptp prints it. The state is 2; [`parse`] makes it 1
/// on the line where the step count went up (the offset printed is the
/// one before that step), 0 on the first.
fn parse_anyway(line: &str) -> Option<(LogSample, u64)> {
    if !line.starts_with("t=") {
        return None;
    }
    let time_s = field(line, "t")?.parse::<f64>().ok()?;
    let offset_ns = field(line, "offset_ns")?.parse::<f64>().ok()?;
    let freq_set = field(line, "freq_ppb")?.parse::<f64>().ok()?;
    let steps = field(line, "steps")
        .and_then(|v| v.parse::<u64>().ok())
        .unwrap_or(0);
    Some((
        LogSample {
            program: Program::Anyway,
            time_s: Some(time_s),
            label: field(line, "method").unwrap_or("").to_string(),
            offset_ns,
            state: 2,
            freq_ppb: -freq_set,
            delay_ns: None,
        },
        steps,
    ))
}

/// Parses one line; `None` for anything but a per-sample line. An
/// `anyway` line's state is always 2 here: [`parse`] finds its steps.
pub fn parse_line(line: &str) -> Option<LogSample> {
    if let Some((s, _)) = parse_anyway(line) {
        return Some(s);
    }
    let (program, after) = program_of(line)?;
    let rest = &line[after..];
    let close = rest.find(']')?;
    let inside = &rest[..close];
    let mut body = rest[close + 1..].trim_start_matches(':').trim_start();
    let mut time_s = if inside.contains('.') {
        inside.parse::<f64>().ok()
    } else {
        None
    };
    if body.starts_with('[') {
        if let Some(end) = body.find(']') {
            if time_s.is_none() {
                time_s = body[1..end].parse::<f64>().ok();
            }
            body = body[end + 1..].trim_start();
        }
    }
    let tokens: Vec<&str> = body.split_whitespace().collect();
    let at = tokens.iter().position(|t| *t == "offset")?;
    let label = tokens[..at].join(" ");
    let offset_ns = tokens.get(at + 1)?.parse::<f64>().ok()?;
    let state_tok = tokens.get(at + 2)?;
    let state = state_tok.strip_prefix('s')?.parse::<u8>().ok()?;
    if *tokens.get(at + 3)? != "freq" {
        return None;
    }
    let freq_ppb = tokens
        .get(at + 4)?
        .trim_start_matches('+')
        .parse::<f64>()
        .ok()?;
    let delay_ns = tokens
        .iter()
        .position(|t| *t == "delay")
        .filter(|i| *i > at + 4)
        .and_then(|i| tokens.get(i + 1))
        .and_then(|t| t.parse::<f64>().ok());
    Some(LogSample {
        program,
        time_s,
        label,
        offset_ns,
        state,
        freq_ppb,
        delay_ns,
    })
}

fn is_summary(line: &str) -> bool {
    program_of(line).is_some() && line.contains(" rms ") && line.contains(" max ")
}

/// Parses a whole log, keeping the lines whose label contains `label`
/// (all of them for `None`): a ts2phc or phc2sys log may steer several
/// clocks.
pub fn parse(text: &str, label: Option<&str>) -> Log {
    let mut log = Log::default();
    let mut steps: Option<u64> = None;
    for line in text.lines() {
        if let Some((mut s, n)) = parse_anyway(line) {
            s.state = match steps {
                None => 0,
                Some(before) if n > before => 1,
                Some(_) => 2,
            };
            steps = Some(n);
            if label.is_none_or(|l| s.label.contains(l)) {
                log.samples.push(s);
            }
        } else if let Some(s) = parse_line(line) {
            if label.is_none_or(|l| s.label.contains(l)) {
                log.samples.push(s);
            }
        } else if is_summary(line) {
            log.summary_lines += 1;
        }
    }
    log
}

/// How to read a log's timing and steering.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ReplayConfig {
    /// The sample interval, seconds; `None` to take the median spacing of
    /// the log's times, rounded to a power of two.
    pub interval_s: Option<f64>,
    /// Put each time on the interval's grid (the logs print milliseconds;
    /// Syncs come on the leader's grid).
    pub snap_to_grid: bool,
    /// Whether the clock was left free-running; `None` to decide from the
    /// states (no `s1` or `s2` at all: free-running).
    pub free_running: Option<bool>,
    /// The stamp source to tell the servos.
    pub source: StampSource,
    /// The window of the two-sided line fit that stands in for the truth,
    /// seconds (see [`FreeRun::reference_ns`]).
    pub smooth_s: f64,
}

impl Default for ReplayConfig {
    fn default() -> Self {
        ReplayConfig {
            interval_s: None,
            snap_to_grid: true,
            free_running: None,
            source: StampSource::Hardware,
            smooth_s: 16.0,
        }
    }
}

/// A recorded clock with linuxptp's steering taken out.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct FreeRun {
    /// Seconds from the first sample.
    pub t_s: Vec<f64>,
    /// The offset the clock would have shown with no steering since the
    /// first sample, ns (measurement noise included).
    pub offset_ns: Vec<f64>,
    /// The delay printed, ns.
    pub delay_ns: Vec<Option<f64>>,
    /// The offsets as recorded (under linuxptp's steering), ns.
    pub recorded_ns: Vec<f64>,
    /// The interval used, seconds.
    pub interval_s: f64,
    /// Whether the log was taken as free-running.
    pub free_running: bool,
    /// The frequency adjustment set when the log starts, ppb (positive =
    /// faster; 0 for a free-running log): build the servos to replay with
    /// it as their current frequency.
    pub start_freq_ppb: f64,
    /// A two-sided straight-line fit to `offset_ns` over
    /// [`ReplayConfig::smooth_s`] around each sample: the best available stand-in for the
    /// clock's true unsteered error, since no causal servo can do better
    /// than an average that also sees the future. A servo's error against
    /// it ([`ReplayRun::error_ns`]) counts wander faster than the window
    /// as noise; the measured offsets count noise a servo chases as
    /// accuracy (a servo that follows every sample shows small measured
    /// offsets and a large error). Both are reported.
    pub reference_ns: Vec<f64>,
    /// linuxptp's own error against the same reference, ns.
    pub recorded_error_ns: Vec<f64>,
}

/// The interval of a log: the median spacing, rounded to a power of two.
pub fn detect_interval(samples: &[LogSample]) -> Option<f64> {
    let mut d: Vec<f64> = samples
        .windows(2)
        .filter_map(|w| Some(w[1].time_s? - w[0].time_s?))
        .filter(|d| *d > 0.0)
        .collect();
    if d.is_empty() {
        return None;
    }
    d.sort_by(|a, b| a.total_cmp(b));
    let median = d[d.len() / 2];
    let mut p = 1.0f64 / 1024.0;
    while p * 1.414 < median && p < 1024.0 {
        p *= 2.0;
    }
    Some(p)
}

/// Takes linuxptp's steering out of a log. See the module documentation.
pub fn reconstruct(log: &Log, cfg: &ReplayConfig) -> FreeRun {
    let s = &log.samples;
    let interval = cfg.interval_s.or_else(|| detect_interval(s)).unwrap_or(1.0);
    let free_running = cfg
        .free_running
        .unwrap_or_else(|| s.iter().all(|x| x.state == 0));
    let t0 = s.first().and_then(|x| x.time_s).unwrap_or(0.0);
    let mut out = FreeRun {
        interval_s: interval,
        free_running,
        ..FreeRun::default()
    };
    let mut applied = s.first().map_or(0.0, |x| -x.freq_ppb);
    if free_running {
        applied = 0.0;
    }
    let base_applied = applied;
    out.start_freq_ppb = base_applied;
    let mut control = 0.0; // phase put in by linuxptp beyond the initial frequency, ns
    let mut prev_t: Option<f64> = None;
    for (k, x) in s.iter().enumerate() {
        let mut t = x.time_s.map_or(k as f64 * interval, |v| v - t0);
        if cfg.snap_to_grid {
            t = round_to(t / interval) * interval;
        }
        if let Some(p) = prev_t {
            if !free_running {
                control += (applied - base_applied) * (t - p);
            }
        }
        prev_t = Some(t);
        out.t_s.push(t);
        out.recorded_ns.push(x.offset_ns);
        out.offset_ns.push(x.offset_ns - control);
        out.delay_ns.push(x.delay_ns);
        if !free_running {
            match x.state {
                1 => {
                    control -= x.offset_ns;
                    applied = -x.freq_ppb;
                }
                2..=4 => applied = -x.freq_ppb,
                _ => {}
            }
        }
    }
    let half = (cfg.smooth_s / interval / 2.0) as usize;
    out.reference_ns = centred_line(&out.offset_ns, half);
    out.recorded_error_ns = out
        .recorded_ns
        .iter()
        .zip(&out.offset_ns)
        .zip(&out.reference_ns)
        .map(|((rec, free), reference)| rec - (free - reference))
        .collect();
    out
}

/// A straight line fitted over `half` samples each side (fewer at the
/// ends), read at the middle: a moving average that a frequency offset
/// (a ramp of phase) does not bias, even at the ends.
fn centred_line(x: &[f64], half: usize) -> Vec<f64> {
    let n = x.len();
    // Prefix sums of x and of j*x, with j counted from the window's start
    // to keep the numbers small: sum over [a, b) of (j - a) x_j.
    let mut px = Vec::with_capacity(n + 1);
    let mut pjx = Vec::with_capacity(n + 1);
    px.push(0.0);
    pjx.push(0.0);
    for (j, v) in x.iter().enumerate() {
        px.push(px[j] + v);
        pjx.push(pjx[j] + j as f64 * v);
    }
    (0..n)
        .map(|i| {
            let a = i.saturating_sub(half);
            let b = (i + half + 1).min(n);
            let m = (b - a) as f64;
            if m < 3.0 {
                return x[i];
            }
            let sx = px[b] - px[a];
            let sjx = (pjx[b] - pjx[a]) - a as f64 * sx;
            // j - a runs 0..m: its sum and sum of squares.
            let sj = m * (m - 1.0) / 2.0;
            let sjj = (m - 1.0) * m * (2.0 * m - 1.0) / 6.0;
            let slope = (m * sjx - sj * sx) / (m * sjj - sj * sj);
            let mean = sx / m;
            mean + slope * ((i - a) as f64 - sj / m)
        })
        .collect()
}

fn round_to(x: f64) -> f64 {
    if x >= 0.0 {
        ((x + 0.5) as i64) as f64
    } else {
        ((x - 0.5) as i64) as f64
    }
}

/// A servo's run over a reconstructed clock.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ReplayRun {
    /// The offsets the servo would have measured, ns.
    pub offset_ns: Vec<f64>,
    /// Its error against the reference ([`FreeRun::reference_ns`]), ns.
    pub error_ns: Vec<f64>,
    /// The frequency it set after each, ppb (positive = faster).
    pub freq_ppb: Vec<f64>,
    /// Its decisions' states.
    pub states: Vec<ServoState>,
}

/// Runs `servo` on a reconstructed clock, closing the loop again.
///
/// The free-running reference is the clock with the frequency it had when
/// the log started (linuxptp's adjustment then): build `servo` with
/// [`FreeRun::start_freq_ppb`] as its current frequency.
pub fn replay(free: &FreeRun, servo: &mut dyn Servo, source: StampSource) -> ReplayRun {
    servo.set_interval(free.interval_s);
    let start_freq = servo.freq_ppb();
    let mut run = ReplayRun::default();
    let mut control = 0.0;
    let mut stepped = 0.0;
    let mut applied = start_freq;
    for k in 0..free.t_s.len() {
        if k > 0 {
            control += (applied - start_freq) * (free.t_s[k] - free.t_s[k - 1]);
        }
        let offset = free.offset_ns[k] + control;
        run.error_ns.push(free.reference_ns[k] + control);
        let local_ns = (free.t_s[k] * 1e9 + stepped) as i64;
        let d = servo.sample(&Sample {
            local_ns,
            offset_ns: offset,
            delay_ns: free.delay_ns[k],
            source,
        });
        if d.state == ServoState::Jump {
            control += d.step_ns;
            stepped += d.step_ns;
        }
        applied = d.freq_ppb;
        run.offset_ns.push(offset);
        run.freq_ppb.push(d.freq_ppb);
        run.states.push(d.state);
    }
    run
}

/// How well [`PiServo`] repeats linuxptp's own outputs on its own inputs.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Echo {
    /// Samples compared.
    pub samples: usize,
    /// Largest |our freq - linuxptp's freq|, ppb.
    pub max_diff_ppb: f64,
    /// RMS of the same, ppb.
    pub rms_diff_ppb: f64,
    /// Samples where the state differed.
    pub state_mismatches: usize,
}

/// Feeds the recorded offsets, open loop, to a [`PiServo`] with ptp4l's
/// defaults and compares its outputs with the `freq` printed.
pub fn echo_pi(log: &Log, cfg: &ReplayConfig, pi: PiConfig) -> Echo {
    let free = reconstruct(log, cfg);
    let s = &log.samples;
    let Some(first) = s.first() else {
        return Echo::default();
    };
    let mut servo = PiServo::new(pi, cfg.source, -first.freq_ppb);
    servo.set_interval(free.interval_s);
    let mut echo = Echo::default();
    let mut sum2 = 0.0;
    let mut stepped = 0.0;
    for (k, x) in s.iter().enumerate() {
        let d = servo.sample(&Sample {
            local_ns: (free.t_s[k] * 1e9 + stepped) as i64,
            offset_ns: x.offset_ns,
            delay_ns: x.delay_ns,
            source: cfg.source,
        });
        if x.state == 1 {
            stepped -= x.offset_ns;
        }
        let ours = -d.freq_ppb;
        let diff = (ours - x.freq_ppb).abs();
        echo.samples += 1;
        sum2 += diff * diff;
        echo.max_diff_ppb = echo.max_diff_ppb.max(diff);
        let ours_state = match d.state {
            ServoState::Unlocked => 0,
            ServoState::Jump => 1,
            ServoState::Locked => 2,
        };
        let theirs = if x.state >= 2 { 2 } else { x.state };
        if ours_state != theirs {
            echo.state_mismatches += 1;
        }
    }
    echo.rms_diff_ppb = (sum2 / echo.samples.max(1) as f64).sqrt();
    echo
}

/// Figures for a series of measured offsets (no truth is known in a
/// replay: these include the measurement noise, the same for every
/// servo), after `warmup_s`.
pub fn summarize_offsets(offsets: &[f64], freq: &[f64], interval_s: f64, warmup_s: f64) -> Summary {
    summarize(
        offsets,
        freq,
        interval_s,
        warmup_s,
        offsets.len() as f64 * interval_s,
    )
}

/// One line as ptp4l prints it (stdout form), for writing simulated runs
/// as logs. `freq_set_ppb` is the adjustment set (positive = faster);
/// ptp4l prints its opposite.
pub fn ptp4l_line(
    t_s: f64,
    offset_ns: f64,
    state: ServoState,
    freq_set_ppb: f64,
    delay_ns: f64,
) -> String {
    let s = match state {
        ServoState::Unlocked => 0,
        ServoState::Jump => 1,
        ServoState::Locked => 2,
    };
    format!(
        "ptp4l[{t_s:.3}]: master offset {:10} s{s} freq {:+7.0} path delay {:9}",
        round_to(offset_ns) as i64,
        -freq_set_ppb,
        round_to(delay_ns) as i64
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_each_programs_lines() {
        let a = parse_line(
            "ptp4l[5678.901]: master offset        -12 s2 freq   +1234 path delay       567",
        )
        .unwrap();
        assert_eq!(a.program, Program::Ptp4l);
        assert_eq!(a.time_s, Some(5678.901));
        assert_eq!(a.label, "master");
        assert_eq!(
            (a.offset_ns, a.state, a.freq_ppb, a.delay_ns),
            (-12.0, 2, 1234.0, Some(567.0))
        );

        let b = parse_line("Dec 22 10:00:00 gm ts2phc[812]: [5678.000] /dev/ptp0 offset          3 s2 freq      -5").unwrap();
        assert_eq!(b.program, Program::Ts2phc);
        assert_eq!(b.time_s, Some(5678.0));
        assert_eq!(b.label, "/dev/ptp0");
        assert_eq!((b.offset_ns, b.freq_ppb, b.delay_ns), (3.0, -5.0, None));

        let c = parse_line(
            "phc2sys[5678.250]: CLOCK_REALTIME phc offset   -20 s2 freq +4321 delay   990",
        )
        .unwrap();
        assert_eq!(c.label, "CLOCK_REALTIME phc");
        assert_eq!(c.delay_ns, Some(990.0));

        assert!(parse_line(
            "ptp4l[1.0]: port 1 (eth0): UNCALIBRATED to SLAVE on MASTER_CLOCK_SELECTED"
        )
        .is_none());
        let log = parse(
            "ptp4l[2.0]: rms    5 max   10 freq  +100 +/-   2 delay   500 +/-   1\n",
            None,
        );
        assert_eq!(log.summary_lines, 1);
    }

    #[test]
    fn the_reference_follows_a_ramp_to_the_ends() {
        let x: Vec<f64> = (0..100).map(|j| 3.0 * j as f64 + 7.0).collect();
        let r = centred_line(&x, 10);
        for (a, b) in r.iter().zip(&x) {
            assert!((a - b).abs() < 1e-9, "{a} {b}");
        }
    }

    #[test]
    fn the_interval_is_found_from_the_times() {
        let log = parse(
            "ptp4l[0.000]: master offset 1 s2 freq +0 path delay 1\n\
             ptp4l[0.126]: master offset 1 s2 freq +0 path delay 1\n\
             ptp4l[0.249]: master offset 1 s2 freq +0 path delay 1\n\
             ptp4l[0.375]: master offset 1 s2 freq +0 path delay 1\n",
            None,
        );
        assert_eq!(detect_interval(&log.samples), Some(0.125));
    }
}
