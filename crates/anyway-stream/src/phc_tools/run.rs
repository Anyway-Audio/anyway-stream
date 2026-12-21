// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! The two tools run on Linux: the devices opened, the cores of
//! [`super::sys`] and [`super::gnss`] driven, and a status given each
//! second. `anyway phc` calls these.

use std::io::{self, Read};
use std::net::TcpStream;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use anyway_ptp_servo::ServoKind;

use super::gnss::{Edge, GnssConfig, GnssDiscipline, GnssStatus, PulseConfig};
use super::linux::{self, ExttsChannel, RealtimeReader, SystemClock};
use super::nmea::{self, LineReader, NmeaTime};
use super::sys::{system_minus_phc, Method, Reading, SysConfig, SysStatus, SysSync};
use super::utc_offset::{LeapTable, UtcOffset, DEFAULT_LEAP_FILE};
use super::{Action, Timescale};
use crate::net::local_now_ns;
use crate::timestamping::linux::Phc;
use crate::timestamping::{PhcMap, StampClock};

/// Opens `/dev/ptpN`, saying which on failure.
fn open_phc(index: u32, steer: bool) -> io::Result<Phc> {
    Phc::open(index, steer).map_err(|e| {
        let hint = match e.kind() {
            io::ErrorKind::PermissionDenied if steer => ": needs read and write access",
            io::ErrorKind::PermissionDenied => ": needs read access",
            _ => "",
        };
        io::Error::new(e.kind(), format!("/dev/ptp{index}: {e}{hint}"))
    })
}

fn refused(what: String) -> io::Error {
    io::Error::new(io::ErrorKind::PermissionDenied, what)
}

/// The index N of a PHC named `/dev/ptpN`, `N`, or by its network
/// interface (the card's clock, as `ethtool -T` gives it).
pub fn phc_index(name: &str) -> io::Result<u32> {
    let digits = name.strip_prefix("/dev/ptp").unwrap_or(name);
    if let Ok(n) = digits.parse() {
        return Ok(n);
    }
    crate::timestamping::linux::capabilities(name)?
        .phc_index
        .ok_or_else(|| io::Error::other(format!("{name} has no PTP hardware clock")))
}

/// Where TAI − UTC is to come from.
#[derive(Debug, Clone, Default)]
pub struct UtcOffsetOptions {
    /// Given by hand.
    pub given: Option<i32>,
    /// A leap-second file; `None` for tzdata's, if it is there.
    pub leap_file: Option<PathBuf>,
}

impl UtcOffsetOptions {
    /// The figure, from the most direct source there is now (the
    /// receiver's figure, from gpsd, comes later if at all).
    pub fn choose(&self) -> UtcOffset {
        self.load().at(unix_now())
    }

    /// The sources, the leap-second file read once, to ask again as time
    /// passes.
    pub fn load(&self) -> UtcOffsetSources {
        let path = self
            .leap_file
            .clone()
            .unwrap_or_else(|| PathBuf::from(DEFAULT_LEAP_FILE));
        let table = std::fs::read_to_string(&path)
            .ok()
            .and_then(|t| LeapTable::parse(&t));
        UtcOffsetSources {
            given: self.given,
            shown: path.display().to_string(),
            table,
        }
    }
}

/// TAI − UTC's sources, loaded: see [`UtcOffsetOptions::load`].
#[derive(Debug, Clone)]
pub struct UtcOffsetSources {
    given: Option<i32>,
    shown: String,
    table: Option<LeapTable>,
}

impl UtcOffsetSources {
    /// The figure at `unix` (UTC seconds).
    pub fn at(&self, unix: i64) -> UtcOffset {
        UtcOffset::choose(
            self.given,
            self.table.as_ref().map(|t| (self.shown.as_str(), t)),
            None,
            SystemClock.kernel_tai().ok(),
            unix,
        )
    }
}

fn unix_now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs() as i64)
}

/// How `anyway phc sys` runs.
#[derive(Debug, Clone)]
pub struct SysOptions {
    /// The PHC's index.
    pub phc: u32,
    /// Readings per update, the narrowest taken.
    pub samples: usize,
    /// Time between updates.
    pub interval: Duration,
    /// Stop after this long (default: until stopped).
    pub duration: Option<Duration>,
    /// The servo.
    pub servo: ServoKind,
    /// The PHC's timescale.
    pub timescale: Timescale,
    /// TAI − UTC.
    pub utc: UtcOffsetOptions,
    /// Run even though another program steers the system clock.
    pub alongside: bool,
    /// Read only by this method.
    pub method: Option<Method>,
}

/// Refuses when another program steers the clock, unless told.
fn check_steerers(entries: &[&str], alongside: bool, what: &str) -> io::Result<()> {
    match steerer_refusal(&linux::steerers(entries), alongside, what) {
        Some(why) => Err(refused(why)),
        None => Ok(()),
    }
}

/// Why to refuse to run, with `found` already steering `what`.
fn steerer_refusal(found: &[linux::Steerer], alongside: bool, what: &str) -> Option<String> {
    if found.is_empty() || alongside {
        return None;
    }
    let list: Vec<String> = found
        .iter()
        .map(|s| format!("{} (pid {})", s.name, s.pid))
        .collect();
    Some(format!(
        "{} may already steer {what}: two programs steering one clock fight each other. \
         Stop it first, or pass --alongside to run anyway",
        list.join(", ")
    ))
}

/// Why observing may not run on kernel `version`: before Linux 6.7 a
/// reader takes the events from every other reader of the clock.
fn observe_refusal(version: Option<(u32, u32)>, alongside: bool) -> Option<String> {
    let per_reader = version.is_some_and(linux::events_per_reader);
    (!per_reader && !alongside).then(|| {
        "observing needs Linux 6.7 or later, where each reader of a clock gets its own \
         copy of the pulse events; on this kernel it would take them from the program \
         that steers the clock (pass --alongside if nothing else reads them)"
            .to_string()
    })
}

/// The edges to ask the channel for, or `None` to enable nothing
/// (observing: another program has the channel).
fn channel_edges(observe: bool, pulses: &PulseConfig) -> Option<u32> {
    if observe {
        return None;
    }
    Some(match (pulses.width, pulses.edge) {
        (Some(_), _) => linux::PTP_RISING_EDGE | linux::PTP_FALLING_EDGE,
        (None, Edge::Rising) => linux::PTP_RISING_EDGE,
        (None, Edge::Falling) => linux::PTP_FALLING_EDGE,
    })
}

/// Why a channel enabled as `enabled` cannot be used. A driver that
/// takes the edge choice loosely (igb and igc among them) stamps both
/// edges, and without the width to pair them the first event seen would
/// fix the second's phase, perhaps on the wrong edge (a pulse's width,
/// often 100 ms, off) while claiming lock.
fn loose_refusal(enabled: linux::Enabled, pulses: &PulseConfig) -> Option<String> {
    (enabled == linux::Enabled::Loose && pulses.width.is_none()).then(|| {
        "this kernel or driver cannot stamp only one edge, and both edges unpaired could lock \
         to the wrong one: give --pulse-width (the receiver's pulse width, MIN:MAX in ms) so \
         that each pulse is known by its pair of edges"
            .to_string()
    })
}

/// Keeps the system clock in step with the PHC until `stop` is set or
/// the duration passes, calling `status` after each update; leaves the
/// system clock on the holdover frequency.
pub fn run_sys(
    o: &SysOptions,
    stop: &AtomicBool,
    mut status: impl FnMut(&SysStatus),
) -> io::Result<SysStatus> {
    check_steerers(
        linux::SYSTEM_CLOCK_STEERERS,
        o.alongside,
        "the system clock",
    )?;
    let phc = open_phc(o.phc, false)?;
    let mut reader = RealtimeReader::new(phc.raw_fd(), o.samples);
    if let Some(m) = o.method {
        reader = reader.only(m);
    }
    let clock = SystemClock;
    clock.take_over().map_err(|e| {
        if e.kind() == io::ErrorKind::PermissionDenied {
            refused("steering the system clock needs CAP_SYS_TIME (run as root)".into())
        } else {
            e
        }
    })?;
    let utc = o.utc.load();
    let mut sync = SysSync::new(
        SysConfig {
            utc_offset: utc.at(unix_now()),
            timescale: o.timescale,
            servo: o.servo,
            interval_s: o.interval.as_secs_f64(),
            ..SysConfig::default()
        },
        clock.frequency_ppb()?,
    );
    let start = Instant::now();
    let mut next = start;
    let result = (|| -> io::Result<()> {
        while !stop.load(Ordering::Relaxed) && o.duration.is_none_or(|d| start.elapsed() < d) {
            // TAI − UTC as it is now: a leap second steps the clock.
            let mut actions = sync.set_utc_offset(utc.at(unix_now()));
            actions.extend(match reader.read() {
                Ok(r) => sync.reading(r),
                Err(_) => sync.failed(start.elapsed().as_secs_f64()),
            });
            for a in actions {
                match a {
                    Action::Step(by) => clock.step_ns(by)?,
                    Action::SetFrequency(f) => clock.set_frequency_ppb(f)?,
                }
            }
            status(&sync.status());
            next += o.interval;
            let now = Instant::now();
            if next > now {
                std::thread::sleep(next - now);
            } else {
                next = now;
            }
        }
        Ok(())
    })();
    // On an error too: the clock is left on the holdover frequency.
    let _ = clock.set_frequency_ppb(sync.leave());
    result.map(|()| sync.status())
}

/// Reads the PHC against the system clock `count` times (or until
/// `stop`), `interval` apart, changing nothing: each reading and its
/// offset (system − PHC on UTC, ns) to `each`. The same measure for any
/// program that steers the system clock, so that two can be compared.
#[allow(clippy::too_many_arguments)]
pub fn measure(
    phc: u32,
    samples: usize,
    method: Option<Method>,
    interval: Duration,
    count: Option<u64>,
    timescale: Timescale,
    utc: &UtcOffset,
    stop: &AtomicBool,
    mut each: impl FnMut(&Reading, i64),
) -> io::Result<()> {
    let phc = open_phc(phc, false)?;
    let mut reader = RealtimeReader::new(phc.raw_fd(), samples);
    if let Some(m) = method {
        reader = reader.only(m);
    }
    let mut next = Instant::now();
    let mut n = 0;
    while !stop.load(Ordering::Relaxed) && count.is_none_or(|c| n < c) {
        let r = reader.read()?;
        each(&r, system_minus_phc(&r, timescale, utc));
        n += 1;
        next += interval;
        let now = Instant::now();
        if next > now {
            std::thread::sleep(next - now);
        }
    }
    Ok(())
}

/// Where the second labels come from.
#[derive(Debug, Clone)]
pub enum NmeaSource {
    /// A serial port at a baud rate.
    Serial {
        /// The port, `/dev/ttyAMA0` and the like.
        path: String,
        /// Its speed.
        baud: u32,
    },
    /// gpsd's raw NMEA (`?WATCH={"nmea":true}`), at `host:port`.
    Gpsd {
        /// Where gpsd listens (`localhost:2947`).
        address: String,
    },
    /// None: seconds from the PHC's own time (observing a clock another
    /// program keeps right).
    None,
}

/// How `anyway phc gnss` runs.
#[derive(Debug, Clone)]
pub struct GnssOptions {
    /// The PHC's index.
    pub phc: u32,
    /// The pin the pulse is wired to, set to external timestamps on
    /// [`GnssOptions::channel`]; `None` to leave the pins as they are.
    pub pin: Option<u32>,
    /// The external timestamp channel.
    pub channel: u32,
    /// The pulse filter.
    pub pulses: PulseConfig,
    /// The sentences.
    pub nmea: NmeaSource,
    /// Observe only: no pin set, no channel enabled, nothing steered;
    /// another program's events are read alongside it (Linux 6.7 on).
    pub observe: bool,
    /// Run even though another program steers a PHC from a pulse, or on
    /// a kernel where observing would take its events.
    pub alongside: bool,
    /// The servo.
    pub servo: ServoKind,
    /// The PHC's timescale.
    pub timescale: Timescale,
    /// TAI − UTC.
    pub utc: UtcOffsetOptions,
    /// The receiver's stated accuracy, ns.
    pub receiver_accuracy_ns: Option<f64>,
    /// Holdover's limits.
    pub holdover_max: Duration,
    /// See [`GnssOptions::holdover_max`]; ns, 3σ.
    pub holdover_limit_ns: f64,
    /// Stop after this long.
    pub duration: Option<Duration>,
}

enum Heard {
    Time(NmeaTime, i64),
    GpsLeap(i32),
    /// The input ended, and why.
    Ended(String),
}

fn spawn_nmea(source: &NmeaSource, tx: mpsc::Sender<Heard>) -> io::Result<()> {
    let mut input: Box<dyn Read + Send> = match source {
        NmeaSource::None => return Ok(()),
        NmeaSource::Serial { path, baud } => Box::new(linux::open_serial(path, *baud)?),
        NmeaSource::Gpsd { address } => {
            use std::io::Write;
            let mut s = TcpStream::connect(address)?;
            s.write_all(b"?WATCH={\"enable\":true,\"json\":true,\"nmea\":true};\n")?;
            Box::new(s)
        }
    };
    std::thread::Builder::new()
        .name("nmea".into())
        .spawn(move || {
            let mut lines = LineReader::default();
            let mut buf = [0u8; 512];
            loop {
                let n = match input.read(&mut buf) {
                    Ok(0) => {
                        let _ = tx.send(Heard::Ended("end of input".into()));
                        return;
                    }
                    Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                    Err(e) => {
                        let _ = tx.send(Heard::Ended(e.to_string()));
                        return;
                    }
                    Ok(n) => n,
                };
                let at = local_now_ns();
                let mut gone = false;
                lines.push(&buf[..n], |line| {
                    let heard = if line.starts_with('{') {
                        nmea::gpsd_leap_seconds(line).map(Heard::GpsLeap)
                    } else {
                        nmea::parse(line).ok().map(|t| Heard::Time(t, at))
                    };
                    if let Some(h) = heard {
                        gone |= tx.send(h).is_err();
                    }
                });
                if gone {
                    return;
                }
            }
        })?;
    Ok(())
}

/// Disciplines (or observes) the PHC from the pulse until `stop` or the
/// duration passes, calling `status` each second and `note` with what is
/// worth saying once.
pub fn run_gnss(
    o: &GnssOptions,
    stop: &AtomicBool,
    mut status: impl FnMut(&GnssStatus),
    mut note: impl FnMut(&str),
) -> io::Result<GnssStatus> {
    if o.observe {
        if let Some(why) = observe_refusal(linux::kernel_version(), o.alongside) {
            return Err(refused(why));
        }
    } else {
        check_steerers(linux::PHC_STEERERS, o.alongside, "a PHC from a pulse")?;
    }
    let phc = open_phc(o.phc, !o.observe)?;
    let fd = phc.raw_fd();
    let caps = linux::caps(fd)?;
    if o.channel as i32 >= caps.n_ext_ts {
        return Err(io::Error::other(format!(
            "/dev/ptp{} has {} external timestamp channel(s); channel {} is not one",
            o.phc, caps.n_ext_ts, o.channel
        )));
    }
    // A read after poll must not wait, whoever else reads the clock.
    linux::set_nonblocking(fd)?;
    let edges = channel_edges(o.observe, &o.pulses);
    let _channel = match edges {
        None => None,
        Some(edges) => {
            if let Some(pin) = o.pin {
                linux::pin_to_extts(fd, pin, o.channel)
                    .map_err(|e| io::Error::new(e.kind(), format!("pin {pin}: {e}")))?;
            }
            let ch = ExttsChannel::enable(fd, o.channel, edges)?;
            if let Some(why) = loose_refusal(ch.enabled, &o.pulses) {
                return Err(io::Error::other(why));
            }
            if ch.enabled == linux::Enabled::Loose {
                note("this kernel or driver stamps both edges; --pulse-width pairs them");
            }
            Some(ch)
        }
    };
    // The edges wanted, for drivers that say which edge an event was.
    let wanted = edges.unwrap_or(linux::PTP_RISING_EDGE | linux::PTP_FALLING_EDGE);
    if !linux::mask_to_channel(fd, o.channel) {
        note("events of every channel are read (no per-reader mask before Linux 6.7)");
    }
    let (tx, rx) = mpsc::channel();
    spawn_nmea(&o.nmea, tx)?;
    let cfg = GnssConfig {
        pulses: o.pulses,
        utc_offset: o.utc.choose(),
        timescale: o.timescale,
        steer: !o.observe,
        servo: o.servo,
        receiver_accuracy_ns: o.receiver_accuracy_ns,
        holdover_max_ns: o.holdover_max.as_nanos().min(i64::MAX as u128) as i64,
        holdover_limit_ns: o.holdover_limit_ns,
        seconds_from_clock: matches!(o.nmea, NmeaSource::None),
        sentence_timeout_ns: if matches!(o.nmea, NmeaSource::None) {
            None
        } else {
            GnssConfig::default().sentence_timeout_ns
        },
        ..GnssConfig::default()
    };
    let current = if o.observe { 0.0 } else { phc.frequency_ppb()? };
    let mut d = GnssDiscipline::new(cfg, current);
    let mut map = PhcMap::new();
    let start = Instant::now();
    let mut next_status = start + Duration::from_secs(1);
    let expect_sentences = !matches!(o.nmea, NmeaSource::None);
    let result = (|| -> io::Result<()> {
        while !stop.load(Ordering::Relaxed) && o.duration.is_none_or(|t| start.elapsed() < t) {
            if let Ok(stamp) = phc.cross_stamp() {
                map.update(stamp);
            }
            for e in linux::read_events(fd, Duration::from_millis(100))? {
                if e.channel != o.channel || !linux::edge_wanted(e.flags, wanted) {
                    continue;
                }
                let local = map.to_local(e.phc_ns).unwrap_or_else(local_now_ns);
                d.event(e.phc_ns, local);
            }
            loop {
                match rx.try_recv() {
                    Ok(Heard::Time(t, at)) => d.sentence(t, at),
                    Ok(Heard::GpsLeap(n)) => d.offer_receiver_offset(n),
                    Ok(Heard::Ended(why)) => {
                        return Err(io::Error::other(format!("the NMEA input ended: {why}")));
                    }
                    Err(mpsc::TryRecvError::Empty) => break,
                    Err(mpsc::TryRecvError::Disconnected) if expect_sentences => {
                        return Err(io::Error::other("the NMEA reader stopped"));
                    }
                    Err(mpsc::TryRecvError::Disconnected) => break,
                }
            }
            d.tick(local_now_ns());
            for a in d.take_actions() {
                match a {
                    Action::Step(by) => {
                        phc.step_ns(by)?;
                        map.restart();
                    }
                    Action::SetFrequency(f) => phc.set_frequency_ppb(f)?,
                }
            }
            if Instant::now() >= next_status {
                status(&d.status(local_now_ns()));
                next_status += Duration::from_secs(1);
            }
        }
        Ok(())
    })();
    // On an error too: the PHC is left on the holdover frequency.
    if let Some(f) = d.leave() {
        let _ = phc.set_frequency_ppb(f);
    }
    result.map(|()| d.status(local_now_ns()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pulses(width: Option<(i64, i64)>, edge: Edge) -> PulseConfig {
        PulseConfig {
            width,
            edge,
            ..PulseConfig::default()
        }
    }

    #[test]
    fn another_steerer_refuses_unless_alongside() {
        let found = [linux::Steerer {
            pid: 42,
            name: "ptp4l".into(),
        }];
        let why = steerer_refusal(&found, false, "a PHC").unwrap();
        assert!(why.contains("ptp4l (pid 42)"), "{why}");
        assert!(why.contains("--alongside"));
        assert_eq!(steerer_refusal(&found, true, "a PHC"), None);
        assert_eq!(steerer_refusal(&[], false, "a PHC"), None);
    }

    #[test]
    fn observing_needs_linux_6_7_unless_alongside() {
        assert!(observe_refusal(Some((6, 6)), false).is_some());
        assert!(observe_refusal(None, false).is_some());
        assert_eq!(observe_refusal(Some((6, 7)), false), None);
        assert_eq!(observe_refusal(Some((7, 0)), false), None);
        assert_eq!(observe_refusal(Some((5, 15)), true), None);
    }

    #[test]
    fn observing_enables_no_channel() {
        assert_eq!(channel_edges(true, &pulses(None, Edge::Rising)), None);
        assert_eq!(
            channel_edges(true, &pulses(Some((1, 2)), Edge::Rising)),
            None
        );
        assert_eq!(
            channel_edges(false, &pulses(None, Edge::Rising)),
            Some(linux::PTP_RISING_EDGE)
        );
        assert_eq!(
            channel_edges(false, &pulses(None, Edge::Falling)),
            Some(linux::PTP_FALLING_EDGE)
        );
        assert_eq!(
            channel_edges(false, &pulses(Some((1, 2)), Edge::Falling)),
            Some(linux::PTP_RISING_EDGE | linux::PTP_FALLING_EDGE)
        );
    }

    #[test]
    fn a_loose_channel_needs_the_pulse_width() {
        let one = pulses(None, Edge::Rising);
        let paired = pulses(Some((50_000_000, 150_000_000)), Edge::Rising);
        assert!(loose_refusal(linux::Enabled::Loose, &one).is_some());
        assert_eq!(loose_refusal(linux::Enabled::Loose, &paired), None);
        assert_eq!(loose_refusal(linux::Enabled::Strict, &one), None);
    }
}
