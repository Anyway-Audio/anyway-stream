// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! `anyway phc`: the system clock kept in step with a card's PTP hardware
//! clock (`sys`, the role of linuxptp's phc2sys), a card's clock
//! disciplined from a GNSS receiver's pulse (`gnss`, the role of ts2phc),
//! and a read-only measure of the system clock against a card's clock
//! (`offset`). Linux only; the library's `phc_tools` does the work.

use anyway_stream::phc_tools::Oscillator;
use clap::{Args, Subcommand, ValueEnum};

/// The `anyway phc` commands.
#[derive(Subcommand)]
pub enum PhcCommand {
    /// Keep the system clock (CLOCK_REALTIME) in step with a card's PTP
    /// hardware clock. Refuses to run while chronyd, ntpd,
    /// systemd-timesyncd, phc2sys or timemaster runs, unless --alongside
    /// is given. Needs CAP_SYS_TIME
    Sys(SysArgs),
    /// Read a card's PTP hardware clock against the system clock and print
    /// the offset (system − card, on UTC), changing nothing: the measure
    /// for comparing programs that steer the system clock
    Offset(OffsetArgs),
    /// Discipline a card's PTP hardware clock from a GNSS receiver's pulse
    /// per second on one of the card's pins, each second named by the
    /// receiver's NMEA RMC or ZDA sentences. With --observe it changes
    /// nothing and reads the pulses another program (ts2phc) has enabled
    Gnss(GnssArgs),
}

/// The servos of anyway-ptp-servo.
#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
pub enum ServoArg {
    /// A Kalman filter (the default, but for `anyway phc sys`).
    Kalman,
    /// A PI servo, as linuxptp's default one behaves.
    Pi,
    /// A bank of Kalman filters that finds the clock's wander itself
    /// (the default of `anyway phc sys`; no --oscillator needed).
    Adaptive,
}

/// How one reading is made from a card's several brackets.
#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
pub enum EstimatorArg {
    /// The narrowest bracket (as phc2sys).
    Narrowest,
    /// The mean of the brackets not stretched by an interrupt.
    Mean,
}

/// How a card's clock is read against the system clock.
#[derive(Clone, Copy, ValueEnum)]
pub enum MethodArg {
    /// PTP_SYS_OFFSET_PRECISE: the card latches both clocks.
    Precise,
    /// PTP_SYS_OFFSET_EXTENDED: bracketed by the driver.
    Extended,
    /// PTP_SYS_OFFSET: bracketed by the kernel.
    Basic,
}

/// TAI − UTC and the card clock's timescale.
#[derive(Args, Clone)]
pub struct TimescaleArgs {
    /// The card's clock keeps UTC, not TAI (PTP's timescale, the default)
    #[arg(long)]
    phc_utc: bool,
    #[command(flatten)]
    utc: UtcArgs,
}

/// Where TAI − UTC comes from: shared by `anyway phc` and `anyway ptp sys`.
#[derive(Args, Clone, Debug, PartialEq, Eq)]
pub struct UtcArgs {
    /// TAI − UTC in seconds. Default: from the leap-second file, else the
    /// kernel's figure, else 37 (in force since 2017-01-01); the status
    /// says which. A figure given here stays: `anyway phc sys` arms no
    /// leap second with it and leaves the system clock 1 s off after one,
    /// until run again with the new figure
    #[arg(long, allow_hyphen_values = true)]
    utc_offset: Option<i32>,
    /// A leap-second file in the leap-seconds.list format [default:
    /// /usr/share/zoneinfo/leap-seconds.list]
    #[arg(long)]
    leap_file: Option<std::path::PathBuf>,
}

#[cfg(target_os = "linux")]
impl UtcArgs {
    /// The library's options for these.
    pub fn options(&self) -> anyway_stream::phc_tools::run::UtcOffsetOptions {
        anyway_stream::phc_tools::run::UtcOffsetOptions {
            given: self.utc_offset,
            leap_file: self.leap_file.clone(),
        }
    }
}

/// `anyway phc sys`.
#[derive(Args)]
pub struct SysArgs {
    /// The card's clock: /dev/ptpN, N, or the network interface it belongs to
    #[arg(long)]
    phc: String,
    /// Readings of the card's clock per update
    #[arg(long, default_value_t = 5)]
    samples: usize,
    /// How one reading is made from them
    #[arg(long, value_enum, default_value_t = EstimatorArg::Narrowest)]
    estimator: EstimatorArg,
    /// Seconds between updates
    #[arg(long, default_value_t = 1.0)]
    interval: f64,
    /// Stop after this many seconds (default: until Ctrl-C)
    #[arg(long)]
    seconds: Option<f64>,
    /// The servo. adaptive (the default) needs no --oscillator; on the
    /// bench's recorded runs it follows a Raspberry Pi 5's system clock
    /// at least as closely as phc2sys's PI, warm or not
    #[arg(long, value_enum, default_value_t = ServoArg::Adaptive)]
    servo: ServoArg,
    /// The system clock's oscillator, for the Kalman servo's model:
    /// crystal (measured on a Raspberry Pi 5), tcxo, ocxo (typical
    /// datasheet-class figures, not measured; for gnss their class 7 is
    /// capped at 20 s until measured), or WFM,RWFM (white and
    /// random-walk FM, Allan deviations at 1 s, such as 3e-10,3e-10). On a
    /// clock wandering several times more than its model (a hot Pi), use
    /// --servo pi
    #[arg(long, value_parser = parse_oscillator, default_value = "crystal")]
    oscillator: Oscillator,
    /// Read only by this method (default: the best the card offers)
    #[arg(long, value_enum)]
    method: Option<MethodArg>,
    /// Run even though another program steers the system clock
    #[arg(long)]
    alongside: bool,
    #[command(flatten)]
    timescale: TimescaleArgs,
}

/// `anyway phc offset`.
#[derive(Args)]
pub struct OffsetArgs {
    /// The card's clock: /dev/ptpN, N, or the network interface it belongs to
    #[arg(long)]
    phc: String,
    /// Readings per measurement
    #[arg(long, default_value_t = 5)]
    samples: usize,
    /// How one measurement is made from them
    #[arg(long, value_enum, default_value_t = EstimatorArg::Narrowest)]
    estimator: EstimatorArg,
    /// Also print every bracket, as `raw=OFFSET:WINDOW,...` (ns, the
    /// offset on the same timescale as offset_ns): the data for
    /// scripts/phc-read-noise.py
    #[arg(long)]
    brackets: bool,
    /// Seconds between measurements
    #[arg(long, default_value_t = 1.0)]
    interval: f64,
    /// Stop after this many measurements (default: until Ctrl-C)
    #[arg(long)]
    count: Option<u64>,
    /// Read only by this method (default: the best the card offers)
    #[arg(long, value_enum)]
    method: Option<MethodArg>,
    #[command(flatten)]
    timescale: TimescaleArgs,
}

/// The edge of the pulse that is on time.
#[derive(Clone, Copy, ValueEnum)]
pub enum EdgeArg {
    /// Rising (most receivers).
    Rising,
    /// Falling (an inverted PPS line).
    Falling,
}

/// `anyway phc gnss`.
#[derive(Args)]
pub struct GnssArgs {
    /// The card's clock: /dev/ptpN, N, or the network interface it belongs to
    #[arg(long)]
    phc: String,
    /// The card's pin the pulse is wired to: set to external timestamps on
    /// --channel (default: the pins are left as they are)
    #[arg(long)]
    pin: Option<u32>,
    /// The external timestamp channel
    #[arg(long, default_value_t = 0)]
    channel: u32,
    /// The edge on time (falling for a board whose PPS is inverted)
    #[arg(long, value_enum, default_value_t = EdgeArg::Rising)]
    edge: EdgeArg,
    /// Stamp both edges and accept only pulses this wide, MIN:MAX in
    /// milliseconds (such as 50:150 for a 100 ms pulse)
    #[arg(long, value_parser = parse_width)]
    pulse_width: Option<(i64, i64)>,
    /// How far from whole seconds apart pulses may be, microseconds
    #[arg(long, default_value_t = 1000)]
    spacing_tolerance_us: i64,
    /// Read NMEA from this serial port
    #[arg(long, conflicts_with_all = ["gpsd", "no_nmea"])]
    nmea_serial: Option<String>,
    /// The serial port's speed
    #[arg(long, default_value_t = 9600)]
    baud: u32,
    /// Read NMEA from gpsd, at HOST:PORT [default: localhost:2947]
    #[arg(long, num_args = 0..=1, default_missing_value = "localhost:2947", conflicts_with = "no_nmea")]
    gpsd: Option<String>,
    /// No NMEA: each second is taken from the card's own time (only for
    /// observing a clock another program keeps right)
    #[arg(long)]
    no_nmea: bool,
    /// Observe: set no pin, enable nothing, steer nothing; read the pulse
    /// events another program enabled (Linux 6.7 or later), and report
    /// the clock's offset and quality
    #[arg(long)]
    observe: bool,
    /// Run even though another program that may steer a PHC runs
    /// (ts2phc, ptp4l, phc2sys, timemaster, another `anyway phc gnss`), or,
    /// observing, on a kernel before 6.7
    #[arg(long)]
    alongside: bool,
    /// Run alongside ptp4l only: a grandmaster on this PHC reads it and
    /// does not steer it. ts2phc, phc2sys, timemaster and another `anyway
    /// phc gnss` still refuse
    #[arg(long)]
    alongside_ptp4l: bool,
    /// The servo
    #[arg(long, value_enum, default_value_t = ServoArg::Kalman)]
    servo: ServoArg,
    /// The card clock's oscillator: the Kalman servo's model and so how
    /// fast its holdover bound grows. crystal (measured on a Raspberry Pi
    /// 5), tcxo (as on the TimeHAT), ocxo (both typical datasheet-class
    /// figures, not measured: they steer better, but state class 7 for at
    /// most 20 s until holdover is measured), or WFM,RWFM (white and
    /// random-walk FM, Allan deviations at 1 s, such as 3e-10,3e-10; no
    /// cap: give the measured figures to lift it). The bound
    /// assumes no frequency step when holdover starts: measure holdover
    /// itself before trusting class 7
    #[arg(long, value_parser = parse_oscillator, default_value = "crystal")]
    oscillator: Oscillator,
    /// The receiver's stated accuracy of its pulse, ns (its datasheet's
    /// figure). Without it clockAccuracy is stated as unknown
    #[arg(long)]
    receiver_accuracy_ns: Option<f64>,
    /// The longest holdover stated as clockClass 7, seconds
    #[arg(long, default_value_t = 14_400.0)]
    holdover_max_s: f64,
    /// The largest error bound (3 sigma) stated as clockClass 7, ns
    #[arg(long, default_value_t = 1000.0)]
    holdover_limit_ns: f64,
    /// Stop after this many seconds (default: until Ctrl-C)
    #[arg(long)]
    seconds: Option<f64>,
    #[command(flatten)]
    timescale: TimescaleArgs,
}

pub(crate) fn parse_oscillator(text: &str) -> Result<Oscillator, String> {
    Oscillator::parse(text)
}

fn parse_width(text: &str) -> Result<(i64, i64), String> {
    let (min, max) = text
        .split_once(':')
        .ok_or("give MIN:MAX in milliseconds, such as 50:150")?;
    let ms = |s: &str| {
        s.trim()
            .parse::<f64>()
            .map_err(|_| format!("{s}: not a number of milliseconds"))
    };
    let (min, max) = (ms(min)?, ms(max)?);
    if !(0.0..1000.0).contains(&min) || !(min..1000.0).contains(&max) {
        return Err("widths are 0 to 1000 ms, MIN not above MAX".into());
    }
    Ok(((min * 1e6) as i64, (max * 1e6) as i64))
}

/// Runs an `anyway phc` command until it ends or `stop` is set.
#[cfg(target_os = "linux")]
pub fn run(
    command: &PhcCommand,
    stop: &std::sync::atomic::AtomicBool,
) -> Result<(), Box<dyn std::error::Error>> {
    linux::run(command, stop)
}

/// `anyway phc` is Linux only.
#[cfg(not(target_os = "linux"))]
pub fn run(
    _command: &PhcCommand,
    _stop: &std::sync::atomic::AtomicBool,
) -> Result<(), Box<dyn std::error::Error>> {
    Err("`anyway phc` is for Linux: it uses the kernel's PTP hardware clock interface".into())
}

#[cfg(target_os = "linux")]
pub(crate) mod linux {
    use std::sync::atomic::AtomicBool;
    use std::time::{Duration, Instant};

    use anyway_stream::phc_tools::gnss::{Edge, GnssStatus, PulseConfig};
    use anyway_stream::phc_tools::run::{
        self, phc_index, GnssOptions, MeasureOptions, NmeaSource, SysOptions, UtcOffsetOptions,
    };
    use anyway_stream::phc_tools::sys::{Estimator, Method, SysStatus};
    use anyway_stream::phc_tools::ServoKind;
    use anyway_stream::phc_tools::Timescale;

    use super::*;

    type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

    pub(crate) fn servo(s: ServoArg) -> ServoKind {
        match s {
            ServoArg::Kalman => ServoKind::Kalman,
            ServoArg::Pi => ServoKind::Pi,
            ServoArg::Adaptive => ServoKind::Adaptive,
        }
    }

    fn estimator(e: EstimatorArg) -> Estimator {
        match e {
            EstimatorArg::Narrowest => Estimator::Narrowest,
            EstimatorArg::Mean => Estimator::Mean,
        }
    }

    fn method(m: Option<MethodArg>) -> Option<Method> {
        m.map(|m| match m {
            MethodArg::Precise => Method::Precise,
            MethodArg::Extended => Method::Extended,
            MethodArg::Basic => Method::Basic,
        })
    }

    fn timescale(t: &TimescaleArgs) -> (Timescale, UtcOffsetOptions) {
        (
            if t.phc_utc {
                Timescale::Utc
            } else {
                Timescale::Tai
            },
            t.utc.options(),
        )
    }

    pub(crate) fn seconds(s: Option<f64>) -> Result<Option<Duration>> {
        s.map(|s| Duration::try_from_secs_f64(s).map_err(|_| format!("{s}: not a duration").into()))
            .transpose()
    }

    pub(crate) fn opt(v: Option<f64>, digits: usize) -> String {
        v.map_or("-".into(), |v| format!("{v:.digits$}"))
    }

    pub fn run(command: &PhcCommand, stop: &AtomicBool) -> Result<()> {
        let start = Instant::now();
        match command {
            PhcCommand::Sys(a) => {
                let (timescale, utc) = timescale(&a.timescale);
                let o = SysOptions {
                    phc: phc_index(&a.phc)?,
                    samples: a.samples,
                    estimator: estimator(a.estimator),
                    interval: Duration::try_from_secs_f64(a.interval)
                        .map_err(|_| "--interval: not a duration")?,
                    duration: seconds(a.seconds)?,
                    servo: servo(a.servo),
                    oscillator: a.oscillator,
                    timescale,
                    utc,
                    alongside: a.alongside,
                    method: method(a.method),
                };
                let end = run::run_sys(
                    &o,
                    stop,
                    |s| println!("{}", sys_line(start.elapsed().as_secs_f64(), s)),
                    |n| eprintln!("note: {n}"),
                )?;
                println!("end {}", sys_line(start.elapsed().as_secs_f64(), &end));
            }
            PhcCommand::Offset(a) => {
                let (timescale, utc) = timescale(&a.timescale);
                let utc = utc.choose();
                eprintln!("TAI - UTC {} s ({})", utc.seconds, utc.source.name());
                let utc_ns = match timescale {
                    Timescale::Tai => i64::from(utc.seconds) * 1_000_000_000,
                    Timescale::Utc => 0,
                };
                let brackets = a.brackets;
                run::measure_with(
                    &MeasureOptions {
                        phc: phc_index(&a.phc)?,
                        samples: a.samples,
                        estimator: estimator(a.estimator),
                        method: method(a.method),
                        interval: Duration::try_from_secs_f64(a.interval)
                            .map_err(|_| "--interval: not a duration")?,
                        count: a.count,
                        timescale,
                    },
                    &utc,
                    stop,
                    |r, offset, b| {
                        let raw = if brackets {
                            raw_line(b, utc_ns)
                        } else {
                            String::new()
                        };
                        println!(
                            "t={:.3} offset_ns={offset} window_ns={} method={}{raw}",
                            start.elapsed().as_secs_f64(),
                            r.window_ns,
                            r.method.name()
                        );
                    },
                )?;
            }
            PhcCommand::Gnss(a) => {
                let (timescale, utc) = timescale(&a.timescale);
                let nmea = match (&a.nmea_serial, &a.gpsd, a.no_nmea) {
                    (Some(path), _, _) => NmeaSource::Serial {
                        path: path.clone(),
                        baud: a.baud,
                    },
                    (None, Some(address), _) => NmeaSource::Gpsd {
                        address: address.clone(),
                    },
                    (None, None, true) => NmeaSource::None,
                    (None, None, false) => {
                        return Err(
                            "say where the seconds' labels come from: --nmea-serial PORT, \
                             --gpsd, or --no-nmea (observing only)"
                                .into(),
                        )
                    }
                };
                if matches!(nmea, NmeaSource::None) && !a.observe {
                    return Err("--no-nmea is for --observe: a clock being steered needs \
                                the receiver's labels"
                        .into());
                }
                let o = GnssOptions {
                    phc: phc_index(&a.phc)?,
                    pin: a.pin,
                    channel: a.channel,
                    pulses: PulseConfig {
                        edge: match a.edge {
                            EdgeArg::Rising => Edge::Rising,
                            EdgeArg::Falling => Edge::Falling,
                        },
                        width: a.pulse_width,
                        spacing_tolerance_ns: a.spacing_tolerance_us.saturating_mul(1000),
                    },
                    nmea,
                    observe: a.observe,
                    alongside: a.alongside,
                    alongside_ptp4l: a.alongside_ptp4l,
                    servo: servo(a.servo),
                    oscillator: a.oscillator,
                    timescale,
                    utc,
                    receiver_accuracy_ns: a.receiver_accuracy_ns,
                    holdover_max: Duration::try_from_secs_f64(a.holdover_max_s)
                        .map_err(|_| "--holdover-max-s: not a duration")?,
                    holdover_limit_ns: a.holdover_limit_ns,
                    duration: seconds(a.seconds)?,
                };
                let end = run::run_gnss(
                    &o,
                    stop,
                    |s| println!("{}", gnss_line(start.elapsed().as_secs_f64(), s)),
                    |n| eprintln!("note: {n}"),
                )?;
                println!("end {}", gnss_line(start.elapsed().as_secs_f64(), &end));
            }
        }
        Ok(())
    }

    /// One status line of `anyway phc sys`, key=value pairs.
    /// ` raw=OFFSET:WINDOW,...` for brackets `(before, PHC, after)`: each
    /// bracket's middle less the PHC's time less `utc_ns` (TAI − UTC for a
    /// PHC on TAI), to the half nanosecond, and its width.
    pub fn raw_line(brackets: &[(i64, i64, i64)], utc_ns: i64) -> String {
        let items: Vec<String> = brackets
            .iter()
            .map(|&(b, p, a)| {
                let twice =
                    i128::from(b) + i128::from(a) - 2 * (i128::from(p) - i128::from(utc_ns));
                format!("{:.1}:{}", twice as f64 / 2.0, a - b)
            })
            .collect();
        format!(" raw={}", items.join(","))
    }

    pub fn sys_line(t: f64, s: &SysStatus) -> String {
        format!(
            "t={t:.3} state={} offset_ns={} mean_ns={} std_ns={} freq_ppb={:.3} method={} \
             window_ns={} utc_offset={} utc_offset_source={} readings={} steps={} failures={} \
             passed_over={}",
            s.state.name(),
            opt(s.offset_ns, 0),
            opt(s.mean_ns, 1),
            opt(s.std_ns, 1),
            s.freq_ppb,
            s.method.map_or("-", |m| m.name()),
            s.window_ns.map_or("-".into(), |w| w.to_string()),
            s.utc_offset.seconds,
            s.utc_offset.source.name(),
            s.readings,
            s.steps,
            s.failures,
            s.passed_over,
        )
    }

    /// One status line of `anyway phc gnss`, key=value pairs.
    pub fn gnss_line(t: f64, s: &GnssStatus) -> String {
        let label = s.label_unix.map_or("-".into(), |u| {
            let (y, m, d) = anyway_stream::phc_tools::nmea::civil_from_days(u.div_euclid(86_400));
            let sod = u.rem_euclid(86_400);
            format!(
                "{y:04}-{m:02}-{d:02}T{:02}:{:02}:{:02}Z",
                sod / 3600,
                sod / 60 % 60,
                sod % 60
            )
        });
        format!(
            "t={t:.3} state={} offset_ns={} mean_ns={} std_ns={} freq_ppb={} label={label} \
             utc_offset={} utc_offset_source={} class={} accuracy=0x{:02x} variance=0x{:04x} \
             holdover_s={} holdover_bound_ns={} no_fix={} sentence_age_s={} pulses={} bad_width={} off_spacing={} \
             moved={} labels_agreed={} labels_disagreed={} labels_believed={} labels_from_count={} \
             labels_from_clock={} unlabelled={} untraceable={} leaps={} steps={}",
            s.state.name(),
            opt(s.offset_ns, 0),
            opt(s.mean_ns, 1),
            opt(s.std_ns, 1),
            opt(s.freq_ppb, 3),
            s.utc_offset.seconds,
            s.utc_offset.source.name(),
            s.quality.class,
            s.quality.accuracy,
            s.quality.variance,
            opt(s.holdover_ns.map(|h| h as f64 / 1e9), 1),
            opt(s.holdover_bound_ns, 0),
            s.no_fix,
            opt(s.sentence_age_ns.map(|a| a as f64 / 1e9), 1),
            s.pulses.pulses,
            s.pulses.bad_width,
            s.pulses.off_spacing,
            s.pulses.moved,
            s.labels.agreed,
            s.labels.disagreed,
            s.labels.believed,
            s.labels.from_count,
            s.labels.from_clock,
            s.labels.unlabelled,
            s.labels.untraceable,
            s.labels.leaps,
            s.steps,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_oscillator_is_crystal_unless_given() {
        use clap::Parser;
        #[derive(Parser)]
        struct Cli {
            #[command(subcommand)]
            phc: PhcCommand,
        }
        let osc = |args: &[&str]| match Cli::try_parse_from(args).map(|c| c.phc) {
            Ok(PhcCommand::Sys(a)) => Ok(a.oscillator),
            Ok(PhcCommand::Gnss(a)) => Ok(a.oscillator),
            Ok(PhcCommand::Offset(_)) => unreachable!(),
            Err(e) => Err(e.to_string()),
        };
        assert_eq!(osc(&["x", "sys", "--phc", "0"]), Ok(Oscillator::CRYSTAL));
        assert_eq!(
            osc(&["x", "gnss", "--phc", "0", "--oscillator", "tcxo"]),
            Ok(Oscillator::TCXO)
        );
        assert_eq!(
            osc(&["x", "sys", "--phc", "0", "--oscillator", "2e-10,1e-11"]),
            Ok(Oscillator {
                wfm_adev_1s: 2e-10,
                rwfm_adev_1s: 1e-11,
                unmeasured_holdover_max_s: None,
            })
        );
        assert!(osc(&["x", "gnss", "--phc", "0", "--oscillator", "cesium"]).is_err());
    }

    #[test]
    fn sys_defaults_to_the_adaptive_servo_and_the_narrowest_bracket() {
        use clap::Parser;
        #[derive(Parser)]
        struct Cli {
            #[command(subcommand)]
            phc: PhcCommand,
        }
        let sys = |args: &[&str]| match Cli::try_parse_from(args).unwrap().phc {
            PhcCommand::Sys(a) => (a.servo, a.estimator),
            _ => unreachable!(),
        };
        assert_eq!(
            sys(&["x", "sys", "--phc", "0"]),
            (ServoArg::Adaptive, EstimatorArg::Narrowest)
        );
        assert_eq!(
            sys(&[
                "x",
                "sys",
                "--phc",
                "0",
                "--servo",
                "pi",
                "--estimator",
                "mean"
            ]),
            (ServoArg::Pi, EstimatorArg::Mean)
        );
        match Cli::try_parse_from(["x", "offset", "--phc", "0", "--brackets"])
            .unwrap()
            .phc
        {
            PhcCommand::Offset(a) => assert!(a.brackets),
            _ => unreachable!(),
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn brackets_print_as_offset_and_width() {
        // A PHC on TAI 37 s ahead; brackets of 1000 and 1001 ns.
        let tai = 37_000_000_000;
        let b = [(1_000, 1_480 + tai, 2_000), (3_000, 3_500 + tai, 4_001)];
        assert_eq!(linux::raw_line(&b, tai), " raw=20.0:1000,0.5:1001");
    }

    #[test]
    fn widths_are_milliseconds() {
        assert_eq!(parse_width("50:150"), Ok((50_000_000, 150_000_000)));
        assert!(parse_width("150:50").is_err());
        assert!(parse_width("100").is_err());
        assert!(parse_width("0:1000").is_err());
    }
}
