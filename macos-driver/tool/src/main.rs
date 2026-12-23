// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! `anyway-card`: bench tool for the installed Anyway Card.

use anyway_card::control::{
    clear_names, names_raw, plugin_status, plugin_version, set_channels, set_names, ControlError,
    NameLists,
};
use anyway_card::names::parse_line;
use anyway_card::{AttachError, Card, Reconfigured, DEFAULT_INPUT_LEAD, DEFAULT_OUTPUT_LAG};
use anyway_card_tool::{
    db, guard_block, make_thread_real_time, make_thread_standard, peak, tone_block, Peaks,
    MAX_CHANNELS,
};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const USAGE: &str = "usage:
  anyway-card status
  anyway-card channels <in> <out>
  anyway-card names                (print the channel names)
  anyway-card names clear
  anyway-card names i1=L o2=Sub    (i = input, o = output, channels from 1; an empty name clears one)
  anyway-card tone [--level <dBFS, default -20>] [--hz <default 1000>] [--channel <n from 1, default all>]
  anyway-card meter                (read-only: works beside another program that owns the card)
  anyway-card loop
  anyway-card clock <ppm, -1000 to 1000>
  anyway-card forget-memory        (as _coreaudiod or root, after an uninstall: removes the memory the plug-in left)";

/// Most frames one pass of the loop handles; a longer stall catches up over
/// several passes.
const MAX_BLOCK: u64 = 4_800;
/// A gap this long (one second) is skipped, not played through.
const SKIP_GAP: u64 = 48_000;

static STOP: AtomicBool = AtomicBool::new(false);

extern "C" fn on_signal(_: libc::c_int) {
    STOP.store(true, Ordering::Relaxed);
}

fn install_signal_handlers() {
    let handler = on_signal as extern "C" fn(libc::c_int) as libc::sighandler_t;
    unsafe {
        libc::signal(libc::SIGINT, handler);
        libc::signal(libc::SIGTERM, handler);
    }
}

enum Mode {
    Tone {
        hz: f64,
        level_db: f64,
        only: Option<usize>,
    },
    Meter,
    Loop,
    Clock,
}

impl Mode {
    /// Whether this mode owns the card (claims it, publishes its clock,
    /// writes its input). The meter only watches: it reads what programs
    /// play beside whichever program owns the card, or with none.
    fn owns(&self) -> bool {
        !matches!(self, Mode::Meter)
    }
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let code = match run(&args) {
        Ok(code) => code,
        Err(Fail::Usage(why)) => {
            eprintln!("{why}\n{USAGE}");
            2
        }
        Err(Fail::Other(why)) => {
            eprintln!("{why}");
            1
        }
    };
    std::process::exit(code);
}

enum Fail {
    Usage(String),
    Other(String),
}

fn usage<T>(why: impl Into<String>) -> Result<T, Fail> {
    Err(Fail::Usage(why.into()))
}

fn number(text: &str, what: &str) -> Result<f64, Fail> {
    match text.parse::<f64>() {
        Ok(v) if v.is_finite() => Ok(v),
        _ => usage(format!("{what}: \"{text}\" is not a number")),
    }
}

fn run(args: &[String]) -> Result<i32, Fail> {
    let rest: Vec<&str> = args.iter().skip(1).map(String::as_str).collect();
    match args.first().map(String::as_str) {
        Some("status") if rest.is_empty() => Ok(status()),
        Some("forget-memory") if rest.is_empty() => match anyway_card::remove_left_memory() {
            Ok(true) => {
                println!("removed the memory the plug-in left");
                Ok(0)
            }
            Ok(false) => {
                println!("the plug-in left no memory");
                Ok(0)
            }
            Err(e) => Err(Fail::Other(format!(
                "could not remove the memory the plug-in left: {e}"
            ))),
        },
        Some("channels") => {
            let [i, o] = rest[..] else {
                return usage("channels needs <in> and <out>");
            };
            let parse = |t: &str| {
                t.parse::<u32>()
                    .or_else(|_| usage(format!("\"{t}\" is not a channel count")))
            };
            let (i, o) = (parse(i)?, parse(o)?);
            match set_channels(i, o) {
                Ok(()) => {
                    println!("asked the card for {i} in, {o} out");
                    Ok(0)
                }
                Err(e) => Err(Fail::Other(e.to_string())),
            }
        }
        Some("names") => names_command(&rest),
        Some("tone") => {
            let (mut hz, mut level_db, mut only) = (1000.0, -20.0, None);
            let mut it = rest.into_iter();
            while let Some(flag) = it.next() {
                let Some(value) = it.next() else {
                    return usage(format!("{flag} needs a value"));
                };
                match flag {
                    "--level" => level_db = number(value, "--level")?,
                    "--hz" => hz = number(value, "--hz")?,
                    "--channel" => match value.parse::<usize>() {
                        Ok(n) if n >= 1 => only = Some(n - 1),
                        _ => {
                            return usage(format!(
                                "--channel: \"{value}\" is not a channel number from 1"
                            ))
                        }
                    },
                    _ => return usage(format!("unknown option {flag}")),
                }
            }
            if level_db > 0.0 {
                return usage("--level must be 0 dBFS or lower");
            }
            if !(hz > 0.0 && hz < 24_000.0) {
                return usage("--hz must be above 0 and below 24000");
            }
            println!(
                "tone: {hz} Hz at {level_db} dBFS on {}; Ctrl-C to stop",
                match only {
                    Some(n) => format!("input channel {}", n + 1),
                    None => "every input channel".to_string(),
                }
            );
            Ok(card_loop(Mode::Tone { hz, level_db, only }, 1.0))
        }
        Some("meter") if rest.is_empty() => {
            println!("metering the card's outputs (read-only); Ctrl-C to stop");
            Ok(card_loop(Mode::Meter, 1.0))
        }
        Some("loop") if rest.is_empty() => {
            println!("looping output n to input n; Ctrl-C to stop");
            Ok(card_loop(Mode::Loop, 1.0))
        }
        Some("clock") => {
            let [t] = rest[..] else {
                return usage("clock needs <ppm>");
            };
            let ppm = number(t, "ppm")?;
            if ppm.abs() > 1000.0 {
                return usage("ppm must be within 1000 either way");
            }
            println!("running the card {ppm:+} ppm; Ctrl-C to stop");
            Ok(card_loop(Mode::Clock, 1.0 + ppm / 1e6))
        }
        _ => usage("unknown command"),
    }
}

/// Channel names from the command line: `i<N>=<name>` or `o<N>=<name>`,
/// each through the same rules the card applies.
fn names_from_args(args: &[&str]) -> Result<NameLists, String> {
    let (mut inputs, mut outputs) = (Vec::new(), Vec::new());
    for arg in args {
        match parse_line(arg) {
            Some((true, n, name)) => inputs.push((n, name)),
            Some((false, n, name)) => outputs.push((n, name)),
            None => {
                return Err(format!(
                    "\"{arg}\" is not i<channel>=<name> or o<channel>=<name> (channels 1 to 256, names up to 63 bytes, no control characters)"
                ))
            }
        }
    }
    Ok((inputs, outputs))
}

/// `names`: prints, clears or sets the channel names. Talks to Core Audio
/// only; attaches to nothing.
fn names_command(rest: &[&str]) -> Result<i32, Fail> {
    let fail = |e: ControlError| Fail::Other(e.to_string());
    match rest {
        [] => {
            // What the card says, as it says it.
            let text = names_raw().map_err(fail)?;
            println!(
                "{}",
                if text.is_empty() {
                    "no channel names set"
                } else {
                    &text
                }
            );
        }
        ["clear"] => {
            clear_names().map_err(fail)?;
            println!("cleared the channel names");
        }
        args => {
            let (i, o) = names_from_args(args).or_else(usage)?;
            set_names(&i, &o).map_err(fail)?;
            println!("named {} channel(s)", i.len() + o.len());
        }
    }
    Ok(0)
}

fn status() -> i32 {
    let card = match Card::watch() {
        Ok(card) => card,
        Err(e) => {
            eprintln!("{e}");
            return 1;
        }
    };
    let s = card.status();
    println!("installed: yes");
    println!(
        "channels: {} in, {} out (generation {})",
        s.inputs, s.outputs, s.generation
    );
    println!(
        "owner: {}",
        s.owner
            .map_or("none".to_string(), |p| format!("process {p}"))
    );
    println!(
        "heads: output {}, input {}; input frames missing {}",
        s.output_head, s.input_head, s.input_missing
    );
    println!("rate: {:+.1} ppm; frame now {:.0}", s.ppm, card.frame_now());
    match plugin_status() {
        Ok(text) => println!("plug-in says: {text}"),
        Err(e) => println!("plug-in status: {e}"),
    }
    match plugin_version() {
        Ok(Some(v)) => println!(
            "plug-in version: {}, layouts {} to {}",
            v.version, v.layouts.0, v.layouts.1
        ),
        Ok(None) => println!("plug-in version: not given (a build before the version property)"),
        Err(e) => println!("plug-in version: {e}"),
    }
    0
}

/// Where the loop has got to on this attachment. The buffers are sized at
/// start for the largest block and channel count, so the loop never
/// allocates.
struct State {
    next_in: Option<u64>,
    next_out: Option<u64>,
    buf: Vec<f32>,
    back: Vec<f32>,
}

impl State {
    fn new() -> State {
        let most = MAX_BLOCK as usize * MAX_CHANNELS;
        State {
            next_in: None,
            next_out: None,
            buf: vec![0.0; most],
            back: vec![0.0; most],
        }
    }

    fn restart(&mut self) {
        self.next_in = None;
        self.next_out = None;
    }
}

/// What the loop thread hands the printing thread.
#[derive(Default)]
struct Shared {
    /// Meter mode: the peak of each output since the last line.
    peaks: Peaks,
    /// Output channels as attached, for the meter line.
    outs: AtomicUsize,
    /// A message to print, set only off the real-time policy.
    note: Mutex<Option<String>>,
    done: AtomicBool,
    /// Loop mode: samples clamped to full scale, and samples that were not
    /// numbers made silence, on their way back to the inputs.
    clamped: AtomicU64,
    non_finite: AtomicU64,
}

impl Shared {
    fn note(&self, text: String) {
        *self.note.lock().unwrap_or_else(|e| e.into_inner()) = Some(text);
    }

    fn take_note(&self) -> Option<String> {
        self.note.lock().unwrap_or_else(|e| e.into_inner()).take()
    }
}

/// The next stretch of frames to handle up to `to`, advancing `next`; the
/// first call starts at `to`.
fn span(next: &mut Option<u64>, to: u64) -> Option<(u64, usize)> {
    let mut from = *next.get_or_insert(to);
    if to.saturating_sub(from) > SKIP_GAP {
        from = to;
    }
    if to <= from {
        *next = Some(from);
        return None;
    }
    let n = (to - from).min(MAX_BLOCK);
    *next = Some(from + n);
    Some((from, n as usize))
}

/// One pass: feed or drain whatever the card is ready for. No allocation,
/// no formatting, no printing: it runs on the real-time thread.
fn step(card: &Card, mode: &Mode, st: &mut State, sh: &Shared) -> Result<(), Reconfigured> {
    let (ins, outs) = card.channels();
    let now = card.frame_now() as u64;
    match mode {
        Mode::Clock => {}
        Mode::Tone { hz, level_db, only } => {
            if let Some((from, n)) = span(&mut st.next_in, now + DEFAULT_INPUT_LEAD) {
                let buf = &mut st.buf[..n * ins];
                tone_block(from, n, ins, *only, *hz, *level_db, buf);
                card.write_input(from, buf)?;
            }
        }
        Mode::Meter | Mode::Loop => {
            let to = now.saturating_sub(DEFAULT_OUTPUT_LAG);
            if let Some((from, n)) = span(&mut st.next_out, to) {
                let buf = &mut st.buf[..n * outs];
                card.read_output(from, buf)?;
                if matches!(mode, Mode::Meter) {
                    sh.outs.store(outs, Ordering::Relaxed);
                    for c in 0..outs {
                        sh.peaks.note(c, peak(buf, outs, c));
                    }
                } else {
                    // Output frame f comes back as input frame f + lead + lag,
                    // the card's own position plus the input lead.
                    let back = &mut st.back[..n * ins];
                    back.fill(0.0);
                    for c in 0..ins.min(outs) {
                        for i in 0..n {
                            back[i * ins + c] = buf[i * outs + c];
                        }
                    }
                    let (clamped, non_finite) = guard_block(back);
                    if clamped > 0 {
                        sh.clamped.fetch_add(clamped, Ordering::Relaxed);
                    }
                    if non_finite > 0 {
                        sh.non_finite.fetch_add(non_finite, Ordering::Relaxed);
                    }
                    card.write_input(from + DEFAULT_INPUT_LEAD + DEFAULT_OUTPUT_LAG, back)?;
                }
            }
        }
    }
    Ok(())
}

/// Each pass of an owner runs every millisecond and must not fall behind the
/// card's input lead (3 ms) when the Mac is busy.
fn real_time(sh: &Shared) {
    if let Err(e) = make_thread_real_time(1_000_000, 250_000) {
        sh.note(format!(
            "could not make the loop real-time (kern_return {e}); it may fall behind when the Mac is busy"
        ));
    }
}

/// The loop thread: runs until Ctrl-C; the exit code.
///
/// An owner's loop runs as a real-time thread. A watcher's (the meter) does
/// not: it only reads, so a late pass can only delay or drop peaks from its
/// own reading (frames the output ring has already overwritten read as
/// silence, never as wrong samples) and cannot harm what any program hears;
/// on the ordinary policy it does not compete with the owner's real-time
/// thread either. A watcher never publishes the clock.
fn run_loop(mut card: Card, mode: Mode, ratio: f64, sh: &Shared) -> i32 {
    let mut st = State::new();
    let owns = mode.owns();
    if owns {
        real_time(sh);
    }
    let mut complained = false;
    while !STOP.load(Ordering::Relaxed) {
        if owns {
            card.publish_clock(ratio);
        }
        if step(&card, &mode, &mut st, sh).is_err() {
            // Re-attaching blocks, allocates and makes system calls: do it
            // on the ordinary policy, then go back to real time.
            if owns {
                let _ = make_thread_standard();
            }
            match card.reattach() {
                Ok(()) => {
                    st.restart();
                    complained = false;
                    if owns {
                        card.publish_clock(ratio);
                    }
                }
                Err(e @ AttachError::Busy { .. }) => {
                    sh.note(e.to_string());
                    return 1;
                }
                Err(e) => {
                    // Core Audio may be mid-restart: keep trying.
                    if !complained {
                        sh.note(format!("waiting for the card: {e}"));
                        complained = true;
                    }
                }
            }
            if owns {
                real_time(sh);
            }
        }
        std::thread::sleep(Duration::from_millis(1));
    }
    0
}

/// Owns the card (or, for the meter, watches it), runs the loop on its own
/// thread until Ctrl-C, and prints from this one; the exit code.
fn card_loop(mode: Mode, ratio: f64) -> i32 {
    install_signal_handlers();
    let attached = if mode.owns() {
        Card::own()
    } else {
        Card::watch()
    };
    let card = match attached {
        Ok(card) => card,
        Err(e) => {
            eprintln!("{e}");
            return 1;
        }
    };
    let meter = matches!(mode, Mode::Meter);
    let sh = Arc::new(Shared::default());
    let worker = {
        let sh = Arc::clone(&sh);
        std::thread::spawn(move || {
            let code = run_loop(card, mode, ratio, &sh);
            sh.done.store(true, Ordering::Release);
            code
        })
    };
    watch(worker, &sh, meter)
}

/// Prints for the loop thread until it ends, by itself or by failing
/// (a panic, after which it never says it is done); the exit code.
fn watch(worker: std::thread::JoinHandle<i32>, sh: &Shared, meter: bool) -> i32 {
    let mut last_print = Instant::now();
    while !sh.done.load(Ordering::Acquire) && !worker.is_finished() {
        std::thread::sleep(Duration::from_millis(20));
        if let Some(text) = sh.take_note() {
            eprintln!("{text}");
        }
        if meter && last_print.elapsed() >= Duration::from_secs(1) {
            last_print = Instant::now();
            let line: Vec<String> = (0..sh.outs.load(Ordering::Relaxed))
                .map(|c| format!("{}: {:.1}", c + 1, db(sh.peaks.take(c))))
                .collect();
            println!("peak dBFS  {}", line.join("  "));
        }
    }
    let code = match worker.join() {
        Ok(code) => code,
        Err(_) => {
            eprintln!(
                "the card's loop failed (its thread panicked); stopped, and the card is released"
            );
            1
        }
    };
    if let Some(text) = sh.take_note() {
        eprintln!("{text}");
    }
    let (clamped, non_finite) = (
        sh.clamped.load(Ordering::Relaxed),
        sh.non_finite.load(Ordering::Relaxed),
    );
    if clamped > 0 || non_finite > 0 {
        eprintln!("looped back: {clamped} samples clamped, {non_finite} non-finite");
    }
    code
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn name_arguments() {
        let args = |a: &[&str]| names_from_args(a);
        let (i, o) = args(&["i1=L", "o2=Sub", "i3="]).unwrap_or_else(|_| panic!("parses"));
        assert_eq!(
            (i, o),
            (
                vec![(1, "L".to_string()), (3, String::new())],
                vec![(2, "Sub".to_string())]
            )
        );
        // A name may hold spaces and an equals sign.
        let (i, _) = args(&["i4=Front Left=1"]).unwrap_or_else(|_| panic!("parses"));
        assert_eq!(i, vec![(4, "Front Left=1".to_string())]);
        for bad in [
            &["L"][..],
            &["x1=L"],
            &["i=L"],
            &["i0x=L"],
            &["i+1=L"],
            &["i-1=L"],
            &["i99999999999=L"],
            &["i1=L", "o"],
            &["i1=a\rb"],
        ] {
            assert!(args(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn a_loop_thread_that_panics_ends_the_tool_with_a_failure() {
        let sh = Shared::default();
        let worker = std::thread::spawn(|| -> i32 { panic!("the loop fails") });
        assert_eq!(watch(worker, &sh, false), 1);
        let sh = Shared::default();
        sh.done.store(true, Ordering::Release);
        assert_eq!(watch(std::thread::spawn(|| 0), &sh, false), 0);
    }

    #[test]
    fn only_the_meter_watches() {
        assert!(!Mode::Meter.owns());
        assert!(Mode::Loop.owns());
        assert!(Mode::Clock.owns());
        assert!(Mode::Tone {
            hz: 1000.0,
            level_db: -80.0,
            only: None
        }
        .owns());
    }
}
