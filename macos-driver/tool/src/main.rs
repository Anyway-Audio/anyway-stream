//! `paradiso-card`: bench tool for the installed Paradiso sound card.

use paradiso_card::control::{plugin_status, set_channels};
use paradiso_card::{AttachError, Card, Reconfigured, DEFAULT_INPUT_LEAD, DEFAULT_OUTPUT_LAG};
use paradiso_card_tool::{make_thread_real_time, peak_db, tone_block};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

const USAGE: &str = "usage:
  paradiso-card status
  paradiso-card channels <in> <out>
  paradiso-card tone [--level <dBFS, default -20>] [--hz <default 1000>] [--channel <n from 1, default all>]
  paradiso-card meter
  paradiso-card loop
  paradiso-card clock <ppm, -1000 to 1000>";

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
    Tone { hz: f64, level_db: f64, only: Option<usize> },
    Meter,
    Loop,
    Clock,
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
        Some("channels") => {
            let [i, o] = rest[..] else { return usage("channels needs <in> and <out>") };
            let parse = |t: &str| {
                t.parse::<u32>().or_else(|_| usage(format!("\"{t}\" is not a channel count")))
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
        Some("tone") => {
            let (mut hz, mut level_db, mut only) = (1000.0, -20.0, None);
            let mut it = rest.into_iter();
            while let Some(flag) = it.next() {
                let Some(value) = it.next() else { return usage(format!("{flag} needs a value")) };
                match flag {
                    "--level" => level_db = number(value, "--level")?,
                    "--hz" => hz = number(value, "--hz")?,
                    "--channel" => match value.parse::<usize>() {
                        Ok(n) if n >= 1 => only = Some(n - 1),
                        _ => return usage(format!("--channel: \"{value}\" is not a channel number from 1")),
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
            println!("tone: {hz} Hz at {level_db} dBFS on {}; Ctrl-C to stop", match only {
                Some(n) => format!("input channel {}", n + 1),
                None => "every input channel".to_string(),
            });
            Ok(own_loop(Mode::Tone { hz, level_db, only }, 1.0))
        }
        Some("meter") if rest.is_empty() => Ok(own_loop(Mode::Meter, 1.0)),
        Some("loop") if rest.is_empty() => {
            println!("looping output n to input n; Ctrl-C to stop");
            Ok(own_loop(Mode::Loop, 1.0))
        }
        Some("clock") => {
            let [t] = rest[..] else { return usage("clock needs <ppm>") };
            let ppm = number(t, "ppm")?;
            if ppm.abs() > 1000.0 {
                return usage("ppm must be within 1000 either way");
            }
            println!("running the card {ppm:+} ppm; Ctrl-C to stop");
            Ok(own_loop(Mode::Clock, 1.0 + ppm / 1e6))
        }
        _ => usage("unknown command"),
    }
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
    println!("channels: {} in, {} out (generation {})", s.inputs, s.outputs, s.generation);
    println!("owner: {}", s.owner.map_or("none".to_string(), |p| format!("process {p}")));
    println!(
        "heads: output {}, input {}; input frames missing {}",
        s.output_head, s.input_head, s.input_missing
    );
    println!("rate: {:+.1} ppm; frame now {:.0}", s.ppm, card.frame_now());
    match plugin_status() {
        Ok(text) => println!("plug-in says: {text}"),
        Err(e) => println!("plug-in status: {e}"),
    }
    0
}

/// Where the loop has got to on this attachment, and what it measures.
#[derive(Default)]
struct State {
    next_in: Option<u64>,
    next_out: Option<u64>,
    buf: Vec<f32>,
    back: Vec<f32>,
    peaks: Vec<f64>,
}

impl State {
    fn restart(&mut self) {
        self.next_in = None;
        self.next_out = None;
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

/// One pass: feed or drain whatever the card is ready for.
fn step(card: &Card, mode: &Mode, st: &mut State) -> Result<(), Reconfigured> {
    let (ins, outs) = card.channels();
    let now = card.frame_now() as u64;
    match mode {
        Mode::Clock => {}
        Mode::Tone { hz, level_db, only } => {
            if let Some((from, n)) = span(&mut st.next_in, now + DEFAULT_INPUT_LEAD) {
                st.buf.resize(n * ins, 0.0);
                tone_block(from, n, ins, *only, *hz, *level_db, &mut st.buf);
                card.write_input(from, &st.buf)?;
            }
        }
        Mode::Meter | Mode::Loop => {
            let to = now.saturating_sub(DEFAULT_OUTPUT_LAG);
            if let Some((from, n)) = span(&mut st.next_out, to) {
                st.buf.resize(n * outs, 0.0);
                card.read_output(from, &mut st.buf)?;
                if matches!(mode, Mode::Meter) {
                    st.peaks.resize(outs, f64::NEG_INFINITY);
                    for (c, p) in st.peaks.iter_mut().enumerate() {
                        *p = p.max(peak_db(&st.buf, outs, c));
                    }
                } else {
                    // Output frame f comes back as input frame f + lead + lag,
                    // the card's own position plus the input lead.
                    st.back.clear();
                    st.back.resize(n * ins, 0.0);
                    for c in 0..ins.min(outs) {
                        for i in 0..n {
                            st.back[i * ins + c] = st.buf[i * outs + c];
                        }
                    }
                    card.write_input(from + DEFAULT_INPUT_LEAD + DEFAULT_OUTPUT_LAG, &st.back)?;
                }
            }
        }
    }
    Ok(())
}

/// Owns the card and runs the loop until Ctrl-C; the exit code.
fn own_loop(mode: Mode, ratio: f64) -> i32 {
    install_signal_handlers();
    // Each pass runs every millisecond and must not fall behind the card's
    // input lead (3 ms) when the Mac is busy.
    if let Err(e) = make_thread_real_time(1_000_000, 250_000) {
        eprintln!("could not make the loop real-time (kern_return {e}); it may fall behind when the Mac is busy");
    }
    let mut card = match Card::own() {
        Ok(card) => card,
        Err(e) => {
            eprintln!("{e}");
            return 1;
        }
    };
    let mut st = State::default();
    let mut last_print = Instant::now();
    let mut complained = false;
    while !STOP.load(Ordering::Relaxed) {
        card.publish_clock(ratio);
        if step(&card, &mode, &mut st).is_err() {
            match card.reattach() {
                Ok(()) => {
                    st.restart();
                    complained = false;
                    card.publish_clock(ratio);
                }
                Err(e @ AttachError::Busy { .. }) => {
                    eprintln!("{e}");
                    return 1;
                }
                Err(e) => {
                    // Core Audio may be mid-restart: keep trying.
                    if !complained {
                        eprintln!("waiting for the card: {e}");
                        complained = true;
                    }
                }
            }
        }
        if matches!(mode, Mode::Meter) && last_print.elapsed() >= Duration::from_secs(1) {
            last_print = Instant::now();
            let line: Vec<String> = st
                .peaks
                .iter()
                .enumerate()
                .map(|(c, p)| format!("{}: {p:.1}", c + 1))
                .collect();
            println!("peak dBFS  {}", line.join("  "));
            st.peaks.fill(f64::NEG_INFINITY);
        }
        std::thread::sleep(Duration::from_millis(1));
    }
    0
}
