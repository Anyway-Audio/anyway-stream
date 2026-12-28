// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! `anyway ptp sys`: the system clock follows a PTP leader on a machine
//! with no card clock to steer (the role of linuxptp's `ptp4l -S`), or,
//! with `--observe`, is only measured against it. Follower only: the
//! engine runs with `phc_tools::ptp_sys::follow_only`, so it never
//! announces. Linux only; the library's `phc_tools` does the work.

use clap::Args;

use crate::phc::{parse_oscillator, ServoArg, UtcArgs};
use anyway_stream::phc_tools::Oscillator;
use anyway_stream::proto::ptp::ClockIdentity;
use anyway_stream::ptp_service::AllowedGrandmasters;

/// `anyway ptp sys`.
#[derive(Args, Debug)]
pub struct PtpSysArgs {
    /// Measure only: print the system clock's offset from the leader and
    /// what the servo would do (steering a copy of the system clock kept
    /// here), steering nothing. Needs no privilege beyond PTP's ports
    /// (319 and 320: cap_net_bind_service), and runs beside chronyd
    #[arg(long)]
    observe: bool,
    /// Seconds between updates of the system clock (and status lines)
    #[arg(long, default_value_t = 1.0)]
    interval: f64,
    /// Stop after this many seconds (default: until Ctrl-C)
    #[arg(long)]
    seconds: Option<f64>,
    /// The servo
    #[arg(long, value_enum, default_value_t = ServoArg::Kalman)]
    servo: ServoArg,
    /// The system clock's oscillator, for the Kalman servo's model, as for
    /// `anyway phc sys`: crystal (the default), tcxo, ocxo or WFM,RWFM
    #[arg(long, value_parser = parse_oscillator, default_value = "crystal")]
    oscillator: Oscillator,
    /// After the first update (which steps past 20 µs), step the system
    /// clock only when it is further than this from the leader,
    /// milliseconds; below it, slew. 0: never step after the first
    #[arg(long, default_value_t = 128.0)]
    step_limit_ms: f64,
    /// Run even though another program steers the system clock (chronyd,
    /// ntpd, systemd-timesyncd, phc2sys, timemaster, another `anyway phc
    /// sys` or `anyway ptp sys`): two programs steering one clock fight
    #[arg(long)]
    alongside: bool,
    /// Follow a leader that does not say its time is traceable
    /// (timeTraceable clear: a free-running clock, such as a Dante unit
    /// at class 248) or keeps an arbitrary timescale. Without it such a
    /// leader is measured, never followed
    #[arg(long)]
    untraceable: bool,
    /// With --untraceable: do not steer the system clock to such a
    /// leader at any reading that finds it further than this from it,
    /// milliseconds (0: no limit). Each reading is judged by itself: it
    /// is not a bound on how far the clock moves over a run [default:
    /// 1000]
    #[arg(long, value_name = "MS")]
    untraceable_limit_ms: Option<f64>,
    /// After the start, never step the system clock further than this
    /// to any leader, milliseconds: PTP is not authenticated, and any
    /// clock on the domain can become the leader and call its time
    /// traceable. A reading further off is refused (`step-refused`, with
    /// an alarm) and the clock keeps its time. The start (the first
    /// step, or the first 4 readings) may step any distance. 0: no limit
    #[arg(long, value_name = "MS", default_value_t = 1000.0)]
    max_step_ms: f64,
    /// Follow only these grandmasters, by clock identity as the status
    /// line prints it (`00-1D-C1-FF-FE-12-34-56`; `:` or nothing between
    /// the bytes is read too). Repeat it, or separate with commas; at
    /// most 64. Any other clock's Announce is ignored and said once.
    /// Without it any grandmaster that wins the election is heard. The
    /// identity is not authenticated: this stops a mistake or a clock
    /// that does not know yours, not one that copies it
    #[arg(long, value_name = "IDENTITY", value_delimiter = ',', value_parser = parse_identity)]
    ptp_allowed_grandmaster: Vec<ClockIdentity>,
    #[command(flatten)]
    utc: UtcArgs,
}

/// --untraceable-limit-ms when it is not given: 1 s, the library's
/// own default (`Trust::default`).
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
const DEFAULT_UNTRACEABLE_LIMIT_MS: f64 = 1000.0;

/// A clock identity as it is printed: 8 bytes in hexadecimal, with `-`,
/// `:` or nothing between them, in any case.
fn parse_identity(text: &str) -> Result<ClockIdentity, String> {
    let bad = || {
        format!(
            "{text:?} is not a clock identity: 8 bytes in hexadecimal, as the status line \
             prints a leader (00-1D-C1-FF-FE-12-34-56)"
        )
    };
    let parts: Vec<&str> = if text.contains(['-', ':']) {
        text.split(['-', ':']).collect()
    } else if text.is_ascii() && text.len() == 16 {
        (0..8).map(|k| &text[2 * k..2 * k + 2]).collect()
    } else {
        return Err(bad());
    };
    let mut id = [0u8; 8];
    if parts.len() != id.len() {
        return Err(bad());
    }
    for (byte, part) in id.iter_mut().zip(parts) {
        if part.len() != 2 || !part.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(bad());
        }
        *byte = u8::from_str_radix(part, 16).map_err(|_| bad())?;
    }
    Ok(ClockIdentity(id))
}

impl PtpSysArgs {
    /// Whether --ptp-allowed-grandmaster is given.
    pub fn has_allow_list(&self) -> bool {
        !self.ptp_allowed_grandmaster.is_empty()
    }
}

/// The allow-list --ptp-allowed-grandmaster gives: none when it is not
/// given, or why it cannot be held.
fn allowed(args: &PtpSysArgs) -> Result<Option<AllowedGrandmasters>, String> {
    if args.ptp_allowed_grandmaster.is_empty() {
        return Ok(None);
    }
    AllowedGrandmasters::new(&args.ptp_allowed_grandmaster)
        .map(Some)
        .map_err(|e| format!("--ptp-allowed-grandmaster: {e}"))
}

/// The `anyway` flags `anyway ptp sys` refuses, as given.
#[derive(Debug, Clone, Copy, Default)]
pub struct Refused {
    /// --grandmaster.
    pub grandmaster: bool,
    /// --priority1.
    pub priority1: bool,
    /// --ptp-steer-card-clock.
    pub steer_card_clock: bool,
    /// --ptp-max-step.
    pub max_step: bool,
}

/// Runs `anyway ptp sys` on `interface` with the engine configured as
/// `ptp` (made a follower's by the library whatever it says) until it
/// ends or `stop` is set.
#[cfg(target_os = "linux")]
pub fn run(
    interface: std::net::Ipv4Addr,
    ptp: anyway_stream::ptp_service::PtpConfig,
    args: &PtpSysArgs,
    stop: &std::sync::atomic::AtomicBool,
) -> Result<(), Box<dyn std::error::Error>> {
    linux::run(interface, ptp, args, stop)
}

/// `anyway ptp sys` is Linux only.
#[cfg(not(target_os = "linux"))]
pub fn run(
    _interface: std::net::Ipv4Addr,
    _ptp: anyway_stream::ptp_service::PtpConfig,
    _args: &PtpSysArgs,
    _stop: &std::sync::atomic::AtomicBool,
) -> Result<(), Box<dyn std::error::Error>> {
    Err("`anyway ptp sys` is for Linux: it steers the system clock through clock_adjtime".into())
}

/// Why `anyway ptp sys` refuses the flags given, if it does.
pub fn refusal(given: Refused, args: &PtpSysArgs) -> Option<String> {
    if given.grandmaster || given.priority1 {
        return Some(
            "`anyway ptp sys` only follows: it never serves, so --grandmaster and \
             --priority1 do not apply"
                .into(),
        );
    }
    if given.steer_card_clock {
        return Some(
            "`anyway ptp sys` steers the system clock, never the card's: \
             --ptp-steer-card-clock does not apply"
                .into(),
        );
    }
    if given.max_step {
        return Some(
            "--ptp-max-step holds the engine's time, which `anyway ptp sys` does not use \
             for steps: give --step-limit-ms and --max-step-ms (and \
             --untraceable-limit-ms)"
                .into(),
        );
    }
    if let Some(limit) = args.untraceable_limit_ms {
        // Infinity would read as "no limit", which is what 0 says.
        if !limit.is_finite() || limit < 0.0 {
            return Some(
                "--untraceable-limit-ms is a number of milliseconds, 0 (no limit) or more".into(),
            );
        }
        // Given at any value, the default's included: without
        // --untraceable no such leader is followed, so it would do
        // nothing, and its giver expects it to.
        if !args.untraceable {
            return Some(
                "--untraceable-limit-ms does nothing without --untraceable (an untraceable \
                 leader is not followed at all): give both, or neither"
                    .into(),
            );
        }
    }
    if let Err(why) = allowed(args) {
        return Some(why);
    }
    if !(args.interval > 0.0 && args.interval <= 16.0) {
        return Some("--interval is above 0 and at most 16 seconds".into());
    }
    if args.step_limit_ms.is_nan() || args.step_limit_ms < 0.0 {
        return Some("--step-limit-ms is 0 or more".into());
    }
    // Infinity would read as "no limit", which is what 0 says.
    if !args.max_step_ms.is_finite() || args.max_step_ms < 0.0 {
        return Some("--max-step-ms is a number of milliseconds, 0 (no limit) or more".into());
    }
    None
}

#[cfg(target_os = "linux")]
mod linux {
    use std::sync::atomic::AtomicBool;
    use std::time::{Duration, Instant};

    use anyway_stream::follower::LockState;
    use anyway_stream::phc_tools::ptp_sys::{PtpSysStatus, Trust};
    use anyway_stream::phc_tools::run::{self, PtpSysOptions};
    use anyway_stream::phc_tools::Action;
    use anyway_stream::ptp_condition::Purpose;
    use anyway_stream::ptp_service::PtpConfig;

    use super::PtpSysArgs;
    use crate::phc::linux::{opt, seconds, servo};
    use crate::ptp_status::Reporter;

    type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

    pub fn run(
        interface: std::net::Ipv4Addr,
        mut ptp: PtpConfig,
        a: &PtpSysArgs,
        stop: &AtomicBool,
    ) -> Result<()> {
        ptp.allowed_grandmasters = super::allowed(a)?;
        if let Some(list) = &ptp.allowed_grandmasters {
            eprintln!("PTP: following only the grandmasters listed: {list:?}");
        }
        let o = PtpSysOptions {
            interface,
            ptp,
            observe: a.observe,
            interval: Duration::try_from_secs_f64(a.interval)
                .map_err(|_| "--interval: not a duration")?,
            duration: seconds(a.seconds)?,
            servo: servo(a.servo),
            oscillator: a.oscillator,
            utc: a.utc.options(),
            alongside: a.alongside,
            trust: Trust {
                untraceable: a.untraceable,
                untraceable_limit_ns: a
                    .untraceable_limit_ms
                    .unwrap_or(super::DEFAULT_UNTRACEABLE_LIMIT_MS)
                    * 1e6,
                max_step_ns: a.max_step_ms * 1e6,
            },
            step_limit_ns: a.step_limit_ms * 1e6,
        };
        eprintln!(
            "PTP domain {} on {interface}, following only (never announcing){}",
            o.ptp.domain,
            if o.observe {
                "; observing: the system clock is not steered"
            } else {
                "; steering the system clock"
            }
        );
        let start = Instant::now();
        // Told what is known after each update; its thread writes it for
        // `anyway ptp status`, and what changes is said here as the notes are.
        let mut reporter = None;
        let end = run::run_ptp_sys_watched(
            &o,
            stop,
            |s| println!("{}", line(start.elapsed().as_secs_f64(), s)),
            |n| eprintln!("note: {n}"),
            |service, sys| {
                let purpose = if sys.steers {
                    Purpose::TimeOfDay
                } else {
                    Purpose::Audio
                };
                let reporter =
                    reporter.get_or_insert_with(|| Reporter::start("ptp sys", purpose, service));
                reporter.tell(sys);
                for line in reporter.lines() {
                    eprintln!("{line}");
                }
            },
        )?;
        println!("end {}", line(start.elapsed().as_secs_f64(), &end));
        Ok(())
    }

    fn follower(state: LockState) -> &'static str {
        match state {
            LockState::NoLeader => "no-leader",
            LockState::Locking => "locking",
            LockState::Locked => "locked",
            LockState::Unsure => "unsure",
            _ => "other",
        }
    }

    fn actions(actions: &[Action]) -> String {
        if actions.is_empty() {
            return "-".into();
        }
        actions
            .iter()
            .map(|a| match a {
                Action::Step(by) => format!("step:{by:+}"),
                Action::SetFrequency(f) => format!("freq:{f:.3}"),
            })
            .collect::<Vec<_>>()
            .join(",")
    }

    /// One status line, key=value pairs. `offset_ns` is the servo's: the
    /// system clock (observing, its copy) less the leader's time on UTC;
    /// `system_offset_ns` the real system clock's, however steered.
    pub fn line(t: f64, s: &PtpSysStatus) -> String {
        let sys = &s.sys;
        let (leader, leader_port, class, accuracy, timescale, leader_utc, delay, traceable) =
            match &s.leader {
                Some(l) => (
                    l.grandmaster.to_string(),
                    format!("{}/{}", l.port.clock, l.port.port),
                    l.quality.clock_class.to_string(),
                    format!("0x{:02x}", l.quality.clock_accuracy),
                    if l.quality.ptp_timescale {
                        "ptp"
                    } else {
                        "arb"
                    },
                    if l.quality.utc_offset_valid {
                        l.quality.utc_offset.to_string()
                    } else {
                        "-".into()
                    },
                    l.path_delay_ns.map_or("-".into(), |d| d.to_string()),
                    match (l.quality.time_traceable, l.quality.frequency_traceable) {
                        (true, true) => "time,frequency",
                        (true, false) => "time",
                        (false, true) => "frequency",
                        (false, false) => "no",
                    },
                ),
                None => (
                    "-".into(),
                    "-".into(),
                    "-".into(),
                    "-".into(),
                    "-",
                    "-".into(),
                    "-".into(),
                    "-",
                ),
            };
        format!(
            "t={t:.3} mode={} state={} follower={} offset_ns={} system_offset_ns={} mean_ns={} \
             std_ns={} freq_ppb={:.3} {}={} delay_ns={delay} leader={leader} leader_port={leader_port} \
             class={class} accuracy={accuracy} traceable={traceable} timescale={timescale} \
             leader_utc_offset={leader_utc} utc_offset={} utc_offset_source={} readings={} \
             steps={} failures={} passed_over={} leader_changes={} no_reading={} \
             time_error_ns={}",
            if s.observe { "observe" } else { "steer" },
            sys.state.name(),
            follower(s.follower),
            opt(sys.offset_ns, 0),
            s.system_offset_ns.map_or("-".into(), |o| o.to_string()),
            opt(sys.mean_ns, 1),
            opt(sys.std_ns, 1),
            sys.freq_ppb,
            if s.observe { "would" } else { "asked" },
            actions(&s.actions),
            sys.utc_offset.seconds,
            sys.utc_offset.source.name(),
            sys.readings,
            sys.steps,
            sys.failures,
            sys.passed_over,
            s.leader_changes,
            s.no_reading.map_or("-", |n| n.name()),
            s.time_error_ns.map_or("-".into(), |e| e.to_string()),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;

    #[derive(Parser)]
    struct Cli {
        #[command(flatten)]
        sys: PtpSysArgs,
    }

    fn parse(args: &[&str]) -> PtpSysArgs {
        Cli::try_parse_from(args).unwrap().sys
    }

    #[test]
    fn the_defaults_steer_once_a_second_and_step_past_128_ms() {
        let a = parse(&["x"]);
        assert!(!a.observe);
        assert_eq!(a.interval, 1.0);
        assert_eq!(a.step_limit_ms, 128.0);
        assert_eq!(a.servo, ServoArg::Kalman);
        assert_eq!(a.oscillator, Oscillator::CRYSTAL);
        assert!(!a.alongside);
        assert_eq!(refusal(Refused::default(), &a), None);
        let o = parse(&["x", "--observe", "--servo", "pi", "--utc-offset", "37"]);
        assert!(o.observe);
        assert_eq!(o.servo, ServoArg::Pi);
    }

    #[test]
    fn serving_flags_and_bad_numbers_are_refused() {
        let a = parse(&["x"]);
        let given = |f: fn(&mut Refused)| {
            let mut r = Refused::default();
            f(&mut r);
            refusal(r, &a)
        };
        assert!(given(|r| r.grandmaster = true)
            .unwrap()
            .contains("only follows"));
        assert!(given(|r| r.priority1 = true).is_some());
        assert!(given(|r| r.steer_card_clock = true)
            .unwrap()
            .contains("card"));
        assert!(given(|r| r.max_step = true)
            .unwrap()
            .contains("--step-limit-ms"));
        assert!(refusal(
            Refused::default(),
            &parse(&["x", "--untraceable-limit-ms", "5"])
        )
        .is_some());
        let u = parse(&["x", "--untraceable", "--untraceable-limit-ms", "0"]);
        assert!(u.untraceable);
        assert_eq!(refusal(Refused::default(), &u), None);
        // The limit without --untraceable does nothing: refused at any
        // value, the default's included, and said why.
        let alone = refusal(
            Refused::default(),
            &parse(&["x", "--untraceable-limit-ms", "1000"]),
        )
        .expect("refused");
        assert!(alone.contains("without --untraceable"), "{alone}");
        // Not a number of milliseconds: infinity and NaN parse as f64.
        for bad in ["inf", "-inf", "NaN", "infinity", "-1"] {
            let limit = format!("--untraceable-limit-ms={bad}");
            let refused = refusal(Refused::default(), &parse(&["x", "--untraceable", &limit]))
                .unwrap_or_else(|| panic!("{bad} was taken"));
            assert!(refused.contains("0 (no limit) or more"), "{refused}");
        }
        assert_eq!(parse(&["x"]).untraceable_limit_ms, None);
        assert_eq!(
            anyway_stream::phc_tools::ptp_sys::Trust::default().untraceable_limit_ns,
            DEFAULT_UNTRACEABLE_LIMIT_MS * 1e6
        );
        // The step guard: 1 s unless said, the library's own default.
        assert_eq!(
            parse(&["x"]).max_step_ms * 1e6,
            anyway_stream::phc_tools::ptp_sys::DEFAULT_MAX_STEP_NS
        );
        for bad in ["inf", "NaN", "-1"] {
            let limit = format!("--max-step-ms={bad}");
            let refused = refusal(Refused::default(), &parse(&["x", &limit]))
                .unwrap_or_else(|| panic!("{bad} was taken"));
            assert!(refused.contains("--max-step-ms"), "{refused}");
        }
        assert_eq!(
            refusal(Refused::default(), &parse(&["x", "--max-step-ms", "0"])),
            None
        );
        assert!(refusal(Refused::default(), &parse(&["x", "--interval", "0"])).is_some());
        assert!(refusal(Refused::default(), &parse(&["x", "--step-limit-ms=-1"])).is_some());
        assert_eq!(
            refusal(Refused::default(), &parse(&["x", "--step-limit-ms", "0"])),
            None
        );
    }

    /// The grandmasters allowed are given as their identity is printed
    /// (`leader=` in the status line), in any case and with `-`, `:` or
    /// nothing between the bytes; several by repeating the option or
    /// with commas.
    #[test]
    fn allowed_grandmasters_are_read_as_they_are_printed() {
        use anyway_stream::proto::ptp::ClockIdentity;
        let id = ClockIdentity([0x00, 0x1d, 0xc1, 0xff, 0xfe, 0x12, 0x34, 0x56]);
        assert_eq!(id.to_string(), "00-1D-C1-FF-FE-12-34-56");
        for text in [
            "00-1D-C1-FF-FE-12-34-56",
            "00-1d-c1-ff-fe-12-34-56",
            "00:1d:c1:ff:fe:12:34:56",
            "001DC1FFFE123456",
        ] {
            assert_eq!(parse_identity(text), Ok(id), "{text}");
        }
        for bad in [
            "",
            "00-1D-C1-FF-FE-12-34",
            "00-1D-C1-FF-FE-12-34-56-78",
            "00-1D-C1-FF-FE-12-34-5G",
            "0-01D-C1-FF-FE-12-34-56",
            "00 1D C1 FF FE 12 34 56",
            "001DC1FFFE12345",
            "00-1D-C1-FF-FE-12-34-5\u{e9}",
        ] {
            let why = parse_identity(bad).expect_err(bad);
            assert!(why.contains("8 bytes"), "{bad}: {why}");
        }
        // None given: no list, any grandmaster is heard.
        assert_eq!(allowed(&parse(&["x"])), Ok(None));
        let other = "02-00-00-FF-FE-00-00-01";
        let a = parse(&[
            "x",
            "--ptp-allowed-grandmaster",
            "00:1d:c1:ff:fe:12:34:56",
            "--ptp-allowed-grandmaster",
            &format!("{other},{other}"),
        ]);
        let list = allowed(&a).unwrap().expect("a list");
        assert_eq!(list.as_slice().len(), 2);
        assert!(list.contains(id));
        assert!(list.contains(ClockIdentity([2, 0, 0, 0xff, 0xfe, 0, 0, 1])));
        assert_eq!(refusal(Refused::default(), &a), None);
        // More than the list holds: refused, with the figure.
        let many: Vec<String> = (0..65)
            .map(|k| format!("--ptp-allowed-grandmaster=02-00-00-FF-FE-00-00-{k:02X}"))
            .collect();
        let mut args = vec!["x"];
        args.extend(many.iter().map(String::as_str));
        let refused = refusal(Refused::default(), &parse(&args)).expect("refused");
        assert!(refused.contains("at most 64"), "{refused}");
    }
}
