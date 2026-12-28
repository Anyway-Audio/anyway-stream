// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! The two tools run on Linux: the devices opened, the cores of
//! [`super::sys`] and [`super::gnss`] driven, and a status given each
//! second. `anyway phc` calls these.

use std::io::{self, Read};
use std::net::TcpStream;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc};
use std::time::{Duration, Instant};

use anyway_ptp_servo::{ServoKind, StepPolicy};

use super::gnss::{Edge, GnssConfig, GnssDiscipline, GnssStatus, PulseConfig};
use super::linux::{self, ExttsChannel, RealtimeReader, SystemClock};
use super::nmea::{self, LineReader, NmeaTime};
use super::ptp_sys::{
    follow_only, Followed, KernelSync, Leader, NoReading, PtpSys, PtpSysStatus, Trust,
};
use super::sys::{system_minus_phc, Method, Reading, SysConfig, SysStatus, SysSync};
use super::utc_offset::{Leap, LeapTable, UtcOffset, DEFAULT_LEAP_FILE};
use super::{Action, Oscillator, Timescale};
use crate::follower::LockState;
use crate::net::local_now_ns;
use crate::ordinary_clock::Role;
use crate::ptp_condition::{AtStart, SysFacts};
use crate::ptp_service::{PtpConfig, PtpService};
use crate::timestamping::linux::Phc;
use crate::timestamping::Refusal as HardwareRefusal;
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

/// TAI − UTC and the leap second at a PHC time.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AtPhc {
    /// TAI − UTC.
    pub offset: UtcOffset,
    /// The leap second to have armed in the kernel ([`LeapTable::due`]).
    pub leap: Leap,
    /// In the seconds after the midnight of a leap where `leap` is still
    /// given ([`LeapTable::just_after_leap`]): keep an arming, make none.
    pub after_midnight: bool,
    /// Near a leap second's edge (see [`SysSync::reading_with`]).
    pub near: bool,
}

/// TAI − UTC's sources, loaded: see [`UtcOffsetOptions::load`].
#[derive(Debug, Clone)]
pub struct UtcOffsetSources {
    given: Option<i32>,
    shown: String,
    table: Option<LeapTable>,
}

impl UtcOffsetSources {
    /// TAI − UTC and the leap second at PHC second `phc_s` on
    /// `timescale`: see [`AtPhc`]. The leap comes from the leap file only,
    /// and only when the figure comes from it too.
    pub fn at_phc(&self, phc_s: i64, timescale: Timescale) -> AtPhc {
        let table = self.table.as_ref().filter(|_| self.given.is_none());
        let from_table = table.and_then(|t| {
            let tai = match timescale {
                Timescale::Tai => phc_s,
                Timescale::Utc => phc_s + i64::from(t.at(phc_s)?),
            };
            Some((t, tai, UtcOffset::from_table_at_tai(&self.shown, t, tai)?))
        });
        match from_table {
            Some((t, tai, offset)) => {
                let utc = tai - i64::from(offset.seconds);
                AtPhc {
                    offset,
                    leap: t.due(utc),
                    after_midnight: t.just_after_leap(utc),
                    near: t.near_leap(tai, 2),
                }
            }
            None => AtPhc {
                offset: self.at(phc_s),
                leap: Leap::None,
                after_midnight: false,
                near: false,
            },
        }
    }

    /// [`UtcOffsetSources::at_phc`] at a reading's PHC time (not the
    /// system clock's, which `sys` steers and which may be far off).
    pub fn at_reading(&self, r: &Reading, timescale: Timescale) -> AtPhc {
        self.at_phc(r.phc_ns.div_euclid(1_000_000_000), timescale)
    }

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

/// The leap second this run has armed in the kernel, so that it clears
/// only its own: run alongside another program (chronyd, say) with the
/// figure from `--utc-offset` or the kernel, nothing is ever due here,
/// and clearing at each reading would undo a leap the other armed.
#[derive(Debug)]
struct LeapArming {
    ours: Leap,
}

impl Default for LeapArming {
    fn default() -> Self {
        LeapArming { ours: Leap::None }
    }
}

impl LeapArming {
    /// What to set the kernel's leap bits to with `due` due now: the leap
    /// due, set (again) at each reading; `Leap::None` once, when what
    /// this run armed is no longer due; `None`, leave them alone. In the
    /// seconds just after the leap's midnight (`after_midnight`) a leap
    /// this run armed before it is kept, and none is armed afresh: the
    /// kernel would make that one at the next midnight, a day late.
    fn next(&mut self, due: Leap, after_midnight: bool) -> Option<Leap> {
        if after_midnight && due != self.ours {
            // Not armed by us before midnight: leave the kernel's bits,
            // and clear ours only if it was another leap (none is due).
            return match self.ours {
                Leap::None => None,
                _ => {
                    self.ours = Leap::None;
                    Some(Leap::None)
                }
            };
        }
        match due {
            Leap::None if self.ours == Leap::None => None,
            _ => {
                self.ours = due;
                Some(due)
            }
        }
    }

    /// What to set the kernel's leap bits to as the run ends, the last
    /// reading `after_midnight` or not: a leap this run armed is cleared
    /// once its midnight has passed (left armed, the kernel would make it
    /// again at the next midnight, a day late); before midnight it is
    /// left for the kernel to make.
    fn on_exit(&mut self, after_midnight: bool) -> Option<Leap> {
        (after_midnight && self.ours != Leap::None).then(|| {
            self.ours = Leap::None;
            Leap::None
        })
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
    /// The system clock's oscillator, for the Kalman servo's model.
    pub oscillator: Oscillator,
    /// The PHC's timescale.
    pub timescale: Timescale,
    /// TAI − UTC.
    pub utc: UtcOffsetOptions,
    /// Run even though another program steers the system clock (and
    /// then leave a leap second it armed alone).
    pub alongside: bool,
    /// Read only by this method.
    pub method: Option<Method>,
}

/// Refuses when another program steers the clock, unless told.
fn check_steerers(
    entries: &[&str],
    alongside: bool,
    what: &str,
    note: &mut impl FnMut(&str),
) -> io::Result<()> {
    let (found, unknown) = linux::look_for_steerers(entries);
    if let Some(why) = unknown {
        note(&why);
    }
    match steerer_refusal(&found, alongside, what) {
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

/// The programs that refuse a run steering a PHC: all of
/// [`linux::PHC_STEERERS`], less ptp4l with `alongside_ptp4l`.
fn phc_steerers(alongside_ptp4l: bool) -> Vec<&'static str> {
    linux::PHC_STEERERS
        .iter()
        .copied()
        .filter(|e| !(alongside_ptp4l && *e == "ptp4l"))
        .collect()
}

/// Enables the channel (unless observing) through `enable` (given the
/// edges to ask for), refusing a loose one without the pulse width;
/// returns it and the edges wanted of events.
fn open_channel<C>(
    observe: bool,
    pulses: &PulseConfig,
    enable: impl FnOnce(u32) -> io::Result<C>,
    how: impl Fn(&C) -> linux::Enabled,
) -> io::Result<(Option<C>, u32)> {
    let Some(edges) = channel_edges(observe, pulses) else {
        return Ok((None, linux::PTP_RISING_EDGE | linux::PTP_FALLING_EDGE));
    };
    let ch = enable(edges)?;
    if let Some(why) = loose_refusal(how(&ch), pulses) {
        // Dropping it disables it.
        return Err(io::Error::other(why));
    }
    Ok((Some(ch), edges))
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

/// Takes the system clock over for steering ([`SystemClock::take_over`]),
/// saying what it needs when refused and what another program left being
/// slewed. Shared by `anyway phc sys` and `anyway ptp sys`.
fn take_over_system_clock(alongside: bool, note: &mut impl FnMut(&str)) -> io::Result<SystemClock> {
    let clock = SystemClock;
    let left = clock.take_over(alongside).map_err(|e| {
        if e.kind() == io::ErrorKind::PermissionDenied {
            refused("steering the system clock needs CAP_SYS_TIME (run as root)".into())
        } else {
            e
        }
    })?;
    if left != 0 {
        let after = clock.pending_offset_ns().unwrap_or(left);
        note(&format!(
            "the kernel was still slewing an offset of {left} ns another program left; \
             cancelled (now {after} ns)"
        ));
    }
    Ok(clock)
}

/// TAI − UTC at each reading's time, and the leap second armed in the
/// kernel from the leap file when steering (`clock`): what `anyway phc
/// sys` and `anyway ptp sys` share around their discipline.
struct LeapKeeper<'a> {
    utc: UtcOffsetSources,
    timescale: Timescale,
    /// The clock to arm, when steering.
    clock: Option<&'a SystemClock>,
    arming: LeapArming,
    after_midnight: bool,
}

impl<'a> LeapKeeper<'a> {
    fn new(utc: UtcOffsetSources, timescale: Timescale, clock: Option<&'a SystemClock>) -> Self {
        LeapKeeper {
            utc,
            timescale,
            clock,
            arming: LeapArming::default(),
            after_midnight: false,
        }
    }

    /// TAI − UTC at `r`'s time, the kernel armed for a leap due (the
    /// kernel makes the leap second itself).
    fn at(&mut self, r: &Reading) -> io::Result<AtPhc> {
        let at = self.utc.at_reading(r, self.timescale);
        self.after_midnight = at.after_midnight;
        if let Some(clock) = self.clock {
            if let Some(set) = self.arming.next(at.leap, at.after_midnight) {
                clock.set_leap(set)?;
            }
        }
        Ok(at)
    }

    /// As the run ends: a leap this run armed is not left to be made a
    /// day late.
    fn finish(&mut self) {
        if let (Some(clock), Some(set)) = (self.clock, self.arming.on_exit(self.after_midnight)) {
            let _ = clock.set_leap(set);
        }
    }
}

/// Does what a discipline asked of the system clock.
fn apply(clock: &SystemClock, actions: Vec<Action>) -> io::Result<()> {
    for a in actions {
        match a {
            Action::Step(by) => clock.step_ns(by)?,
            Action::SetFrequency(f) => clock.set_frequency_ppb(f)?,
        }
    }
    Ok(())
}

/// Sleeps until the next update, `interval` after the last one planned
/// (`next`); a late one starts the count again from now.
fn pace(next: &mut Instant, interval: Duration) {
    *next += interval;
    let now = Instant::now();
    if *next > now {
        std::thread::sleep(*next - now);
    } else {
        *next = now;
    }
}

/// Keeps the system clock in step with the PHC until `stop` is set or
/// the duration passes, calling `status` after each update; leaves the
/// system clock on the holdover frequency.
pub fn run_sys(
    o: &SysOptions,
    stop: &AtomicBool,
    mut status: impl FnMut(&SysStatus),
    mut note: impl FnMut(&str),
) -> io::Result<SysStatus> {
    check_steerers(
        linux::SYSTEM_CLOCK_STEERERS,
        o.alongside,
        "the system clock",
        &mut note,
    )?;
    let phc = open_phc(o.phc, false)?;
    let mut reader = RealtimeReader::new(phc.raw_fd(), o.samples);
    if let Some(m) = o.method {
        reader = reader.only(m);
    }
    let clock = take_over_system_clock(o.alongside, &mut note)?;
    let utc = o.utc.load();
    let mut sync = SysSync::new(
        SysConfig {
            utc_offset: utc.at(unix_now()),
            timescale: o.timescale,
            servo: o.servo,
            oscillator: o.oscillator,
            interval_s: o.interval.as_secs_f64(),
            ..SysConfig::default()
        },
        clock.frequency_ppb()?,
    );
    let mut leap = LeapKeeper::new(utc, o.timescale, Some(&clock));
    let start = Instant::now();
    let mut next = start;
    let result = (|| -> io::Result<()> {
        while !stop.load(Ordering::Relaxed) && o.duration.is_none_or(|d| start.elapsed() < d) {
            let actions = match reader.read() {
                Ok(r) => {
                    let at = leap.at(&r)?;
                    sync.reading_with(r, at.offset, at.near)
                }
                Err(_) => sync.failed(start.elapsed().as_secs_f64()),
            };
            apply(&clock, actions)?;
            status(&sync.status());
            pace(&mut next, o.interval);
        }
        Ok(())
    })();
    // On an error too: the clock is left on the holdover frequency, and
    // a leap this run armed is not left to be made a day late.
    let _ = clock.set_frequency_ppb(sync.leave());
    leap.finish();
    result.map(|()| sync.status())
}

/// How `anyway ptp sys` runs.
#[derive(Debug, Clone)]
pub struct PtpSysOptions {
    /// The address of the interface to follow PTP on.
    pub interface: std::net::Ipv4Addr,
    /// The engine's configuration: domain, profile, delay mechanism,
    /// timestamps. Made a follower's whatever it says
    /// ([`super::ptp_sys::follow_only`]).
    pub ptp: PtpConfig,
    /// Observe only: steer nothing (see [`super::ptp_sys`]).
    pub observe: bool,
    /// Time between updates.
    pub interval: Duration,
    /// Stop after this long (default: until stopped).
    pub duration: Option<Duration>,
    /// The servo.
    pub servo: ServoKind,
    /// The system clock's oscillator, for the Kalman servo's model.
    pub oscillator: Oscillator,
    /// TAI − UTC.
    pub utc: UtcOffsetOptions,
    /// Run even though another program steers the system clock.
    pub alongside: bool,
    /// Which leaders' time is followed (by default, traceable ones only).
    pub trust: Trust,
    /// Step the system clock, after the first update, only when it is
    /// further than this from the leader, ns; 0 never (slew only).
    pub step_limit_ns: f64,
}

/// The first step's threshold of `anyway ptp sys`, ns: ptp4l's default
/// first_step_threshold, as `anyway phc sys` has it.
pub const PTP_SYS_FIRST_STEP_NS: f64 = 20_000.0;

/// Follows a PTP leader with the engine's follower and keeps the system
/// clock on its time (or, observing, measures and steers a copy), until
/// `stop` is set or the duration passes; `status` after each update.
/// Steering, the system clock is left on the holdover frequency.
pub fn run_ptp_sys(
    o: &PtpSysOptions,
    stop: &AtomicBool,
    status: impl FnMut(&PtpSysStatus),
    note: impl FnMut(&str),
) -> io::Result<PtpSysStatus> {
    run_ptp_sys_with(
        o,
        |config| PtpService::start_with(o.interface, config),
        stop,
        status,
        note,
        |_, _| {},
    )
}

/// As [`run_ptp_sys`], and hands `watched` the clock and what is known of the
/// computer's own, once it runs and after each update: what
/// [`crate::ptp_condition::Watch::look`] takes. Keep no strong hold on the
/// clock: it stops when this function ends.
pub fn run_ptp_sys_watched(
    o: &PtpSysOptions,
    stop: &AtomicBool,
    status: impl FnMut(&PtpSysStatus),
    note: impl FnMut(&str),
    watched: impl FnMut(&Arc<PtpService>, &SysFacts),
) -> io::Result<PtpSysStatus> {
    run_ptp_sys_with(
        o,
        |config| PtpService::start_with(o.interface, config),
        stop,
        status,
        note,
        watched,
    )
}

/// [`run_ptp_sys`] on a test network's group and ports
/// ([`PtpService::start_for_test`]: loopback only), for tests.
#[cfg(feature = "test-hooks")]
#[doc(hidden)]
pub fn run_ptp_sys_for_test(
    o: &PtpSysOptions,
    network: crate::ptp_service::TestNetwork,
    stop: &AtomicBool,
    status: impl FnMut(&PtpSysStatus),
    note: impl FnMut(&str),
) -> io::Result<PtpSysStatus> {
    run_ptp_sys_with(
        o,
        |config| PtpService::start_for_test(o.interface, config, network),
        stop,
        status,
        note,
        |_, _| {},
    )
}

/// What the follower gives now, from its service.
fn followed(service: &PtpService) -> Followed {
    let st = service.status();
    let leader = match (
        st.follower.grandmaster,
        st.follower.leader,
        st.grandmaster_quality,
    ) {
        (Some(grandmaster), Some(port), Some(quality)) => Some(Leader {
            grandmaster,
            port,
            quality,
            path_delay_ns: st.follower.path_delay_ns,
        }),
        _ => None,
    };
    Followed {
        model: service.clock(),
        state: if st.role == Role::Follower {
            st.follower.state
        } else {
            LockState::NoLeader
        },
        time_error_ns: st.follower.time_error_ns,
        leader,
    }
}

/// Tells `anyway ptp sys` of the machine's sleeps: whether a reading
/// just taken may be from before a sleep the follower's service has not
/// yet acted on (system review I5). Until it has, the service's model is
/// wrong by the time slept and its state may still say locked.
struct SleepGate {
    sleeps: crate::sleep::SleepCursor,
}

impl SleepGate {
    fn new(monitor: &'static crate::sleep::SleepMonitor) -> Self {
        SleepGate {
            sleeps: monitor.cursor(),
        }
    }

    /// Called after the follower and the clocks were read, with the
    /// count of sleeps the service says it has acted on
    /// ([`crate::ptp_service::ClockStatus::resumes`]): the time slept if
    /// that reading is not to be used. That is so when a sleep was
    /// recorded since the last call, is being recorded now, or is one
    /// the service has not acted on yet (0 for the last two: its length
    /// was or will be given once).
    fn hold(&mut self, acted: u64) -> Option<i64> {
        let slept = self.sleeps.check();
        if slept.is_some() || self.sleeps.recording() || acted < self.sleeps.seen() {
            return Some(slept.unwrap_or(0));
        }
        None
    }
}

fn run_ptp_sys_with(
    o: &PtpSysOptions,
    start_service: impl FnOnce(PtpConfig) -> io::Result<PtpService>,
    stop: &AtomicBool,
    mut status: impl FnMut(&PtpSysStatus),
    mut note: impl FnMut(&str),
    mut watched: impl FnMut(&Arc<PtpService>, &SysFacts),
) -> io::Result<PtpSysStatus> {
    // Asked before this program tells the kernel anything: whether the
    // leader can be compared with a clock that somebody else kept right.
    let kept_before = crate::net::system_clock_synchronised();
    if !o.observe {
        check_steerers(
            linux::SYSTEM_CLOCK_STEERERS,
            o.alongside,
            "the system clock",
            &mut note,
        )?;
    }
    // The engine first: a port it cannot have (another program on 319,
    // no capability) refuses before the system clock is taken over.
    let service = Arc::new(start_service(follow_only(o.ptp))?);
    let clock = if o.observe {
        None
    } else {
        Some(take_over_system_clock(o.alongside, &mut note)?)
    };
    let current_freq = match &clock {
        Some(c) => c.frequency_ppb()?,
        None => 0.0,
    };
    note(
        &match (service.hardware_status(), service.hardware_refusal()) {
            (Some(card), _) => format!(
                "hardware timestamps from the network card's clock /dev/ptp{} (not steered)",
                card.phc_index
            ),
            (None, why) => {
                let how = if service.kernel_timestamps() {
                    "software timestamps (the kernel's)"
                } else {
                    "software timestamps (read by this program as it wakes)"
                };
                match why {
                    Some(w) if w != HardwareRefusal::Off => format!("{how}: {}", w.explain()),
                    _ => how.to_string(),
                }
            }
        },
    );
    let utc = o.utc.load();
    let mut ptp = PtpSys::new(
        SysConfig {
            utc_offset: utc.at(unix_now()),
            timescale: Timescale::Tai,
            servo: o.servo,
            oscillator: o.oscillator,
            interval_s: o.interval.as_secs_f64(),
            steps: StepPolicy {
                first_step_threshold_ns: PTP_SYS_FIRST_STEP_NS,
                step_threshold_ns: o.step_limit_ns,
                ..SysConfig::default().steps
            },
            ..SysConfig::default()
        },
        o.trust,
        o.observe,
        current_freq,
    );
    let mut leap = LeapKeeper::new(utc, Timescale::Tai, clock.as_ref());
    let mut gate = SleepGate::new(service.sleep_monitor());
    // What the kernel is told of the system clock (system review I3).
    // Not alongside another program that steers it: the status and the
    // error figures may be that program's.
    let told = clock.as_ref().filter(|_| !o.alongside);
    // However this function is left, by a panic too, the kernel is not
    // left saying synchronised by a program that no longer steers.
    let _left_unsynchronised = OnLeave(|| {
        if let Some(clock) = told {
            let _ = clock.set_sync(KernelSync::Unsynchronised);
        }
    });
    let mut in_use = None;
    let mut said = None;
    let mut why_said = None;
    let mut changes_said = 0;
    let mut card_said = None;
    let mut events = 0;
    if let Some(why) = service.allow_list_warning() {
        note(&why);
    }
    let mut first_look = FirstLook::new(kept_before);
    let facts = |st: &PtpSysStatus, kernel, at_start| SysFacts {
        steers: !o.observe,
        alongside: o.alongside,
        state: st.sys.state,
        no_reading: st.no_reading,
        kernel,
        utc_offset: st.sys.utc_offset.clone(),
        offset_ns: st.system_offset_ns,
        at_start,
    };
    watched(&service, &facts(&ptp.status(), None, None));
    let start = Instant::now();
    let mut next = start;
    let result = (|| -> io::Result<()> {
        while !stop.load(Ordering::Relaxed) && o.duration.is_none_or(|d| start.elapsed() < d) {
            let f = followed(&service);
            let clocks = crate::net::read_clocks();
            // (The clock itself says a refused grandmaster once, and
            // again no sooner than a minute later.)
            for timed in service.events(&mut events) {
                if let Some(said) = refused_note(&timed.event) {
                    note(&said);
                }
            }
            // The card's stamps, when they are given up and when they are back.
            let card = service.hardware_status().and_then(|card| card.why);
            if card != card_said {
                card_said = card;
                note(&match card {
                    Some(why) => {
                        format!("the network card's stamps are not used: {}", why.explain())
                    }
                    None => "the network card's stamps are used again".into(),
                });
            }
            // After the two were read: a sleep before them is seen here.
            if let Some(slept) = gate.hold(service.status().resumes) {
                ptp.slept(slept);
            }
            let actions = match ptp.reading(&f, &clocks) {
                Ok(r) => {
                    let at = leap.at(&r)?;
                    in_use = Some(at.offset.seconds);
                    if let Some(word) =
                        utc_disagreement(&f, &at.offset).filter(|w| said.as_ref() != Some(w))
                    {
                        note(&word);
                        said = Some(word);
                    }
                    ptp.take(r, at.offset, at.near, clocks.local_ns())
                }
                Err(why) => {
                    if why_said != Some(why) {
                        if let Some(words) = why.explain() {
                            note(words);
                        }
                    }
                    ptp.failed(start.elapsed().as_secs_f64(), clocks.local_ns())
                }
            };
            // Measured before the first step below.
            first_look.look(&ptp.status());
            if let Some(clock) = &clock {
                apply(clock, actions)?;
            }
            let mut kernel = None;
            if let Some(clock) = told {
                // At every update: the kernel lets its bound grow by
                // itself and a step sets it unsynchronised again.
                let sync = match in_use {
                    Some(utc) => ptp.kernel_sync(utc),
                    None => KernelSync::Unsynchronised,
                };
                clock.set_sync(sync)?;
                kernel = Some(sync);
            }
            let st = ptp.status();
            if st.no_reading.is_none_or(|w| w.explain().is_some()) {
                why_said = st.no_reading;
            }
            if st.leader_changes != changes_said {
                changes_said = st.leader_changes;
                note("the leader changed: the servo starts afresh (its first update may step)");
            }
            status(&st);
            watched(&service, &facts(&st, kernel, first_look.at_start));
            pace(&mut next, o.interval);
        }
        Ok(())
    })();
    if let Some(clock) = &clock {
        let _ = clock.set_frequency_ppb(ptp.leave());
    }
    // (The kernel is told unsynchronised as this function is left:
    // `_left_unsynchronised`.)
    leap.finish();
    drop(service);
    result.map(|()| ptp.status())
}

/// Compares each leader once with the computer's clock, before that is first
/// set by this leader ([`AtStart`]).
struct FirstLook {
    /// Whether the computer's clock can be believed: at first if somebody
    /// kept it to UTC, later while no leader set it that was itself off.
    kept: bool,
    at_start: Option<AtStart>,
    /// The computer's clock was set by the leader last compared.
    set_by_it: bool,
}

impl FirstLook {
    fn new(kept: bool) -> FirstLook {
        FirstLook {
            kept,
            at_start: None,
            set_by_it: false,
        }
    }

    /// Takes one update, before what it asks for is done.
    fn look(&mut self, st: &PtpSysStatus) {
        // Without a measurement now, the figure there is of before: it may be
        // of the leader before.
        let not_measured = [Some(NoReading::NotLocked), Some(NoReading::AfterSleep)];
        let (Some(leader), Some(off_ns)) = (st.leader, st.system_offset_ns) else {
            return;
        };
        if not_measured.contains(&st.no_reading) {
            return;
        }
        let grandmaster = leader.grandmaster;
        if self.at_start.map(|at| at.grandmaster) != Some(grandmaster) {
            if let Some(was) = self.at_start.filter(|_| self.set_by_it) {
                self.kept &= was.by_ns.saturating_abs() < 1_000_000_000;
            }
            self.set_by_it = false;
            self.at_start = Some(AtStart {
                grandmaster,
                by_ns: off_ns.saturating_neg(),
                kept: self.kept,
            });
        }
        self.set_by_it |= st.no_reading.is_none();
    }
}

/// What to say of an event of the follower's clock, if anything: a
/// grandmaster that [`PtpConfig::allowed_grandmasters`] refused.
fn refused_note(event: &crate::ordinary_clock::PtpEvent) -> Option<String> {
    match event {
        crate::ordinary_clock::PtpEvent::GrandmasterRefused { grandmaster } => Some(format!(
            "grandmaster {grandmaster} is not on the allow-list \
             (--ptp-allowed-grandmaster): not followed"
        )),
        _ => None,
    }
}

/// Runs its closure when dropped: at the end of a function however it
/// is left, by `?`, by its end or by a panic unwinding. (Not when the
/// process is killed or aborts; `docs/ptp-sys.md`, "What the kernel is
/// told", says what the kernel does then.)
struct OnLeave<F: FnMut()>(F);

impl<F: FnMut()> Drop for OnLeave<F> {
    fn drop(&mut self) {
        (self.0)();
    }
}

/// What to say when the leader's currentUtcOffset, stated as valid,
/// differs from the figure in use (from `--utc-offset`, the leap file or
/// the kernel, as `anyway phc sys` takes it): the figure in use is kept.
fn utc_disagreement(f: &Followed, ours: &UtcOffset) -> Option<String> {
    let q = f.leader?.quality;
    (q.utc_offset_valid && i32::from(q.utc_offset) != ours.seconds).then(|| {
        format!(
            "the leader states TAI - UTC {} s, this run uses {} s ({}); give --utc-offset to \
             take the leader's",
            q.utc_offset,
            ours.seconds,
            ours.source.name()
        )
    })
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
    /// Run alongside ptp4l only (a grandmaster on this PHC, which reads
    /// it and does not steer it): the other programs still refuse.
    pub alongside_ptp4l: bool,
    /// The servo.
    pub servo: ServoKind,
    /// The PHC's oscillator: the Kalman servo's model, and so the
    /// holdover bound.
    pub oscillator: Oscillator,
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
        let entries = phc_steerers(o.alongside_ptp4l);
        check_steerers(&entries, o.alongside, "a PHC", &mut note)?;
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
    let (_channel, wanted) = open_channel(
        o.observe,
        &o.pulses,
        |edges| {
            if let Some(pin) = o.pin {
                linux::pin_to_extts(fd, pin, o.channel)
                    .map_err(|e| io::Error::new(e.kind(), format!("pin {pin}: {e}")))?;
            }
            ExttsChannel::enable(fd, o.channel, edges)
        },
        |ch| ch.enabled,
    )?;
    if _channel
        .as_ref()
        .is_some_and(|ch| ch.enabled == linux::Enabled::Loose)
    {
        note("this kernel or driver stamps both edges; --pulse-width pairs them");
    }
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
        oscillator: o.oscillator,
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

    /// Each leader is compared once, with a clock that no leader before it
    /// set wrong; what was measured of the one before is not said of it.
    #[test]
    fn a_leader_is_not_blamed_for_the_one_before() {
        use crate::proto::ptp::{ClockIdentity, PortIdentity};
        const S: i64 = 1_000_000_000;
        let status = |last: u8, off_ns: i64, no_reading| {
            let config = SysConfig::default();
            let mut ptp = PtpSys::new(config, Trust::default(), false, 0.0);
            let clock = ClockIdentity([2, 0, 0, 0xff, 0xfe, 0, 0, last]);
            let quality = crate::follower::GrandmasterQuality {
                time_traceable: true,
                frequency_traceable: true,
                ptp_timescale: true,
                utc_offset_valid: true,
                utc_offset: 37,
                clock_class: 6,
                clock_accuracy: 0x21,
                time_source: 0x20,
            };
            let _ = ptp.failed(0.0, 0);
            PtpSysStatus {
                leader: Some(Leader {
                    grandmaster: clock,
                    port: PortIdentity { clock, port: 1 },
                    quality,
                    path_delay_ns: Some(1),
                }),
                system_offset_ns: Some(off_ns),
                no_reading,
                ..ptp.status()
            }
        };
        let said = |look: &FirstLook| {
            let at = look.at_start.unwrap();
            (at.grandmaster.0[7], at.by_ns, at.kept)
        };
        // The first is 37 s behind and refused; the second is right.
        let mut look = FirstLook::new(true);
        look.look(&status(1, 37 * S, Some(NoReading::Untraceable)));
        assert_eq!(said(&look), (1, -37 * S, true));
        // The figure is still the first one's.
        look.look(&status(2, 37 * S, Some(NoReading::NotLocked)));
        assert_eq!(said(&look), (1, -37 * S, true));
        look.look(&status(2, 9, None));
        assert_eq!(said(&look), (2, -9, true));
        // Once set by it, it would be compared with itself.
        look.look(&status(2, 5 * S, None));
        assert_eq!(said(&look), (2, -9, true));
        // One that was right set it: the next is still compared.
        look.look(&status(3, 37 * S, None));
        assert_eq!(said(&look), (3, -37 * S, true));
        // One that was wrong did: the next cannot be.
        look.look(&status(4, -37 * S, None));
        assert_eq!(said(&look), (4, 37 * S, false));
        assert!(!FirstLook::new(false).kept);
    }

    fn pulses(width: Option<(i64, i64)>, edge: Edge) -> PulseConfig {
        PulseConfig {
            width,
            edge,
            ..PulseConfig::default()
        }
    }

    /// A grandmaster the allow-list refused is said, by its identity and
    /// with the option that lists it; no other event is.
    #[test]
    fn a_grandmaster_refused_by_the_allow_list_is_said() {
        use crate::ordinary_clock::PtpEvent;
        use anyway_stream_proto::ptp::ClockIdentity;
        let grandmaster = ClockIdentity([0x00, 0x1d, 0xc1, 0xff, 0xfe, 0x12, 0x34, 0x56]);
        let said = refused_note(&PtpEvent::GrandmasterRefused { grandmaster }).expect("said");
        assert!(said.contains("00-1D-C1-FF-FE-12-34-56"), "{said}");
        assert!(said.contains("allow-list"), "{said}");
        assert!(said.contains("not followed"), "{said}");
        assert_eq!(refused_note(&PtpEvent::LeaderLost { grandmaster }), None);
    }

    /// Review of #161, 4. A panic in the loop must not leave the kernel
    /// saying synchronised: what is to be done on leaving is done when
    /// the function unwinds too.
    #[test]
    fn what_is_done_on_leaving_is_done_when_a_panic_unwinds() {
        use std::sync::atomic::{AtomicU32, Ordering};
        let told = AtomicU32::new(0);
        let run = |fail: bool| {
            let _guard = OnLeave(|| {
                told.fetch_add(1, Ordering::Relaxed);
            });
            assert!(!fail, "the loop panics");
        };
        run(false);
        assert_eq!(told.load(Ordering::Relaxed), 1);
        let unwound = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| run(true)));
        assert!(unwound.is_err());
        assert_eq!(told.load(Ordering::Relaxed), 2);
    }

    /// System review I5: a reading is held from the sleep's first sign
    /// until the follower's service says it has acted on that sleep.
    #[test]
    fn readings_are_held_from_a_sleep_until_the_service_has_acted_on_it() {
        let monitor: &'static crate::sleep::SleepMonitor =
            Box::leak(Box::new(crate::sleep::SleepMonitor::new()));
        let mut gate = SleepGate::new(monitor);
        assert_eq!(gate.hold(0), None);
        // An hour asleep; the service has not acted on it.
        monitor.fake_sleep_for_test(3_600_000_000_000);
        // (Its length less the moment the record's baseline was taken.)
        let slept = gate.hold(0).expect("held");
        assert!((slept - 3_600_000_000_000).abs() < 1_000_000_000, "{slept}");
        // Still not: held, the length not given twice.
        assert_eq!(gate.hold(0), Some(0));
        // It has: readings are used again.
        assert_eq!(gate.hold(1), None);
        // A sleep being recorded by another thread at this moment.
        monitor.recording_for_test(true);
        assert_eq!(gate.hold(1), Some(0));
        monitor.recording_for_test(false);
        assert_eq!(gate.hold(1), None);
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
    fn the_channel_is_opened_as_planned() {
        use linux::Enabled::{Loose, Strict};
        let one = pulses(None, Edge::Falling);
        let paired = pulses(Some((50_000_000, 150_000_000)), Edge::Rising);
        // Observing: nothing enabled, every edge read.
        let (ch, wanted) = open_channel(
            true,
            &one,
            |_| -> io::Result<u32> { panic!("enabled") },
            |_| Strict,
        )
        .unwrap();
        assert_eq!(ch, None);
        assert_eq!(wanted, linux::PTP_RISING_EDGE | linux::PTP_FALLING_EDGE);
        // Steering: the edge asked for, and wanted.
        let (ch, wanted) = open_channel(false, &one, Ok, |_| Strict).unwrap();
        assert_eq!(ch, Some(linux::PTP_FALLING_EDGE));
        assert_eq!(wanted, linux::PTP_FALLING_EDGE);
        // Loose without the width: refused.
        let e = open_channel(false, &one, Ok, |_| Loose).unwrap_err();
        assert!(e.to_string().contains("--pulse-width"), "{e}");
        // Loose with it: both edges.
        let (ch, _) = open_channel(false, &paired, Ok, |_| Loose).unwrap();
        assert_eq!(ch, Some(linux::PTP_RISING_EDGE | linux::PTP_FALLING_EDGE));
    }

    #[test]
    fn ptp4l_alone_may_be_let_run_alongside() {
        let all = phc_steerers(false);
        assert!(all.contains(&"ptp4l"));
        let some = phc_steerers(true);
        assert!(!some.contains(&"ptp4l"));
        for e in ["ts2phc", "phc2sys", "timemaster", "anyway phc gnss"] {
            assert!(some.contains(&e), "{e}");
        }
    }

    #[test]
    fn the_leap_file_is_asked_at_the_phc_s_time_and_arms_the_kernel() {
        let l = 2_000_000_000_i64;
        let sources = |given| table_sources(given, l);
        let s = sources(None);
        // The day before, on TAI: armed, not near.
        let at = |phc_s, ts| {
            let a = s.at_phc(phc_s, ts);
            (a.offset.seconds, a.leap, a.after_midnight, a.near)
        };
        // The day before, on TAI: armed, not near.
        assert_eq!(
            at(l - 3600 + 37, Timescale::Tai),
            (37, Leap::Insert, false, false)
        );
        // The inserted second itself (UTC l - 1 again): 38 already, still
        // armed, near, not yet after midnight.
        assert_eq!(at(l + 37, Timescale::Tai), (38, Leap::Insert, false, true));
        // Midnight to ten seconds after: still given (in case the system
        // clock has not reached midnight yet), marked after midnight.
        assert_eq!(at(l + 38, Timescale::Tai), (38, Leap::Insert, true, true));
        assert_eq!(
            at(l + 9 + 38, Timescale::Tai),
            (38, Leap::Insert, true, false)
        );
        // Then disarmed.
        assert_eq!(
            at(l + 10 + 38, Timescale::Tai),
            (38, Leap::None, false, false)
        );
        // A PHC on UTC.
        assert_eq!(at(l - 10, Timescale::Utc).1, Leap::Insert);
        // A figure given by hand: nothing armed.
        let a = sources(Some(37)).at_phc(l - 10 + 37, Timescale::Tai);
        assert_eq!(
            (a.offset.seconds, a.leap, a.after_midnight, a.near),
            (37, Leap::None, false, false)
        );
    }

    fn table_sources(given: Option<i32>, l: i64) -> UtcOffsetSources {
        UtcOffsetSources {
            given,
            shown: "f".into(),
            table: Some(LeapTable {
                entries: vec![(0, 37), (l, 38)],
                expires_unix: i64::MAX,
            }),
        }
    }

    #[test]
    fn a_reading_is_looked_up_at_the_phc_s_time_not_the_system_clock_s() {
        let l = 2_000_000_000_i64;
        let s = table_sources(None, l);
        // The PHC on the last day (TAI), the system clock a day behind
        // (not yet steered): the PHC's time decides.
        let r = Reading {
            sys_ns: (l - 2 * 86_400) * 1_000_000_000,
            phc_ns: (l - 3600 + 37) * 1_000_000_000 + 999_999_999,
            window_ns: 0,
            method: Method::Precise,
        };
        let a = s.at_reading(&r, Timescale::Tai);
        assert_eq!((a.offset.seconds, a.leap), (37, Leap::Insert));
        // And the other way: the system clock on the last day, the PHC
        // past the leap: 38, nothing due.
        let r = Reading {
            sys_ns: (l - 3600) * 1_000_000_000,
            phc_ns: (l + 3600 + 38) * 1_000_000_000,
            ..r
        };
        let a = s.at_reading(&r, Timescale::Tai);
        assert_eq!((a.offset.seconds, a.leap), (38, Leap::None));
    }

    #[test]
    fn readings_within_2_s_of_the_leap_s_edge_are_near() {
        let l = 2_000_000_000_i64;
        let s = table_sources(None, l);
        // The inserted second begins at TAI l + 37.
        let edge = l + 37;
        for (tai, near) in [
            (edge - 3, false),
            (edge - 2, true),
            (edge, true),
            (edge + 2, true),
            (edge + 3, false),
        ] {
            assert_eq!(s.at_phc(tai, Timescale::Tai).near, near, "{}", tai - edge);
        }
    }

    #[test]
    fn only_a_leap_this_run_armed_is_cleared() {
        // Nothing ever due (a figure given by hand, or the kernel's):
        // the kernel's bits, which another program may have set, are
        // never touched, during the run or at its end.
        let mut a = LeapArming::default();
        for _ in 0..3 {
            assert_eq!(a.next(Leap::None, false), None);
        }
        assert_eq!(a.on_exit(true), None);
        // Due: armed at each reading; then cleared once, and left alone.
        assert_eq!(a.next(Leap::Insert, false), Some(Leap::Insert));
        assert_eq!(a.next(Leap::Insert, false), Some(Leap::Insert));
        assert_eq!(a.next(Leap::None, false), Some(Leap::None));
        assert_eq!(a.next(Leap::None, false), None);
        assert_eq!(a.next(Leap::Delete, false), Some(Leap::Delete));
        assert_eq!(a.next(Leap::None, false), Some(Leap::None));
        // A given figure never arms anything, so never clears either.
        let at = table_sources(Some(37), 2_000_000_000).at_phc(0, Timescale::Tai);
        assert_eq!(LeapArming::default().next(at.leap, at.after_midnight), None);
    }

    #[test]
    fn no_leap_is_armed_afresh_after_its_midnight() {
        // Armed before midnight: kept through the seconds after it (the
        // system clock may not be there yet), then cleared.
        let mut a = LeapArming::default();
        assert_eq!(a.next(Leap::Insert, false), Some(Leap::Insert));
        assert_eq!(a.next(Leap::Insert, true), Some(Leap::Insert));
        assert_eq!(a.next(Leap::None, false), Some(Leap::None));
        // Started (or restarted) in those seconds: nothing armed, as the
        // kernel would make it at the next midnight, a day late; and
        // nothing cleared (not ours).
        let mut a = LeapArming::default();
        assert_eq!(a.next(Leap::Insert, true), None);
        assert_eq!(a.next(Leap::Delete, true), None);
        assert_eq!(a.next(Leap::None, false), None);
        // A different leap after midnight than the one armed (not a real
        // table, but whatever comes): ours is cleared, the other not armed.
        let mut a = LeapArming::default();
        a.next(Leap::Delete, false);
        assert_eq!(a.next(Leap::Insert, true), Some(Leap::None));
        assert_eq!(a.next(Leap::Insert, true), None);
    }

    #[test]
    fn a_run_ending_after_midnight_clears_its_own_arming() {
        // Ended in the seconds after the leap's midnight, armed: cleared,
        // or the kernel would make a second leap a day late.
        let mut a = LeapArming::default();
        a.next(Leap::Insert, false);
        a.next(Leap::Insert, true);
        assert_eq!(a.on_exit(true), Some(Leap::None));
        // Ended before midnight: left armed for the kernel to make.
        let mut a = LeapArming::default();
        a.next(Leap::Insert, false);
        assert_eq!(a.on_exit(false), None);
        // Nothing of ours armed: nothing touched.
        assert_eq!(LeapArming::default().on_exit(true), None);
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
