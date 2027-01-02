// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! The PTP service's hardware path: the card's clock, the map that brings
//! its stamps onto the local clock, the departures awaiting their stamps,
//! and, when asked, the servo that steers the card's clock.

use std::collections::VecDeque;
use std::net::{Ipv4Addr, UdpSocket};
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicI64, AtomicU32, AtomicU64, Ordering};
use std::sync::{Mutex, MutexGuard};

use super::keep::Keep;
use super::servo::{PiConfig, PiServo, Servo, Steer};
use super::{Capabilities, CardSetting, HardwareTimestamps, PhcMap, Refusal, StampClock, TxKeys};
use crate::clock::ClockModel;
use crate::follower::SyncMeasurement;

/// How long a departure's stamp is waited for: 20 ms. A card stamps
/// within a millisecond or so; some drivers are slower under load.
pub(crate) const TX_STAMP_TIMEOUT: std::time::Duration = std::time::Duration::from_millis(20);

/// How long the kernel's own stamp is waited for while the card's are not:
/// 1 ms. It is taken as the driver is handed the packet, most often within
/// the send call.
#[cfg(target_os = "linux")]
pub(crate) const KERNEL_STAMP_TIMEOUT: std::time::Duration = std::time::Duration::from_millis(1);

/// The card's time is given as the media clock only while it agrees with
/// the time followed within this: 10 µs (it is steered to that time; more
/// is a servo settling, or a step not yet taken).
pub(crate) const AGREE_NS: i64 = 10_000;

/// Arrivals remembered by their local time, to find a Sync's own card
/// stamp again when its measurement comes (with its Follow_Up).
const ARRIVALS_KEPT: usize = 32;

/// Unstamped arrivals, or departures whose stamps did not come, in a row
/// before something is done: the card's setting is read again, and set again
/// if another program changed it, or to the filter not yet tried (every
/// packet, or PTP's events where "every packet" gave no stamps). When that is
/// exhausted, `auto` falls back to software stamps ([`HardwareStatus::fallen_back`]).
/// Readings of the card's clock that failed, in a row, before it does too.
pub(crate) const HEAL_AFTER: u32 = 8;

/// A Sync agrees with the time followed within this: 100 µs, five times what
/// counts as held. One further off says nothing of the card's clock.
const FOLLOWED_NS: i64 = 100_000;
/// The same of the card's clock, while the time followed is not one to judge a
/// Sync by: 1 ms, where the servo steps.
const APART_NS: i64 = 1_000_000;

/// For how long the card's clock runs on at its last good rate while the time
/// followed cannot be trusted: 40 s. Late Syncs come in bursts of up to 16 s, and
/// 16 s more go by until none of them is in the line. After that it follows the
/// time given all the same, as everything else does, and is not called locked.
const COAST_NS: i64 = 40_000_000_000;

/// The card's clock is held to the leader once [`HELD_COUNT`] Syncs in a row
/// found it within this: 20 µs, a sample at 48 kHz. Not held any more once so
/// many in a row did not, or when it was stepped. Wider than the servo's own
/// lock (1 µs): behind a switch that does not know PTP single Syncs scatter
/// by some microseconds, and the clock is right for audio all the same.
pub(crate) const HELD_WITHIN_NS: i64 = 20_000;
/// See [`HELD_WITHIN_NS`].
pub(crate) const HELD_COUNT: u32 = 8;

/// How long the card's clock counts as held after the last Sync it was
/// measured by: 5 s, over twice the slowest Sync interval AES67 allows (2 s).
/// Longer without one, it runs on alone.
pub(crate) const HELD_NS: i64 = 5_000_000_000;

/// While fallen back: arrivals in a row with the card's stamp that put
/// the hardware path back (with departures stamped again too).
pub(crate) const REARM_AFTER: u32 = 8;

/// While fallen back, how often the card's setting is read again (and
/// set, as [`super::plan`] allows) and a departure's stamp waited for: 30 s.
/// Also how long a version of PTP that the card passes over is not to be
/// heard before the card's stamps are used again for the others.
pub(crate) const RETRY_NS: i64 = 30_000_000_000;

/// A stamp of a message whose (software) arrival or send came within this
/// of the end of a step of the card's clock, or before it, may have been
/// taken before the step and is not converted after it: 1 ms.
pub(crate) const STEP_GUARD_NS: i64 = 1_000_000;

/// How long a message's source is taken as a PTP clock on this machine
/// (its messages heard back over loopback, without the card's stamp):
/// 10 s.
const LOCAL_SOURCE_KEPT_NS: i64 = 10_000_000_000;

/// How long a Sync without the card's stamp says that its sender's come so:
/// 10 s, some of the slowest Sync intervals.
const UNSTAMPED_KEPT_NS: i64 = 10_000_000_000;

/// What the card is doing for a PTP service, for
/// [`crate::ptp_service::PtpService::hardware_status`].
#[derive(Debug, Clone, Copy, PartialEq)]
#[non_exhaustive]
pub struct HardwareStatus {
    /// The card's clock, `/dev/ptp<phc_index>`.
    pub phc_index: u32,
    /// The filter it stamps arrivals under (`HWTSTAMP_FILTER_*`).
    pub rx_filter: u32,
    /// Whether it could stamp one-step Syncs (not used: this library
    /// sends two-step).
    pub one_step_capable: bool,
    /// Event messages from other machines that the filter should have
    /// stamped but came without the card's stamp, and so were not used.
    pub rx_unstamped: u64,
    /// Event messages from another PTP program on this machine, heard back
    /// over loopback without the card's stamp: timed in software.
    pub rx_local_software: u64,
    /// Departures whose stamps came back from the card.
    pub tx_stamped: u64,
    /// Departures whose stamps did not come within 20 ms: a Sync's
    /// Follow_Up then carries the software stamp of its send; a
    /// Delay_Req's measurement is dropped.
    pub tx_missed: u64,
    /// Departures to a leader on this machine, timed in software as its
    /// Syncs are.
    pub tx_local_software: u64,
    /// Stamps not converted because a step of the card's clock came
    /// between the stamp and its reading.
    pub across_step: u64,
    /// Times the card's setting was read again and set again because it
    /// stopped stamping.
    pub heals: u64,
    /// Whether the service has fallen back to software stamps because the
    /// card stopped stamping (`auto` only); it comes back by itself once
    /// the card stamps again.
    pub fallen_back: bool,
    /// Times it fell back.
    pub fallbacks: u64,
    /// Heals that could not read the card's setting and so left it.
    pub setting_unreadable: u64,
    /// With `required`: the card stopped stamping and the service cannot
    /// fall back. Timing has stopped; say so loudly.
    pub failing: bool,
    /// Why it has fallen back, or is failing.
    pub why: Option<Refusal>,
    /// While leading: why the card does not time the Delay_Reqs of some
    /// followers, those of one PTP version. They are answered with software
    /// stamps, or with `required` not at all; the others keep the card's.
    pub delay_reqs: Option<Refusal>,
    /// Whether this service steers the card's clock.
    pub steering: bool,
    /// Whether the servo holds it to the time followed: 8 times in a row within
    /// 1 µs, and not 10 µs off since. False too when no Sync has measured it for
    /// 5 s, as it then runs on alone, when 8 Syncs in a row were far off, and
    /// while the time followed is not sure, is measured afresh, or is still slewed
    /// to another leader's.
    pub servo_locked: bool,
    /// Whether it runs on the leader's time as audio needs it: the last 8
    /// Syncs found it within 20 µs, or once did and not 8 in a row since
    /// missed, and the last is no older than 5 s.
    pub held: bool,
    /// How long ago a Sync last measured it, ns; `None` before the first.
    pub measured_age_ns: Option<i64>,
    /// How long ago a Sync was last passed over in setting it, ns: one far
    /// off, that neither the time followed nor the Syncs before it agree with.
    pub passed_over_age_ns: Option<i64>,
    /// The card clock's offset from the leader at the last Sync, ns.
    pub offset_ns: Option<i64>,
    /// The frequency adjustment the servo asks, ppb.
    pub frequency_ppb: f64,
    /// Steps of the card's clock the servo made.
    pub steps: u64,
    /// By how much the last of them moved it, ns.
    pub last_step_ns: Option<i64>,
    /// Adjustments the card refused.
    pub steer_errors: u64,
    /// The width of the last reading of the card's clock against the
    /// local clock, ns (0 where the card latches both together).
    pub cross_window_ns: i64,
    /// Whether the media clock is read from the card's clock now.
    pub media_from_card: bool,
}

/// One step of the card's clock ([`crate::ptp_service::PtpService::card_steps`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub struct CardStep {
    /// Its number, from 1: steps in a row have numbers in a row.
    pub number: u64,
    /// By how much it moved the clock, ns.
    pub by_ns: i64,
    /// The clock's time after it, ns since 1970 as the leader counts them;
    /// `None` when it could not be read then.
    pub to_ns: Option<i64>,
}

impl CardStep {
    /// One to show, for tests of a host.
    #[doc(hidden)]
    pub fn for_test(by_ns: i64, to_ns: Option<i64>) -> CardStep {
        CardStep {
            number: 1,
            by_ns,
            to_ns,
        }
    }
}

/// Steps remembered for whoever asks late.
const STEPS_KEPT: usize = 32;

fn recover<T>(lock: &Mutex<T>) -> MutexGuard<'_, T> {
    lock.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// The card's stamping setting, read and set (Linux's `SIOCGHWTSTAMP`,
/// `SIOCSHWTSTAMP`), so that the service can set it again when another
/// program changed it; tests use a fake.
pub(crate) trait CardControl: Send + Sync {
    /// The setting now.
    fn setting(&self) -> std::io::Result<CardSetting>;
    /// Sets it; gives what the driver set.
    fn set(&self, setting: CardSetting) -> std::io::Result<CardSetting>;
}

/// How an arrival is to be timed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ArrivalTime {
    /// At this local time (the card's stamp, or a software one where the
    /// card's is not to be had and not to be expected).
    At(i64),
    /// Not used for timing.
    Drop,
}

/// How a departure is to be timed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum DepartureTime {
    /// The card's stamp, on the local clock.
    Card(i64),
    /// To be timed in software (fallen back, or to a leader on this
    /// machine): by the kernel's stamp, on the wall clock, if it came, else
    /// by the middle of the send call.
    Software(Option<i64>),
    /// No stamp from the card: counted. The kernel's, if it came.
    Missed(Option<i64>),
}

/// The stamps that came for one departure.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct Stamps {
    /// The card's, on its clock.
    hardware_ns: Option<i64>,
    /// The kernel's, on the wall clock.
    software_ns: Option<i64>,
}

/// Gathers the stamps of departure `key` from `next` (one off the error
/// queue, or `None` when no more came in time), until the card's has come,
/// or, with `card` false, the first. The kernel gives its own first.
#[cfg(target_os = "linux")]
fn gather(
    keys: &mut TxKeys,
    key: u32,
    card: bool,
    mut next: impl FnMut() -> Option<super::linux::TxStamp>,
) -> Stamps {
    let mut found = Stamps::default();
    while let Some(stamp) = next() {
        if stamp.key != key {
            // An older departure's, late: passed over.
            keys.stamped(stamp.key);
            continue;
        }
        found.software_ns = found.software_ns.or(stamp.software_ns);
        found.hardware_ns = stamp.hardware_ns;
        if !card || found.hardware_ns.is_some() {
            keys.stamped(key);
            return found;
        }
    }
    keys.give_up(key);
    found
}

/// A run of departures whose stamps did not come: heals tried in it (0: none
/// yet), and whether `required` says it is failing. Arrivals keep their own
/// ([`Streak`]), so that stamped Syncs never hide Delay_Reqs whose stamps
/// never come (two PTP programs on one card, for one).
#[derive(Default)]
struct Run {
    tries: AtomicU32,
    failing: AtomicBool,
}

impl Run {
    fn clear(&self) {
        self.tries.store(0, Ordering::Relaxed);
        self.failing.store(false, Ordering::Relaxed);
    }
}

/// What an arrival is like for the card: a Sync by its sender, for one
/// leader is followed; any other by its PTP minor version, for many ask.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct Kind {
    class: Class,
    from: [u8; 10],
    minor: u8,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
enum Class {
    #[default]
    Sync,
    DelayReq,
    /// The peer delay mechanism's.
    Peer,
}

impl Kind {
    fn of(message: &[u8]) -> Kind {
        let class = match message.first().map(|b| b & 0x0f) {
            Some(0) => Class::Sync,
            Some(1) => Class::DelayReq,
            _ => Class::Peer,
        };
        let sync = class == Class::Sync;
        let from = message.get(20..30).filter(|_| sync);
        Kind {
            class,
            from: from.map_or([0; 10], |id| id.try_into().expect("ten octets")),
            minor: if sync { 0 } else { minor_of(message) },
        }
    }
}

/// A message's minorVersionPTP.
fn minor_of(message: &[u8]) -> u8 {
    message.get(1).map_or(0, |b| b >> 4)
}

/// What [`Hardware::heal`] came to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Healed {
    /// The card is set otherwise than it was.
    Set,
    /// There was nothing to set, or the driver did not take it.
    Nothing,
    /// This program may not set the card (`EPERM`).
    NotPermitted,
}

/// No `HWTSTAMP_FILTER_*`.
const NO_FILTER: u32 = u32::MAX;

/// Settings tried in one run of failures, at most: another program that
/// keeps undoing them is given way to.
const MOST_TRIES: u32 = 3;

/// A run of arrivals that must be timed and came without the card's stamp,
/// each [`Class`] apart. Only a stamped one of the last one's kind ends
/// it: a card may stamp another clock's PTP 2.0 and pass over a leader's 2.1.
#[derive(Debug, Default)]
struct Streak {
    unstamped: u32,
    last: Kind,
    last_ns: i64,
    /// Heals tried in it.
    tries: u32,
    failing: bool,
}

#[cfg(test)]
type Between = Mutex<Option<Box<dyn FnMut(&Hardware) + Send>>>;

pub(crate) struct Hardware {
    clock: Box<dyn StampClock>,
    card: Keep,
    caps: Capabilities,
    serving: bool,
    required: bool,
    map: Mutex<PhcMap>,
    pub(crate) keys: Mutex<TxKeys>,
    /// (local, card) times of arrivals stamped since the last step.
    arrivals: Mutex<VecDeque<(i64, i64)>>,
    /// The card clock's generation, a sequence lock: twice the steps made,
    /// odd while one is being made. A stamp is converted between two reads
    /// of it, and dropped if it changed.
    generation: AtomicU64,
    /// The local time the last step ended (i64::MIN before any).
    step_ended_ns: AtomicI64,
    /// Serialises steps (the servo's lock does too; this is the step's own).
    stepping: Mutex<()>,
    /// Tests: called once inside `convert`, between the reads of the
    /// generation.
    #[cfg(test)]
    between: Between,
    /// Tests: a card that is not there ([`super::pretend`]).
    #[cfg(all(feature = "test-hooks", target_os = "linux"))]
    pub(super) pretend: Option<std::sync::Arc<super::pretend::Pretend>>,
    servo: Option<Mutex<Steering>>,
    /// Which measurements the servo is given. Locked after it.
    /// The last steps, the oldest first.
    last_steps: Mutex<VecDeque<CardStep>>,
    phc_index: u32,
    rx_filter: AtomicU32,
    one_step_capable: bool,
    /// This machine's addresses, and when they were read.
    local_addresses: Mutex<(Vec<Ipv4Addr>, i64)>,
    /// Port identities of PTP clocks on this machine heard lately, and
    /// when.
    local_sources: Mutex<Vec<([u8; 10], i64)>>,
    rx_unstamped: AtomicU64,
    rx_local_software: AtomicU64,
    tx_stamped: AtomicU64,
    tx_missed: AtomicU64,
    tx_local_software: AtomicU64,
    across_step: AtomicU64,
    heals: AtomicU64,
    fallbacks: AtomicU64,
    /// By [`Class`].
    streaks: [Mutex<Streak>; 3],
    /// Whether an arrival that this clock times was stamped under the filter
    /// now set; the filters that failed to since one last was, as bits; the
    /// filter another program had when it was widened to "all" (`NO_FILTER`:
    /// none); and whether "all" is known to give nothing on this card.
    proven: AtomicBool,
    tried: AtomicU32,
    widened_from: AtomicU32,
    all_is_useless: AtomicBool,
    /// The minor versions of PTP whose Delay_Reqs are answered in software,
    /// as bits, and why; when any Delay_Req was last stamped.
    soft_requests: AtomicU32,
    delay_reqs: Mutex<Option<Refusal>>,
    request_stamped_ns: AtomicI64,
    /// Readings of the card's clock that failed, in a row; the last one's
    /// error number (0: none); whether `required` says it is failing.
    clock_misses: AtomicU32,
    clock_errno: AtomicI32,
    clock_failing: AtomicBool,
    why: Mutex<Option<Refusal>>,
    tx_in_a_row: AtomicU32,
    tx_run: Run,
    /// Heals that found the card's setting unreadable, and so left it.
    setting_unreadable: AtomicU64,
    fallen_back: AtomicBool,
    /// While fallen back: card-stamped arrivals in a row, and whether the
    /// last departure tried with the card's stamp got one.
    rearm_in_a_row: AtomicU32,
    tx_probe_ok: AtomicBool,
    probe_due: AtomicBool,
    last_retry_ns: AtomicI64,
    steps: AtomicU64,
    /// i64::MIN for none, as the two below.
    last_step_ns: AtomicI64,
    steer_errors: AtomicU64,
    offset_ns: AtomicI64,
    /// When a Sync last measured the card's clock (local time).
    measured_ns: AtomicI64,
    /// When a Sync was last not let to the servo ([`FOLLOWED_NS`]).
    passed_over_ns: AtomicI64,
    /// The last Sync of another machine that came without the card's stamp
    /// and was not used: whose, and when.
    unstamped_sync: Mutex<Option<([u8; 10], i64)>>,
    servo_locked: AtomicBool,
    held: AtomicBool,
    /// Syncs in a row that speak against what `held` says.
    held_against: AtomicU32,
    frequency_bits: AtomicU64,
    cross_window_ns: AtomicI64,
    media_from_card: AtomicBool,
}

/// What [`Hardware::new`] is given beyond the card's clock.
pub(crate) struct Setup {
    pub card: Keep,
    pub caps: Capabilities,
    pub phc_index: u32,
    pub rx_filter: u32,
    pub one_step_capable: bool,
    pub serving: bool,
    pub required: bool,
    pub steer: bool,
}

/// The servo of the card's clock, and when it may use the time given.
struct Steering {
    servo: Box<dyn Servo>,
    /// When that was last to be trusted, or measured again after a pause.
    trusted_ns: i64,
    last_ns: Option<i64>,
    /// Whether it was since there last was no time given: what the servo said
    /// before is of another leader, or of the time before a jump.
    since_no_time: bool,
    /// Syncs in a row that were far off.
    apart: u32,
}

impl Steering {
    /// Whether the card's clock follows the time given at the Sync of `now_ns`,
    /// `trusted` or not; and whether it was not for longer than [`COAST_NS`].
    fn follows(&mut self, trusted: bool, now_ns: i64) -> (bool, bool) {
        self.since_no_time |= trusted;
        let since = |ns: i64| now_ns.saturating_sub(ns);
        let pause = self.last_ns.is_none_or(|last| since(last) > HELD_NS);
        self.last_ns = Some(now_ns);
        if trusted || pause {
            self.trusted_ns = now_ns;
        }
        let long = since(self.trusted_ns) > COAST_NS;
        (trusted || long, long)
    }
}

impl Hardware {
    /// Over `clock`, as `setup` says.
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    pub(crate) fn new(clock: Box<dyn StampClock>, setup: Setup) -> Hardware {
        let frequency = clock.frequency_ppb().unwrap_or(0.0);
        let servo = setup.steer.then(|| {
            let config = PiConfig {
                max_ppb: PiConfig::default().max_ppb.min(clock.max_frequency_ppb()),
                ..PiConfig::default()
            };
            Mutex::new(Steering {
                servo: Box::new(PiServo::new(config, frequency)),
                trusted_ns: 0,
                last_ns: None,
                since_no_time: false,
                apart: 0,
            })
        });
        let hardware = Hardware {
            clock,
            card: setup.card,
            caps: setup.caps,
            serving: setup.serving,
            required: setup.required,
            map: Mutex::new(PhcMap::new()),
            keys: Mutex::new(TxKeys::default()),
            arrivals: Mutex::new(VecDeque::with_capacity(ARRIVALS_KEPT)),
            generation: AtomicU64::new(0),
            step_ended_ns: AtomicI64::new(i64::MIN),
            stepping: Mutex::new(()),
            #[cfg(test)]
            between: Mutex::new(None),
            #[cfg(all(feature = "test-hooks", target_os = "linux"))]
            pretend: None,
            servo,
            last_steps: Mutex::default(),
            phc_index: setup.phc_index,
            rx_filter: AtomicU32::new(setup.rx_filter),
            one_step_capable: setup.one_step_capable,
            local_addresses: Mutex::new((Vec::new(), i64::MIN)),
            local_sources: Mutex::new(Vec::new()),
            rx_unstamped: AtomicU64::new(0),
            rx_local_software: AtomicU64::new(0),
            tx_stamped: AtomicU64::new(0),
            tx_missed: AtomicU64::new(0),
            tx_local_software: AtomicU64::new(0),
            across_step: AtomicU64::new(0),
            heals: AtomicU64::new(0),
            fallbacks: AtomicU64::new(0),
            streaks: Default::default(),
            proven: AtomicBool::new(false),
            tried: AtomicU32::new(0),
            widened_from: AtomicU32::new(NO_FILTER),
            all_is_useless: AtomicBool::new(false),
            soft_requests: AtomicU32::new(0),
            delay_reqs: Mutex::new(None),
            request_stamped_ns: AtomicI64::new(i64::MIN),
            clock_misses: AtomicU32::new(0),
            clock_errno: AtomicI32::new(0),
            clock_failing: AtomicBool::new(false),
            why: Mutex::new(None),
            tx_in_a_row: AtomicU32::new(0),
            tx_run: Run::default(),
            setting_unreadable: AtomicU64::new(0),
            fallen_back: AtomicBool::new(false),
            rearm_in_a_row: AtomicU32::new(0),
            tx_probe_ok: AtomicBool::new(true),
            probe_due: AtomicBool::new(false),
            last_retry_ns: AtomicI64::new(0),
            steps: AtomicU64::new(0),
            last_step_ns: AtomicI64::new(i64::MIN),
            measured_ns: AtomicI64::new(i64::MIN),
            passed_over_ns: AtomicI64::new(i64::MIN),
            unstamped_sync: Mutex::default(),
            steer_errors: AtomicU64::new(0),
            offset_ns: AtomicI64::new(i64::MIN),
            servo_locked: AtomicBool::new(false),
            held: AtomicBool::new(false),
            held_against: AtomicU32::new(0),
            frequency_bits: AtomicU64::new(frequency.to_bits()),
            cross_window_ns: AtomicI64::new(0),
            media_from_card: AtomicBool::new(false),
        };
        hardware.read_card();
        hardware
    }

    /// Reads the card's clock against the local clock into the map.
    fn read_card(&self) -> Option<PhcMap> {
        let stamp = match self.clock.cross_stamp() {
            Ok(stamp) => stamp,
            Err(error) => {
                let errno = error.raw_os_error().unwrap_or(0);
                self.clock_errno.store(errno, Ordering::Relaxed);
                return None;
            }
        };
        self.cross_window_ns
            .store(stamp.window_ns, Ordering::Relaxed);
        let mut map = recover(&self.map);
        map.update(stamp);
        Some(*map)
    }

    /// The card's stamp `raw` of something that arrived or was sent at
    /// local time `software_ns` (a software reading, a little after the
    /// card's stamp), on the local clock; `Err(())` when it may have been
    /// taken before a step of the card's clock, or a step came while it
    /// was converted (counted); `Ok(None)` when the card's clock could not
    /// be read. Lock-free against steps: the generation is read before
    /// and after, and the stamp dropped if it changed.
    fn convert(&self, raw: i64, software_ns: i64) -> Result<Option<i64>, ()> {
        let before = self.generation.load(Ordering::SeqCst);
        let ended = self.step_ended_ns.load(Ordering::SeqCst);
        let across = before % 2 == 1
            || (ended != i64::MIN && software_ns < ended.saturating_add(STEP_GUARD_NS));
        let local = if across {
            None
        } else {
            self.read_card().and_then(|map| map.to_local(raw))
        };
        #[cfg(test)]
        {
            let between = recover(&self.between).take();
            if let Some(mut between) = between {
                between(self);
            }
        }
        if across || self.generation.load(Ordering::SeqCst) != before {
            self.across_step.fetch_add(1, Ordering::Relaxed);
            return Err(());
        }
        match local {
            Some(_) => {
                self.clock_misses.store(0, Ordering::Relaxed);
                self.clock_failing.store(false, Ordering::Relaxed);
            }
            None => self.clock_unread(),
        }
        Ok(local)
    }

    /// The card's clock could not be read, so a stamp came to nothing: after
    /// [`HEAL_AFTER`] in a row its stamps are of no use.
    fn clock_unread(&self) {
        if self.clock_misses.fetch_add(1, Ordering::Relaxed) + 1 < HEAL_AFTER {
            return;
        }
        self.clock_misses.store(0, Ordering::Relaxed);
        let errno = Some(self.clock_errno.load(Ordering::Relaxed)).filter(|&errno| errno != 0);
        let why = Refusal::ClockUnreadable(errno);
        if self.required {
            self.clock_failing.store(true, Ordering::Relaxed);
            *recover(&self.why) = Some(why);
        } else {
            self.fall_back(why);
        }
    }

    /// Software stamps from now on, until the card's can be had again.
    fn fall_back(&self, why: Refusal) {
        *recover(&self.why) = Some(why);
        self.rearm_in_a_row.store(0, Ordering::Relaxed);
        self.tx_probe_ok
            .store(why != Refusal::DeparturesUnstamped, Ordering::Relaxed);
        if !self.fallen_back.swap(true, Ordering::Relaxed) {
            self.fallbacks.fetch_add(1, Ordering::Relaxed);
        }
    }

    /// Steps the card's clock by `by_ns` and sets its frequency: the
    /// generation odd throughout, the map started again from a reading
    /// after the step, and the arrivals kept forgotten (they are of the
    /// old time), so that no stamp taken before it is converted after it.
    fn step(&self, by_ns: i64, frequency_ppb: f64) -> std::io::Result<()> {
        let _stepping = recover(&self.stepping);
        self.generation.fetch_add(1, Ordering::SeqCst);
        let stepped = self
            .clock
            .step_ns(by_ns)
            .and_then(|()| self.clock.set_frequency_ppb(frequency_ppb));
        let number = self.steps.fetch_add(1, Ordering::Relaxed) + 1;
        self.last_step_ns.store(by_ns, Ordering::Relaxed);
        recover(&self.map).restart();
        recover(&self.arrivals).clear();
        let reading = self.read_card().and_then(|map| map.last());
        {
            let mut last = recover(&self.last_steps);
            if last.len() >= STEPS_KEPT {
                last.pop_front();
            }
            let to_ns = reading.map(|reading| reading.phc_ns);
            last.push_back(CardStep {
                number,
                by_ns,
                to_ns,
            });
        }
        let ended = reading.map_or_else(crate::net::local_now_ns, |reading| reading.local_ns);
        self.step_ended_ns.store(ended, Ordering::SeqCst);
        self.generation.fetch_add(1, Ordering::SeqCst);
        stepped
    }

    /// The steps numbered above `after`, the oldest first: the last
    /// [`STEPS_KEPT`] at most.
    pub(crate) fn steps_after(&self, after: u64) -> Vec<CardStep> {
        let last = recover(&self.last_steps);
        let new = last.iter().filter(|step| step.number > after);
        new.copied().collect()
    }

    /// The card clock's generation: steps made so far.
    #[cfg(test)]
    pub(crate) fn epoch(&self) -> u64 {
        self.generation.load(Ordering::SeqCst) / 2
    }

    /// Whether `address` is one of this machine's.
    fn is_local_address(&self, address: Ipv4Addr, now_ns: i64) -> bool {
        if address.is_loopback() {
            return true;
        }
        let mut cached = recover(&self.local_addresses);
        if now_ns.saturating_sub(cached.1) >= 1_000_000_000 {
            #[cfg(not(test))]
            {
                cached.0 = if_addrs::get_if_addrs()
                    .unwrap_or_default()
                    .into_iter()
                    .filter_map(|interface| match interface.addr {
                        if_addrs::IfAddr::V4(v4) => Some(v4.ip),
                        _ => None,
                    })
                    .collect();
            }
            cached.1 = now_ns;
        }
        cached.0.contains(&address)
    }

    #[cfg(test)]
    pub(crate) fn set_local_addresses(&self, addresses: Vec<Ipv4Addr>) {
        *recover(&self.local_addresses) = (addresses, i64::MAX / 2);
    }

    /// Whether `leader` (a sourcePortIdentity's ten octets) is a PTP clock
    /// on this machine, heard lately.
    pub(crate) fn is_local_source(&self, leader: [u8; 10], now_ns: i64) -> bool {
        recover(&self.local_sources)
            .iter()
            .any(|&(id, at)| id == leader && now_ns.saturating_sub(at) < LOCAL_SOURCE_KEPT_NS)
    }

    /// Whether any PTP clock on this machine was heard lately.
    pub(crate) fn any_local_source(&self, now_ns: i64) -> bool {
        recover(&self.local_sources)
            .iter()
            .any(|&(_, at)| now_ns.saturating_sub(at) < LOCAL_SOURCE_KEPT_NS)
    }

    fn note_local_source(&self, message: &[u8], now_ns: i64) {
        let Some(id) = message.get(20..30) else {
            return;
        };
        let id: [u8; 10] = id.try_into().expect("ten octets");
        let mut sources = recover(&self.local_sources);
        sources
            .retain(|&(other, at)| other != id && now_ns.saturating_sub(at) < LOCAL_SOURCE_KEPT_NS);
        if sources.len() < 16 {
            sources.push((id, now_ns));
        }
    }

    /// How to time an event `message` that arrived at `software_ns` (the
    /// kernel's software stamp, or the read), from `source`, with the
    /// card's stamp `hardware_ns` if it gave one; `own`: one of this
    /// clock's own, heard back. `timed` says whether this clock times it (a
    /// Sync of the leader it follows, a request it answers); it is asked
    /// only when that matters.
    ///
    /// The card's stamp when there is one and no step came between. A
    /// message from another PTP program on this machine (heard back over
    /// loopback, which no card stamps) or this clock's own is timed in
    /// software, counted apart. So is one the card's filter does not
    /// stamp. Any other without the card's stamp is not used, and counts
    /// towards [`HEAL_AFTER`] if this clock times it.
    pub(crate) fn arrival_time(
        &self,
        message: &[u8],
        hardware_ns: Option<i64>,
        software_ns: i64,
        source: Option<Ipv4Addr>,
        own: bool,
        timed: impl Fn() -> bool,
    ) -> ArrivalTime {
        #[cfg(all(feature = "test-hooks", target_os = "linux"))]
        let hardware_ns = match &self.pretend {
            Some(pretend) => pretend.arrival(message, software_ns),
            None => hardware_ns,
        };
        let fallen = self.fallen_back.load(Ordering::Relaxed);
        let kind = Kind::of(message);
        if let Some(raw) = hardware_ns {
            self.stamped(kind, software_ns, &timed);
            if fallen && !(timed() && self.rearms(software_ns)) {
                return ArrivalTime::At(software_ns);
            }
            let Ok(Some(local)) = self.convert(raw, software_ns) else {
                return ArrivalTime::Drop;
            };
            let mut arrivals = recover(&self.arrivals);
            if arrivals.len() >= ARRIVALS_KEPT {
                arrivals.pop_front();
            }
            arrivals.push_back((local, raw));
            return ArrivalTime::At(local);
        }
        if own {
            return ArrivalTime::At(software_ns);
        }
        if source.is_some_and(|address| self.is_local_address(address, software_ns)) {
            self.rx_local_software.fetch_add(1, Ordering::Relaxed);
            self.note_local_source(message, software_ns);
            return ArrivalTime::At(software_ns);
        }
        let filter = self.rx_filter.load(Ordering::Relaxed);
        if !super::filter_stamps(filter, message.first().map_or(0xff, |b| b & 0x0f)) {
            return ArrivalTime::At(software_ns);
        }
        if kind.class == Class::DelayReq && (fallen || self.is_soft(kind.minor)) {
            // One follower's: nothing to the others.
            return ArrivalTime::At(software_ns);
        }
        let timed = timed();
        if fallen {
            if timed {
                self.rearm_in_a_row.store(0, Ordering::Relaxed);
                let mut streak = self.streak(kind);
                (streak.last, streak.last_ns) = (kind, software_ns);
                streak.unstamped = streak.unstamped.saturating_add(1);
            }
            return ArrivalTime::At(software_ns);
        }
        self.rx_unstamped.fetch_add(1, Ordering::Relaxed);
        if kind.class == Class::Sync {
            self.note_unstamped_sync(kind.from, timed, software_ns);
        }
        if timed {
            self.unstamped(kind, minor_of(message), software_ns);
        }
        ArrivalTime::Drop
    }

    /// A Sync of `from` was dropped, as no stamp of the card came with it. That
    /// of the leader followed (`timed`) is remembered before others'.
    fn note_unstamped_sync(&self, from: [u8; 10], timed: bool, now_ns: i64) {
        let mut last = recover(&self.unstamped_sync);
        let old = |&(_, at): &([u8; 10], i64)| now_ns.saturating_sub(at) >= UNSTAMPED_KEPT_NS;
        if timed || last.as_ref().is_none_or(|was| was.0 == from || old(was)) {
            *last = Some((from, now_ns));
        }
    }

    /// Whose Syncs arrive without the card's stamp and are not used, at local
    /// time `now_ns`.
    pub(crate) fn unstamped_sync(&self, now_ns: i64) -> Option<[u8; 10]> {
        let last = *recover(&self.unstamped_sync);
        let lately = |at: i64| now_ns.saturating_sub(at) < UNSTAMPED_KEPT_NS;
        last.filter(|&(_, at)| lately(at)).map(|(from, _)| from)
    }

    fn streak(&self, kind: Kind) -> MutexGuard<'_, Streak> {
        recover(&self.streaks[kind.class as usize])
    }

    /// Whether Delay_Reqs of PTP 2.`minor` are answered in software.
    fn is_soft(&self, minor: u8) -> bool {
        self.soft_requests.load(Ordering::Relaxed) & (1 << minor) != 0
    }

    /// An arrival of `kind` was stamped: ends the run of unstamped ones of
    /// its kind. So does a new leader's Sync, and of the peer delay messages
    /// any once those the card passes over have not been heard for
    /// [`RETRY_NS`].
    fn stamped(&self, kind: Kind, now_ns: i64, timed: impl Fn() -> bool) {
        // (Asked with no lock held: it takes the clock's.)
        if !self.proven.load(Ordering::Relaxed) && timed() {
            self.prove();
        }
        if kind.class == Class::DelayReq {
            self.request_stamped_ns.store(now_ns, Ordering::Relaxed);
            if self.is_soft(kind.minor) {
                self.soft_requests
                    .fetch_and(!(1 << kind.minor), Ordering::Relaxed);
            }
        }
        let (last, last_ns) = {
            let mut streak = self.streak(kind);
            if streak.unstamped == 0 && streak.tries == 0 {
                return;
            }
            if kind.class == Class::DelayReq {
                // Not everybody's any more.
                streak.failing = false;
            }
            (streak.last, streak.last_ns)
        };
        let new_leader = kind.class == Class::Sync && kind != last && timed();
        // (What is said of some Delay_Reqs stays said, so that it is said once.)
        let gone = kind.class != Class::DelayReq && now_ns.saturating_sub(last_ns) >= RETRY_NS;
        if kind == last || new_leader || gone {
            *self.streak(kind) = Streak::default();
            if kind.class == Class::DelayReq {
                *recover(&self.delay_reqs) = None;
            }
        }
    }

    /// The filter now set stamps what this clock times. Where "all" was
    /// tried and did not, it is not tried again on this card in this run.
    fn prove(&self) {
        self.proven.store(true, Ordering::Relaxed);
        let tried = self.tried.swap(0, Ordering::Relaxed);
        let filter = self.rx_filter.load(Ordering::Relaxed);
        if tried & (1 << super::FILTER_ALL) != 0 && filter != super::FILTER_ALL {
            self.all_is_useless.store(true, Ordering::Relaxed);
            self.card.remember(filter);
        }
    }

    /// An arrival of `kind` that this clock times came unstamped. After
    /// [`HEAL_AFTER`] in a row the card is set to the filter not yet tried;
    /// when none is left, `auto` falls back to software stamps and `required`
    /// says it is failing. Of Delay_Reqs, only those of that PTP version are
    /// answered in software, or with `required` not at all: one follower is
    /// not to cost the others the card's stamps.
    fn unstamped(&self, kind: Kind, minor: u8, now_ns: i64) {
        let tries = {
            let mut streak = self.streak(kind);
            (streak.last, streak.last_ns) = (kind, now_ns);
            streak.unstamped += 1;
            if streak.unstamped < HEAL_AFTER {
                return;
            }
            streak.unstamped = 0;
            streak.tries = streak.tries.saturating_add(1);
            streak.tries
        };
        let healed = self.heal(true);
        if healed == Healed::Set && tries <= MOST_TRIES {
            return;
        }
        let why = match healed {
            Healed::NotPermitted => Refusal::ArrivalsNotPermitted { minor },
            _ => Refusal::ArrivalsUnstamped { minor },
        };
        if kind.class == Class::DelayReq {
            *recover(&self.delay_reqs) = Some(why);
            let others = self.request_stamped_ns.load(Ordering::Relaxed);
            if !self.required {
                self.soft_requests.fetch_or(1 << minor, Ordering::Relaxed);
            } else if others == i64::MIN || now_ns.saturating_sub(others) >= RETRY_NS {
                // Nobody is answered.
                *recover(&self.why) = Some(why);
                self.streak(kind).failing = true;
            }
        } else if self.required {
            *recover(&self.why) = Some(why);
            self.streak(kind).failing = true;
        } else {
            self.fall_back(why);
        }
    }

    /// [`HEAL_AFTER`] departures in a row without the card's stamp: the
    /// first time, the card is set again as far as may be; the next, `auto`
    /// falls back to software stamps and `required` says it is failing.
    fn departures_failed(&self) {
        let tries = self.tx_run.tries.fetch_add(1, Ordering::Relaxed) + 1;
        if tries == 1 || self.required {
            self.heal(false);
        }
        if tries == 1 {
            return;
        }
        if self.required {
            self.tx_run.failing.store(true, Ordering::Relaxed);
            *recover(&self.why) = Some(Refusal::DeparturesUnstamped);
        } else {
            self.fall_back(Refusal::DeparturesUnstamped);
        }
    }

    /// Reads the card's setting again and sets it again if another program
    /// changed it (only as [`super::plan`] allows). With `passed_over`, a
    /// setting in place that names what is timed and does not stamp it is
    /// changed to the filter not yet tried: every packet; or, where that was
    /// set here and has stamped nothing timed, back to what another program
    /// had, or else PTP's events. A setting that cannot be read is left
    /// alone, counted: it may be another program's, which is never
    /// overwritten unseen.
    fn heal(&self, passed_over: bool) -> Healed {
        use super::{FILTER_ALL, FILTER_PTP_V2_EVENT, FILTER_PTP_V2_L4_EVENT, TX_ON};
        self.heals.fetch_add(1, Ordering::Relaxed);
        let Ok(current) = self.card.setting() else {
            self.setting_unreadable.fetch_add(1, Ordering::Relaxed);
            return Healed::Nothing;
        };
        let mut caps = self.caps;
        if self.all_is_useless.load(Ordering::Relaxed) {
            caps.rx_filters &= !(1 << FILTER_ALL);
        }
        let Ok(plan) = super::plan(caps, Some(current), self.serving) else {
            return Healed::Nothing;
        };
        if let Some(setting) = plan.set {
            self.widened_from.store(NO_FILTER, Ordering::Relaxed);
            return self.set(current, setting);
        }
        let filter = plan.rx_filter;
        if self.rx_filter.swap(filter, Ordering::Relaxed) != filter {
            self.proven.store(false, Ordering::Relaxed);
        }
        if !passed_over {
            return Healed::Nothing;
        }
        let tried = self.tried.fetch_or(1 << filter, Ordering::Relaxed) | 1 << filter;
        let untried = |filter: &u32| caps.supports_filter(*filter) && tried & (1 << *filter) == 0;
        if let Some(wider) = super::widened(caps, current).filter(|s| untried(&s.rx_filter)) {
            let healed = self.set(current, wider);
            if healed == Healed::Set {
                self.widened_from.store(filter, Ordering::Relaxed);
            }
            return healed;
        }
        let useless = filter == FILTER_ALL
            && !self.proven.load(Ordering::Relaxed)
            && self.card.is_ours(current);
        if !useless {
            return Healed::Nothing;
        }
        let to = |rx_filter| CardSetting {
            tx_type: TX_ON,
            rx_filter,
        };
        match self.widened_from.swap(NO_FILTER, Ordering::Relaxed) {
            NO_FILTER => [FILTER_PTP_V2_EVENT, FILTER_PTP_V2_L4_EVENT]
                .into_iter()
                .find(untried)
                .map_or(Healed::Nothing, |other| self.set(current, to(other))),
            theirs => {
                // It failed before: nothing new to try.
                self.set(current, to(theirs));
                Healed::Nothing
            }
        }
    }

    fn set(&self, current: CardSetting, setting: CardSetting) -> Healed {
        let given = match self.card.set(current, setting) {
            Ok(given) => given,
            Err(error) if error.raw_os_error() == Some(libc_eperm()) => {
                return Healed::NotPermitted
            }
            Err(_) => return Healed::Nothing,
        };
        let Ok(filter) = super::accept_reply(given, self.serving) else {
            return Healed::Nothing;
        };
        self.rx_filter.store(filter, Ordering::Relaxed);
        self.proven.store(false, Ordering::Relaxed);
        if (current.tx_type, current.rx_filter) == (super::TX_ON, filter) {
            Healed::Nothing
        } else {
            Healed::Set
        }
    }

    /// Lets go of the card as the service ends: its setting is put back as
    /// it was, unless another clock or program uses it, and not set again.
    pub(crate) fn leave(&self) {
        self.card.leave();
    }

    /// While fallen back: one more arrival this clock times has the card's
    /// stamp. Whether the card's stamps are used again from this one on.
    fn rearms(&self, now_ns: i64) -> bool {
        if self.rearm_in_a_row.fetch_add(1, Ordering::Relaxed) + 1 < REARM_AFTER
            || !self.tx_probe_ok.load(Ordering::Relaxed)
        {
            return false;
        }
        let blocks = [Class::Sync, Class::Peer].map(|class| &self.streaks[class as usize]);
        let passes_over = blocks.into_iter().any(|streak| {
            let streak = recover(streak);
            let any = streak.unstamped > 0 || streak.tries > 0;
            any && now_ns.saturating_sub(streak.last_ns) < RETRY_NS
        });
        if passes_over || self.read_card().is_none() {
            self.rearm_in_a_row.store(0, Ordering::Relaxed);
            return false;
        }
        self.rearm();
        true
    }

    fn rearm(&self) {
        self.fallen_back.store(false, Ordering::Relaxed);
        self.rearm_in_a_row.store(0, Ordering::Relaxed);
        for streak in &self.streaks {
            *recover(streak) = Streak::default();
        }
        self.clock_misses.store(0, Ordering::Relaxed);
        self.tx_in_a_row.store(0, Ordering::Relaxed);
        self.tx_run.clear();
    }

    /// How a departure numbered `key` on `socket`, sent from local time
    /// `sent_ns`, is to be timed: the card's stamp, waited for (up to
    /// [`TX_STAMP_TIMEOUT`]); the software stamp while fallen back (the
    /// card's not waited for but once every [`RETRY_NS`]) or for a
    /// Delay_Req to a leader on this machine (`to_local_leader`).
    pub(crate) fn departure_time(
        &self,
        socket: &UdpSocket,
        keys: &mut TxKeys,
        key: u32,
        sent_ns: i64,
        to_local_leader: bool,
    ) -> DepartureTime {
        let fallen = self.fallen_back.load(Ordering::Relaxed);
        if fallen && !self.probe_due.swap(false, Ordering::Relaxed) {
            // The kernel's stamp alone.
            let stamps = self.wait_stamp(socket, keys, key, false);
            return DepartureTime::Software(stamps.software_ns);
        }
        let stamps = self.wait_stamp(socket, keys, key, true);
        if fallen {
            self.tx_probe_ok
                .store(stamps.hardware_ns.is_some(), Ordering::Relaxed);
            return DepartureTime::Software(stamps.software_ns);
        }
        if to_local_leader {
            self.tx_local_software.fetch_add(1, Ordering::Relaxed);
            return DepartureTime::Software(stamps.software_ns);
        }
        let Some(raw) = stamps.hardware_ns else {
            self.tx_missed.fetch_add(1, Ordering::Relaxed);
            if self.tx_in_a_row.fetch_add(1, Ordering::Relaxed) + 1 >= HEAL_AFTER {
                self.tx_in_a_row.store(0, Ordering::Relaxed);
                self.departures_failed();
            }
            return DepartureTime::Missed(stamps.software_ns);
        };
        self.tx_in_a_row.store(0, Ordering::Relaxed);
        self.tx_run.clear();
        match self.convert(raw, sent_ns) {
            Ok(Some(local)) => {
                self.tx_stamped.fetch_add(1, Ordering::Relaxed);
                DepartureTime::Card(local)
            }
            _ => DepartureTime::Missed(stamps.software_ns),
        }
    }

    /// The stamps of departure `key`: the card's, with the kernel's that
    /// came before it, or with `card` false the kernel's alone.
    #[cfg(target_os = "linux")]
    fn wait_stamp(&self, socket: &UdpSocket, keys: &mut TxKeys, key: u32, card: bool) -> Stamps {
        let timeout = if card {
            TX_STAMP_TIMEOUT
        } else {
            KERNEL_STAMP_TIMEOUT
        };
        let deadline = std::time::Instant::now() + timeout;
        #[cfg(all(feature = "test-hooks", target_os = "linux"))]
        if let Some(pretend) = &self.pretend {
            // The kernel's stamp waited for, so that none is left behind.
            let stamps = gather(keys, key, false, || {
                super::linux::tx_stamp(socket, KERNEL_STAMP_TIMEOUT)
                    .ok()
                    .flatten()
            });
            return Stamps {
                hardware_ns: card.then(|| pretend.now()),
                ..stamps
            };
        }
        gather(keys, key, card, || {
            let left = deadline.saturating_duration_since(std::time::Instant::now());
            super::linux::tx_stamp(socket, left).ok().flatten()
        })
    }

    #[cfg(not(target_os = "linux"))]
    fn wait_stamp(&self, _socket: &UdpSocket, keys: &mut TxKeys, key: u32, _card: bool) -> Stamps {
        keys.give_up(key);
        Stamps::default()
    }

    /// Reads and discards the departures' stamps waiting on `socket`.
    pub(crate) fn drain(&self, socket: &UdpSocket, keys: &mut TxKeys) {
        #[cfg(target_os = "linux")]
        while let Ok(Some(stamp)) = super::linux::tx_stamp(socket, std::time::Duration::ZERO) {
            keys.stamped(stamp.key);
        }
        #[cfg(not(target_os = "linux"))]
        let _ = (socket, keys);
    }

    /// A Sync measured by the clock, if it arrived with the card's stamp since
    /// the last step: when steering, the card's clock is set by the time given,
    /// which many Syncs made, and judged by what this one says.
    pub(crate) fn measured(&self, measurement: SyncMeasurement) {
        let Some(steering) = &self.servo else {
            return;
        };
        let Some(delay) = measurement.path_delay_ns else {
            return;
        };
        let raw = recover(&self.arrivals)
            .iter()
            .rev()
            .find(|&&(local, _)| local == measurement.rx_local_ns)
            .map(|&(_, raw)| raw);
        let Some(raw) = raw else {
            return;
        };
        let now_ns = measurement.rx_local_ns;
        // The card's clock less the leader's time at the arrival, by this Sync.
        let by_this = raw
            .saturating_sub(measurement.origin_ns)
            .saturating_sub(delay)
            .max(-i64::MAX);
        let apart = match measurement.from_followed_ns {
            Some(ns) => ns.unsigned_abs() > FOLLOWED_NS as u64,
            None => by_this.unsigned_abs() > APART_NS as u64,
        };
        let trusted = measurement.sure && measurement.from_followed_ns.is_some() && !apart;
        let mut steering = recover(steering);
        let (follows, long) = steering.follows(trusted, now_ns);
        // From the time followed, or, while the time given is slewed to that,
        // from the one given: the one that the card is nearer to. It slews with
        // the time given, and never away from the leader.
        let left = measurement.slew_left_ns;
        let (offset, there) = match measurement.given.filter(|_| follows) {
            Some(given) => {
                let from_given = raw.saturating_sub(given.ptp_ns(now_ns)).max(-i64::MAX);
                let from_followed = from_given.saturating_add(left).max(-i64::MAX);
                match from_followed.unsigned_abs() <= from_given.unsigned_abs() {
                    true => (Some(from_followed), true),
                    false => (Some(from_given), left.unsigned_abs() <= AGREE_NS as u64),
                }
            }
            None => (None, left.unsigned_abs() <= AGREE_NS as u64),
        };
        if apart {
            self.passed_over_ns.store(now_ns, Ordering::Relaxed);
        } else {
            self.offset_ns
                .store(offset.unwrap_or(by_this), Ordering::Relaxed);
            self.measured_ns.store(now_ns, Ordering::Relaxed);
        }
        steering.apart = match apart {
            true => steering.apart.saturating_add(1),
            false => 0,
        };
        let judged = steering.since_no_time && steering.apart < HELD_COUNT;
        let servo = &mut steering.servo;
        let steer = match offset {
            Some(offset) => servo.sample(offset, now_ns),
            None => servo.coast(now_ns),
        };
        // Many Syncs in a row that are far off say that the clock is not held.
        // One that the time followed gives the lie to does not start the count
        // for a clock that is not held yet: a forger's would keep it from ever
        // being called so.
        let stepped = matches!(steer, Steer::Step { .. });
        let held = self.held.load(Ordering::Relaxed);
        if stepped || !apart || measurement.from_followed_ns.is_none() || held {
            self.judge_held(by_this, stepped);
        }
        let applied = match steer {
            Steer::Hold => Ok(()),
            Steer::Frequency(ppb) => self.clock.set_frequency_ppb(ppb),
            Steer::Step {
                by_ns,
                frequency_ppb,
            } => self.step(by_ns, frequency_ppb),
        };
        if applied.is_err() {
            self.steer_errors.fetch_add(1, Ordering::Relaxed);
            servo.reset();
            self.held.store(false, Ordering::Relaxed);
        }
        // Locked to the leader's time, not to one still on its way there from
        // the leader before (a slew).
        let locked = judged && servo.locked() && measurement.sure && !long && there;
        self.servo_locked.store(locked, Ordering::Relaxed);
        self.frequency_bits
            .store(servo.frequency_ppb().to_bits(), Ordering::Relaxed);
    }

    /// The clock gives no time to steer to now (no leader, another one, a jump
    /// being measured): the card's clock runs on, called neither locked nor held.
    pub(crate) fn no_time(&self) {
        if let Some(steering) = &self.servo {
            recover(steering).since_no_time = false;
            self.servo_locked.store(false, Ordering::Relaxed);
            self.held.store(false, Ordering::Relaxed);
            self.held_against.store(0, Ordering::Relaxed);
        }
    }

    /// Whether the card's clock is held, by one more Sync that found it
    /// `offset_ns` off. Called with the servo's lock held.
    fn judge_held(&self, offset_ns: i64, stepped: bool) {
        let held = self.held.load(Ordering::Relaxed);
        let against = (offset_ns.unsigned_abs() <= HELD_WITHIN_NS as u64) != held;
        let count = match against {
            true => self.held_against.load(Ordering::Relaxed) + 1,
            false => 0,
        };
        let turns = count >= HELD_COUNT;
        self.held_against
            .store(if turns || stepped { 0 } else { count }, Ordering::Relaxed);
        if stepped {
            self.held.store(false, Ordering::Relaxed);
        } else if turns {
            self.held.store(!held, Ordering::Relaxed);
        }
    }

    /// The media clock: the card's clock, when it is steered, locked, and
    /// agrees with the time `followed` at local time `now_ns` within
    /// [`AGREE_NS`]; otherwise `followed`.
    pub(crate) fn media_model(
        &self,
        followed: Option<ClockModel>,
        now_ns: i64,
    ) -> Option<ClockModel> {
        let card = (self.servo.is_some()
            && self.servo_locked.load(Ordering::Relaxed)
            && !self.fallen_back.load(Ordering::Relaxed))
        .then(|| recover(&self.map).model())
        .flatten();
        let chosen = match (followed, card) {
            (Some(followed), Some(card))
                if (card.ptp_ns(now_ns) - followed.ptp_ns(now_ns)).abs() <= AGREE_NS =>
            {
                Some(card)
            }
            _ => None,
        };
        self.media_from_card
            .store(chosen.is_some(), Ordering::Relaxed);
        chosen.or(followed)
    }

    /// From the timer thread, eight times a second: a reading of the
    /// card's clock for the media clock when steering, and while fallen
    /// back, every [`RETRY_NS`], the card's setting read and set again and
    /// a departure's stamp tried.
    pub(crate) fn refresh(&self, now_ns: i64) {
        if self.servo.is_some() {
            self.read_card();
        }
        if self.fallen_back.load(Ordering::Relaxed)
            && now_ns.saturating_sub(self.last_retry_ns.load(Ordering::Relaxed)) >= RETRY_NS
        {
            self.last_retry_ns.store(now_ns, Ordering::Relaxed);
            self.heal(false);
            self.probe_due.store(true, Ordering::Relaxed);
        }
    }

    /// What the card does now.
    pub(crate) fn status(&self) -> HardwareStatus {
        self.status_at(crate::net::local_now_ns())
    }

    /// What the card does, at local time `now_ns`.
    pub(crate) fn status_at(&self, now_ns: i64) -> HardwareStatus {
        let some = |ns: &AtomicI64| Some(ns.load(Ordering::Relaxed)).filter(|&ns| ns != i64::MIN);
        let age = |ns: &AtomicI64| some(ns).map(|at| now_ns.saturating_sub(at).max(0));
        let measured_age_ns = age(&self.measured_ns);
        let fresh = measured_age_ns.is_some_and(|age| age < HELD_NS);
        let fallen_back = self.fallen_back.load(Ordering::Relaxed);
        let failing = self.clock_failing.load(Ordering::Relaxed)
            || self.tx_run.failing.load(Ordering::Relaxed)
            || self.streaks.iter().any(|streak| recover(streak).failing);
        HardwareStatus {
            phc_index: self.phc_index,
            rx_filter: self.rx_filter.load(Ordering::Relaxed),
            one_step_capable: self.one_step_capable,
            rx_unstamped: self.rx_unstamped.load(Ordering::Relaxed),
            rx_local_software: self.rx_local_software.load(Ordering::Relaxed),
            tx_stamped: self.tx_stamped.load(Ordering::Relaxed),
            tx_missed: self.tx_missed.load(Ordering::Relaxed),
            tx_local_software: self.tx_local_software.load(Ordering::Relaxed),
            across_step: self.across_step.load(Ordering::Relaxed),
            heals: self.heals.load(Ordering::Relaxed),
            fallen_back,
            fallbacks: self.fallbacks.load(Ordering::Relaxed),
            failing,
            why: recover(&self.why).filter(|_| fallen_back || failing),
            delay_reqs: recover(&self.delay_reqs).filter(|_| !fallen_back && !failing),
            setting_unreadable: self.setting_unreadable.load(Ordering::Relaxed),
            steering: self.servo.is_some(),
            servo_locked: self.servo_locked.load(Ordering::Relaxed) && fresh,
            held: self.held.load(Ordering::Relaxed) && fresh,
            measured_age_ns,
            passed_over_age_ns: age(&self.passed_over_ns),
            offset_ns: some(&self.offset_ns),
            frequency_ppb: f64::from_bits(self.frequency_bits.load(Ordering::Relaxed)),
            steps: self.steps.load(Ordering::Relaxed),
            last_step_ns: some(&self.last_step_ns),
            steer_errors: self.steer_errors.load(Ordering::Relaxed),
            cross_window_ns: self.cross_window_ns.load(Ordering::Relaxed),
            media_from_card: self.media_from_card.load(Ordering::Relaxed),
        }
    }
}

/// The card of a Linux interface, by name.
#[cfg(target_os = "linux")]
struct LinuxCard(String);

#[cfg(target_os = "linux")]
impl CardControl for LinuxCard {
    fn setting(&self) -> std::io::Result<CardSetting> {
        super::linux::card_setting(&self.0)
    }
    fn set(&self, setting: CardSetting) -> std::io::Result<CardSetting> {
        super::linux::set_card(&self.0, setting)
    }
}

/// The card of the interface `name`.
#[cfg(target_os = "linux")]
pub(crate) fn linux_card(name: &str) -> Box<dyn CardControl> {
    Box::new(LinuxCard(name.to_string()))
}

/// Sets up hardware stamps for a service on the interface holding
/// `interface`, on its `event` socket, as `request` asks: the hardware
/// path, or why not ([`Refusal`]). `serving`: the clock may serve, so
/// Delay_Reqs must be stamped too. `steer`: steer the card's clock.
#[cfg(target_os = "linux")]
pub(crate) fn start(
    interface: std::net::Ipv4Addr,
    event: &UdpSocket,
    request: HardwareTimestamps,
    serving: bool,
    steer: bool,
) -> Result<Hardware, Refusal> {
    use super::linux;
    if request == HardwareTimestamps::Off {
        return Err(Refusal::Off);
    }
    let errno = |error: std::io::Error| error.raw_os_error();
    #[cfg(all(feature = "test-hooks", target_os = "linux"))]
    if let Some(card) = super::pretend::card() {
        return card.start(event, request, serving, steer);
    }
    let name = linux::interface_name(interface).ok_or(Refusal::NoCapabilities(None))?;
    let caps = linux::capabilities(&name).map_err(|e| Refusal::NoCapabilities(errno(e)))?;
    // (A card without a clock is refused before anything is set.)
    let phc_index = caps.phc_index.unwrap_or(u32::MAX);
    let control = std::sync::Arc::new(LinuxCard(name.clone()));
    let cards = super::keep::OURS.clone();
    set_up(
        caps,
        Keep::on(cards, &name, phc_index, control, super::keep::users),
        request,
        serving,
        steer,
        |index| linux::Phc::open(index, steer).map(|phc| Box::new(phc) as Box<dyn StampClock>),
        || linux::enable_timestamping(event, true),
    )
}

/// [`start`]'s order, for any card: everything that can refuse is asked
/// first (the plan from the card's capabilities and setting, its clock
/// opened and read, the socket's option); the card's setting, which is the
/// whole card's, is changed last, so that a refusal never leaves the card
/// changed. A filter that the driver refuses, or answers with one that does
/// not cover what is timed, is passed over for the next.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(crate) fn set_up(
    mut caps: Capabilities,
    card: Keep,
    request: HardwareTimestamps,
    serving: bool,
    steer: bool,
    open_clock: impl FnOnce(u32) -> std::io::Result<Box<dyn StampClock>>,
    enable_socket: impl FnOnce() -> std::io::Result<()>,
) -> Result<Hardware, Refusal> {
    let errno = |error: std::io::Error| error.raw_os_error();
    // A card with nothing to offer is said to be so, whatever its setting.
    if !caps.hardware() {
        return Err(Refusal::NotOffered);
    }
    // A setting that cannot be read may be another program's: never
    // written over unseen.
    let read = || {
        card.setting()
            .map_err(|e| Refusal::SettingUnreadable(errno(e)))
    };
    // What gave the stamps earlier in this run, where "all" did not.
    if let Some(worked) = card.worked() {
        let events = [
            super::FILTER_ALL,
            super::FILTER_PTP_V2_EVENT,
            super::FILTER_PTP_V2_L4_EVENT,
        ];
        for filter in events.into_iter().filter(|&filter| filter != worked) {
            caps.rx_filters &= !(1 << filter);
        }
    }
    let mut current = read()?;
    let mut plan = super::plan(caps, Some(current), serving)?;
    let clock = open_clock(plan.phc_index).map_err(|e| Refusal::ClockUnreadable(errno(e)))?;
    enable_socket().map_err(|e| Refusal::DriverRefused(errno(e)))?;
    let rx_filter = loop {
        let Some(setting) = plan.set else {
            break plan.rx_filter;
        };
        let refused = match card.set(current, setting) {
            Ok(given) => match super::accept_reply(given, serving) {
                Ok(filter) => break filter,
                Err(why) => why,
            },
            Err(error) if error.raw_os_error() == Some(libc_eperm()) => {
                return Err(Refusal::NotPermitted)
            }
            Err(error) => Refusal::DriverRefused(errno(error)),
        };
        if !caps.supports_filter(setting.rx_filter) {
            return Err(refused);
        }
        caps.rx_filters &= !(1 << setting.rx_filter);
        current = read()?;
        plan = super::plan(caps, Some(current), serving).map_err(|_| refused)?;
    };
    Ok(Hardware::new(
        clock,
        Setup {
            card,
            caps,
            phc_index: plan.phc_index,
            rx_filter,
            one_step_capable: plan.one_step_capable,
            serving,
            required: request == HardwareTimestamps::Required,
            steer,
        },
    ))
}

/// `EPERM`, the same number on every system this builds for.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
const fn libc_eperm() -> i32 {
    1
}

#[cfg(not(target_os = "linux"))]
pub(crate) fn start(
    _interface: std::net::Ipv4Addr,
    _event: &UdpSocket,
    request: HardwareTimestamps,
    _serving: bool,
    _steer: bool,
) -> Result<Hardware, Refusal> {
    Err(if request == HardwareTimestamps::Off {
        Refusal::Off
    } else {
        Refusal::NotOnThisSystem
    })
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::timestamping::keep::Cards;
    use crate::timestamping::CrossStamp;
    use std::sync::Arc;

    /// A card's clock that runs `rate` fast against the local clock, from
    /// `offset_ns` ahead, read at local times a test sets; steering moves
    /// it as a card's would.
    pub(crate) struct FakeCard {
        pub state: Arc<Mutex<FakeState>>,
    }

    #[derive(Debug, Default)]
    pub(crate) struct FakeState {
        pub now_local: i64,
        /// The card's time at local 0, and its rate (fraction) with no
        /// adjustment.
        pub offset_ns: f64,
        pub rate: f64,
        pub adjust_ppb: f64,
        pub steps: Vec<i64>,
        /// Local time that passes with each reading (0: none).
        pub tick_ns: i64,
        /// The error its readings give, if they give one.
        pub unreadable: Option<i32>,
        /// It takes its rate in steps of this, ppb (0: any).
        pub rate_step_ppb: f64,
        /// How long a reading takes, ns: it is off by up to half of that.
        pub reading_ns: i64,
        pub readings: u64,
    }

    impl FakeState {
        pub fn phc(&self, local: i64) -> i64 {
            (self.offset_ns + local as f64 * (1.0 + self.rate + self.adjust_ppb * 1e-9)).round()
                as i64
        }
    }

    impl StampClock for FakeCard {
        fn cross_stamp(&self) -> std::io::Result<CrossStamp> {
            let mut state = recover(&self.state);
            if let Some(errno) = state.unreadable {
                return Err(std::io::Error::from_raw_os_error(errno));
            }
            state.now_local += state.tick_ns;
            state.readings += 1;
            let part = state.readings.wrapping_mul(0x9e37_79b9_7f4a_7c15) >> 32;
            let off =
                ((state.reading_ns as i128 * part as i128) >> 32) as i64 - state.reading_ns / 2;
            Ok(CrossStamp {
                phc_ns: state.phc(state.now_local + off),
                local_ns: state.now_local,
                window_ns: state.reading_ns,
            })
        }
        fn frequency_ppb(&self) -> std::io::Result<f64> {
            Ok(recover(&self.state).adjust_ppb)
        }
        fn set_frequency_ppb(&self, ppb: f64) -> std::io::Result<()> {
            let mut state = recover(&self.state);
            // Keep the time continuous at now.
            let now = state.now_local;
            let before = state.phc(now) as f64;
            state.adjust_ppb = match state.rate_step_ppb {
                step if step > 0.0 => (ppb / step).round() * step,
                _ => ppb,
            };
            let after = state.phc(now) as f64;
            state.offset_ns += before - after;
            Ok(())
        }
        fn step_ns(&self, by_ns: i64) -> std::io::Result<()> {
            let mut state = recover(&self.state);
            state.offset_ns += by_ns as f64;
            state.steps.push(by_ns);
            Ok(())
        }
        fn max_frequency_ppb(&self) -> f64 {
            1_000_000.0
        }
    }

    /// A Sync that says `says_ns` of its arrival at `local`, where the time
    /// followed, sure of itself, says `followed_ns`.
    fn heard(local: i64, says_ns: i64, followed_ns: i64) -> SyncMeasurement {
        SyncMeasurement {
            rx_local_ns: local,
            origin_ns: says_ns,
            path_delay_ns: Some(0),
            from_followed_ns: Some(says_ns.saturating_sub(followed_ns)),
            given: Some(ClockModel::fixed(local, followed_ns)),
            slew_left_ns: 0,
            sure: true,
        }
    }

    /// A card's stamping setting that another program may change.
    #[derive(Clone, Default)]
    pub(crate) struct FakeControl {
        pub setting: Arc<Mutex<Option<CardSetting>>>,
        pub sets: Arc<Mutex<Vec<CardSetting>>>,
        pub refuse: bool,
        /// A filter the driver does not take (ERANGE).
        pub refuses: Option<u32>,
        /// What the driver sets whatever it is asked, but for "off".
        pub gives: Option<CardSetting>,
        /// What the driver answers a setting with, where that is not what it
        /// then reads back.
        pub replies: Option<CardSetting>,
    }

    impl FakeControl {
        /// A card whose stamping is off, readable.
        pub fn off() -> FakeControl {
            let control = FakeControl::default();
            *recover(&control.setting) = Some(CardSetting {
                tx_type: super::super::TX_OFF,
                rx_filter: super::super::FILTER_NONE,
            });
            control
        }
    }

    impl CardControl for FakeControl {
        fn setting(&self) -> std::io::Result<CardSetting> {
            recover(&self.setting)
                .ok_or_else(|| std::io::Error::from(std::io::ErrorKind::Unsupported))
        }
        fn set(&self, setting: CardSetting) -> std::io::Result<CardSetting> {
            if self.refuse {
                return Err(std::io::Error::from_raw_os_error(1));
            }
            if self.refuses == Some(setting.rx_filter) {
                return Err(std::io::Error::from_raw_os_error(34));
            }
            recover(&self.sets).push(setting);
            let off = setting.tx_type == super::super::TX_OFF;
            let setting = self.gives.filter(|_| !off).unwrap_or(setting);
            *recover(&self.setting) = Some(setting);
            Ok(self.replies.filter(|_| !off).unwrap_or(setting))
        }
    }

    /// A hold on the fake card, which nobody else uses.
    pub(crate) fn hold(control: &FakeControl) -> Keep {
        let nobody = || Some(std::collections::BTreeSet::new());
        Keep::on(Arc::default(), "fake", 0, Arc::new(control.clone()), nobody)
    }

    pub(crate) fn caps() -> Capabilities {
        use super::super::*;
        Capabilities {
            so_timestamping: SOF_TX_HARDWARE | SOF_RX_HARDWARE | SOF_RAW_HARDWARE,
            phc_index: Some(0),
            tx_types: 1 << TX_OFF | 1 << TX_ON,
            rx_filters: 1 << FILTER_ALL | 1 << FILTER_PTP_V2_L4_EVENT | 1 << FILTER_PTP_V2_EVENT,
        }
    }

    fn with(
        offset_ns: f64,
        rate: f64,
        steer: bool,
        rx_filter: u32,
        required: bool,
        control: FakeControl,
    ) -> (Hardware, Arc<Mutex<FakeState>>) {
        let state = Arc::new(Mutex::new(FakeState {
            offset_ns,
            rate,
            ..FakeState::default()
        }));
        let hardware = Hardware::new(
            Box::new(FakeCard {
                state: state.clone(),
            }),
            Setup {
                card: hold(&control),
                caps: caps(),
                phc_index: 0,
                rx_filter,
                one_step_capable: false,
                serving: true,
                required,
                steer,
            },
        );
        hardware.set_local_addresses(vec![Ipv4Addr::new(192, 0, 2, 10)]);
        (hardware, state)
    }

    pub(crate) fn card(
        offset_ns: f64,
        rate: f64,
        steer: bool,
    ) -> (Hardware, Arc<Mutex<FakeState>>) {
        with(
            offset_ns,
            rate,
            steer,
            super::super::FILTER_PTP_V2_L4_EVENT,
            false,
            FakeControl::default(),
        )
    }

    /// An event message of type `kind` from the port identity ending
    /// `last`.
    fn message(kind: u8, last: u8) -> Vec<u8> {
        let mut bytes = vec![0u8; 44];
        bytes[0] = kind;
        bytes[29] = last;
        bytes
    }

    const OTHER: Option<Ipv4Addr> = Some(Ipv4Addr::new(192, 0, 2, 99));
    const LOCAL: Option<Ipv4Addr> = Some(Ipv4Addr::new(192, 0, 2, 10));

    /// Feeds an arrival stamped by the card `stamped` or not, at local
    /// time `at`, read 100 µs later.
    fn arrive(
        hardware: &Hardware,
        state: &Arc<Mutex<FakeState>>,
        at: i64,
        stamped: bool,
        source: Option<Ipv4Addr>,
    ) -> ArrivalTime {
        let raw = recover(state).phc(at);
        recover(state).now_local = at + 100_000;
        hardware.arrival_time(
            &message(0, 1),
            stamped.then_some(raw),
            at + 50_000,
            source,
            false,
            || true,
        )
    }

    #[test]
    fn a_card_stamp_is_brought_onto_the_local_clock() {
        let (hardware, state) = card(5e14, 40e-6, false);
        for n in 1..=30i64 {
            let arrival = n * 125_000_000;
            let raw = recover(&state).phc(arrival);
            // Read 200 µs after the arrival.
            recover(&state).now_local = arrival + 200_000;
            let ArrivalTime::At(local) =
                hardware.arrival_time(&message(0, 1), Some(raw), arrival, OTHER, false, || true)
            else {
                panic!("dropped");
            };
            // Before the rate is measured (1 s), off by the rate over the
            // stamp's age: 40 ppm of 200 µs, 8 ns.
            let bound = if n > 9 { 2 } else { 10 };
            assert!((local - arrival).abs() <= bound, "{n}: {}", local - arrival);
        }
        assert!(!hardware.status().steering);
    }

    #[test]
    fn steered_the_card_comes_to_the_leader_and_gives_the_media_clock() {
        // The leader's time is local time plus 1e18 exactly; the card starts
        // 3 ms behind it and runs 25 ppm fast. Path delay 50 µs.
        let leader = |local: i64| 1_000_000_000_000_000 + local;
        let (hardware, state) = card(1e15 - 3e6, 25e-6, true);
        let delay = 50_000;
        for n in 1..=400i64 {
            let arrival = n * 125_000_000;
            let raw = recover(&state).phc(arrival);
            recover(&state).now_local = arrival + 100_000;
            let ArrivalTime::At(local) = hardware.arrival_time(
                &message(0, 1),
                Some(raw),
                arrival + 50_000,
                OTHER,
                false,
                || true,
            ) else {
                continue;
            };
            hardware.measured(SyncMeasurement {
                origin_ns: leader(arrival) - delay,
                path_delay_ns: Some(delay),
                ..heard(local, leader(arrival), leader(arrival))
            });
        }
        let last = 400 * 125_000_000;
        let status = hardware.status_at(last + 1_000);
        assert!(status.servo_locked, "{status:?}");
        assert!(status.offset_ns.unwrap().abs() < 100, "{status:?}");
        let steps = recover(&state).steps.clone();
        assert_eq!(status.last_step_ns, steps.last().copied());
        assert_eq!(steps.len(), 1);
        // No Sync any more: held for as long as one may take to come, and
        // then the card's clock runs on alone, whatever the servo last said.
        assert!(hardware.status_at(last + HELD_NS - 1).servo_locked);
        let alone = hardware.status_at(last + HELD_NS + 1);
        assert!(!alone.servo_locked && !alone.held, "{alone:?}");
        assert_eq!(alone.measured_age_ns, Some(HELD_NS + 1));
        assert!((status.frequency_ppb + 25_000.0).abs() < 100.0);
        let now = recover(&state).now_local;
        let followed = ClockModel::fixed(now, leader(now));
        let media = hardware.media_model(Some(followed), now).unwrap();
        assert!(hardware.status().media_from_card);
        assert!((media.ptp_ns(now) - leader(now)).abs() < 1_000);
        // A followed time that disagrees (a step held back, a new leader)
        // is given as it is.
        let other = ClockModel::fixed(now, leader(now) + 1_000_000);
        assert_eq!(hardware.media_model(Some(other), now), Some(other));
        assert!(!hardware.status().media_from_card);
        assert_eq!(hardware.media_model(None, now), None);
    }

    /// A switch that scatters Syncs by some microseconds keeps the card neither
    /// from being held nor from its lock. One wild Sync changes nothing, and a
    /// leader that jumps does: once the time followed has.
    #[test]
    fn a_scattered_leader_holds_the_card_and_one_that_jumps_does_not() {
        let (hardware, state) = card(1e15, 5e-6, true);
        let mut t = 0;
        let mut sync = |extra: i64, followed: i64| {
            t += 125_000_000;
            if let ArrivalTime::At(local) = arrive(&hardware, &state, t, true, OTHER) {
                let leader = 1_000_000_000_000_000 + t;
                hardware.measured(heard(local, leader + extra, leader + followed));
            }
            hardware.status_at(t)
        };
        let scatter = |n: i64| if n % 2 == 0 { 6_000 } else { -6_000 };
        for n in 0..80 {
            sync(scatter(n), 0);
        }
        let status = sync(scatter(0), 0);
        assert!(status.held && status.servo_locked, "{status:?}");
        assert!(sync(300_000, 0).held);
        for n in 0..20 {
            assert!(sync(scatter(n), 0).held, "{n}");
        }
        for _ in 0..12 {
            let status = sync(5_000_000, 0);
            assert_eq!(status.steps, 0, "{status:?}");
        }
        let status = sync(5_000_000, 5_000_000);
        assert!(!status.held && !status.servo_locked, "{status:?}");
        assert_eq!(status.last_step_ns.map(|by| by / 1_000_000), Some(5));
        let again = (0..40).position(|n| sync(5_000_000 + scatter(n), 5_000_000).held);
        assert!(again.is_some_and(|n| n < 20), "{again:?}");
    }

    /// Nobody can say what the time is for as long as the Syncs of a burst are in
    /// it: the card goes on at the rate it had. For longer, and it follows the
    /// time given like everything else, by rate, and is not called locked.
    #[test]
    fn a_time_that_is_not_sure_moves_the_card_by_nothing_for_40_s() {
        let (hardware, state) = card(1e15, 5e-6, true);
        let mut t = 0;
        let mut sync = |given_off: i64, sure: bool| {
            t += 125_000_000;
            if let ArrivalTime::At(local) = arrive(&hardware, &state, t, true, OTHER) {
                let leader = 1_000_000_000_000_000 + t;
                hardware.measured(SyncMeasurement {
                    from_followed_ns: None,
                    given: Some(ClockModel::fixed(local, leader + given_off)),
                    sure,
                    ..heard(local, leader, leader)
                });
            }
            (
                hardware.status_at(t),
                recover(&state).phc(t) - 1_000_000_000_000_000 - t,
            )
        };
        // Untrusted from the start: not even begun.
        for _ in 0..8 * 40 {
            assert_eq!(sync(5_000_000, false).0.steps, 0);
        }
        assert_eq!(sync(5_000_000, false).0.frequency_ppb, 0.0);
        for _ in 0..80 {
            sync(0, true);
        }
        let (status, off) = sync(0, true);
        assert!(!status.servo_locked, "{status:?}");
        assert!(status.held && off.abs() < 1_000, "{off} {status:?}");
    }

    /// The reviewer's attacks of 2026-12-28: one Sync under the leader's name,
    /// 5 s ahead, set the card's clock there and back; one a second, 2 ms
    /// ahead, twice a second. Single ones, forged or late, move it by nothing.
    #[test]
    fn one_forged_or_late_sync_moves_the_card_by_nothing() {
        let (hardware, state) = card(1e15, 5e-6, true);
        let mut t = 0;
        let mut sync = |extra: i64| {
            t += 125_000_000;
            if let ArrivalTime::At(local) = arrive(&hardware, &state, t, true, OTHER) {
                let leader = 1_000_000_000_000_000 + t;
                hardware.measured(heard(local, leader.saturating_add(extra), leader));
            }
            hardware.status_at(t)
        };
        // The very first may be the forged one: it does not set the clock, nor
        // its rate.
        sync(5_000_000_000);
        for _ in 0..80 {
            sync(0);
        }
        let status = sync(0);
        assert!(status.held && status.servo_locked, "{status:?}");
        assert!(status.steps <= 1, "{status:?}");
        assert!((status.frequency_ppb + 5_000.0).abs() < 100.0, "{status:?}");
        let before = (status.steps, status.frequency_ppb);
        for extra in [5_000_000_000, 2_000_000, -2_000_000, 900_000, i64::MIN / 2] {
            for _ in 0..15 {
                let status = sync(extra);
                assert!(status.held && status.servo_locked, "{extra}: {status:?}");
                for _ in 0..7 {
                    let status = sync(0);
                    assert!(status.held && status.servo_locked, "{extra}: {status:?}");
                    assert!(status.offset_ns.unwrap().abs() < 100, "{status:?}");
                    let rate = (status.frequency_ppb - before.1).abs();
                    assert!(rate < 100.0, "{extra}: {status:?}");
                }
            }
        }
        assert_eq!(hardware.status().steps, before.0);
    }

    /// One false Sync a second beside a leader of one a second: the card is set
    /// all the same, by the time followed. The false ones move it by nothing;
    /// nor does anything while the time followed is not to be trusted.
    #[test]
    fn a_forger_does_not_hold_a_leader_of_slow_syncs_off() {
        for (followed, sets) in [(false, false), (true, true)] {
            let (hardware, state) = card(1e15 - 5e9, 5e-6, true);
            let mut now = 0;
            for n in 0..70 {
                now += 500_000_000;
                let extra = if n % 2 == 0 { 7_000_000 } else { 0 };
                if let ArrivalTime::At(local) = arrive(&hardware, &state, now, true, OTHER) {
                    let leader = 1_000_000_000_000_000 + now;
                    hardware.measured(SyncMeasurement {
                        from_followed_ns: followed.then_some(extra),
                        ..heard(local, leader + extra, leader)
                    });
                }
            }
            let status = hardware.status_at(now);
            assert_eq!(status.steps, u64::from(sets), "{status:?}");
            assert!(status
                .passed_over_age_ns
                .is_some_and(|age| age <= 500_000_000));
            if sets {
                assert!(status.held && status.offset_ns.unwrap().abs() < 1_000);
            }
        }
    }

    /// A leader whose rate jumps is followed as the time followed follows it.
    #[test]
    fn a_leader_that_runs_faster_from_now_on_is_followed() {
        for ppm in [20.0, 100.0, 400.0] {
            let (hardware, state) = card(1e15, 5e-6, true);
            let (mut t, mut leader) = (0, 1_000_000_000_000_000_f64);
            let mut sync = |ppm: f64| {
                t += 125_000_000;
                leader += 125_000_000.0 * (1.0 + ppm * 1e-6);
                if let ArrivalTime::At(local) = arrive(&hardware, &state, t, true, OTHER) {
                    let leader = leader.round() as i64;
                    hardware.measured(heard(local, leader, leader));
                }
                hardware.status_at(t)
            };
            for _ in 0..80 {
                sync(0.0);
            }
            assert!(sync(0.0).held);
            let after: Vec<bool> = (0..400).map(|_| sync(ppm).held).collect();
            let since = after.iter().rposition(|held| !held).map_or(0, |n| n + 1);
            assert!(since < 150, "{ppm} ppm: {since} Syncs");
        }
    }

    /// Each step is there to be told, also when several came between two looks.
    #[test]
    fn every_step_is_told_with_where_it_went() {
        let (hardware, _) = card(1e15, 0.0, true);
        assert_eq!(hardware.steps_after(0), []);
        for by in 1..=3 {
            hardware.step(by * 1_000, 0.0).unwrap();
        }
        let steps = hardware.steps_after(1);
        let told: Vec<_> = steps.iter().map(|s| (s.number, s.by_ns)).collect();
        assert_eq!(told, [(2, 2_000), (3, 3_000)]);
        assert_eq!(steps[1].to_ns, Some(1_000_000_000_006_000));
        for _ in 0..100 {
            hardware.step(1, 0.0).unwrap();
        }
        assert_eq!(hardware.steps_after(3).len(), STEPS_KEPT);
        assert_eq!(hardware.steps_after(103), []);
    }

    #[test]
    fn without_steering_the_media_clock_is_the_followed_time() {
        let (hardware, _) = card(0.0, 0.0, false);
        let followed = ClockModel::fixed(0, 7);
        assert_eq!(hardware.media_model(Some(followed), 0), Some(followed));
        hardware.measured(heard(0, 0, 0));
        assert_eq!(hardware.status().offset_ns, None);
    }

    #[test]
    fn a_measurement_of_an_arrival_not_stamped_by_the_card_steers_nothing() {
        let (hardware, state) = card(0.0, 0.0, true);
        hardware.measured(heard(12345, 0, 0));
        assert_eq!(hardware.status().offset_ns, None);
        assert_eq!(recover(&state).adjust_ppb, 0.0);
    }

    #[test]
    fn messages_from_a_ptp_program_on_this_machine_are_timed_in_software() {
        let (hardware, state) = card(1e12, 0.0, false);
        // Heard back over loopback without the card's stamp: in software,
        // counted apart, and its source remembered as local.
        assert_eq!(
            arrive(&hardware, &state, 1_000_000, false, LOCAL),
            ArrivalTime::At(1_050_000)
        );
        let loopback = Some(Ipv4Addr::LOCALHOST);
        assert_eq!(
            arrive(&hardware, &state, 2_000_000, false, loopback),
            ArrivalTime::At(2_050_000)
        );
        // This clock's own, heard back: in software, not counted.
        assert_eq!(
            hardware.arrival_time(&message(0, 1), None, 7, OTHER, true, || true),
            ArrivalTime::At(7)
        );
        let status = hardware.status();
        assert_eq!((status.rx_local_software, status.rx_unstamped), (2, 0));
        let mut id = [0u8; 10];
        id[9] = 1;
        assert!(hardware.any_local_source(3_000_000));
        assert!(hardware.is_local_source(id, 3_000_000));
        assert!(!hardware.is_local_source(id, 3_000_000 + LOCAL_SOURCE_KEPT_NS));
        // From another machine without the card's stamp: not used, counted.
        assert_eq!(
            arrive(&hardware, &state, 4_000_000, false, OTHER),
            ArrivalTime::Drop
        );
        assert_eq!(hardware.status().rx_unstamped, 1);
    }

    #[test]
    fn a_message_the_filter_does_not_stamp_is_not_counted_unstamped() {
        let (hardware, _) = with(
            0.0,
            0.0,
            false,
            super::super::FILTER_PTP_V2_L4_SYNC,
            false,
            FakeControl::default(),
        );
        for n in 0..20 {
            // Delay_Reqs of other followers, which a Sync-only filter does
            // not stamp: in software (a follower does not use them).
            assert_eq!(
                hardware.arrival_time(&message(1, 2), None, n, OTHER, false, || true),
                ArrivalTime::At(n)
            );
        }
        let status = hardware.status();
        assert_eq!(
            (status.rx_unstamped, status.heals, status.fallen_back),
            (0, 0, false)
        );
    }

    #[test]
    fn a_card_set_off_by_another_program_is_set_again_and_otherwise_fallen_back_from() {
        use super::super::{FILTER_PTP_V2_L4_EVENT, TX_OFF, TX_ON};
        let control = FakeControl::default();
        *recover(&control.setting) = Some(CardSetting {
            tx_type: TX_ON,
            rx_filter: FILTER_PTP_V2_L4_EVENT,
        });
        let (hardware, state) = with(
            1e12,
            0.0,
            false,
            FILTER_PTP_V2_L4_EVENT,
            false,
            control.clone(),
        );
        let t = std::cell::Cell::new(0i64);
        let step = |stamped, hw: &Hardware| {
            t.set(t.get() + 125_000_000);
            arrive(hw, &state, t.get(), stamped, OTHER)
        };
        // Another program turns stamping off; eight unstamped Syncs later
        // the setting is read and set again.
        *recover(&control.setting) = Some(CardSetting {
            tx_type: TX_OFF,
            rx_filter: 0,
        });
        for _ in 0..HEAL_AFTER {
            assert_eq!(step(false, &hardware), ArrivalTime::Drop);
        }
        assert_eq!(hardware.status().heals, 1);
        assert_eq!(
            recover(&control.sets).last(),
            Some(&CardSetting {
                tx_type: TX_ON,
                rx_filter: super::super::FILTER_ALL
            })
        );
        // Stamped again: all well.
        assert!(matches!(step(true, &hardware), ArrivalTime::At(_)));
        // The card stops stamping for good: set again, then fallen back to
        // software stamps, said in the status.
        for _ in 0..2 * HEAL_AFTER {
            step(false, &hardware);
        }
        let status = hardware.status();
        assert!(status.fallen_back, "{status:?}");
        assert_eq!(
            (status.heals, status.fallbacks, status.failing),
            (2, 1, false)
        );
        // Fallen back, arrivals are timed in software whatever they carry.
        let at = t.get() + 125_000_000;
        recover(&state).now_local = at + 100_000;
        assert_eq!(
            hardware.arrival_time(&message(0, 1), None, at, OTHER, false, || true),
            ArrivalTime::At(at)
        );
        // The card stamps again: after eight in a row, back to its stamps.
        for _ in 0..REARM_AFTER - 1 {
            let ArrivalTime::At(_) = step(true, &hardware) else {
                panic!("dropped while fallen back");
            };
            assert!(hardware.status().fallen_back);
        }
        step(true, &hardware);
        assert!(!hardware.status().fallen_back);
    }

    #[test]
    fn required_never_falls_back_and_says_it_is_failing() {
        let control = FakeControl {
            refuse: true,
            ..FakeControl::off()
        };
        let (hardware, state) = with(
            1e12,
            0.0,
            false,
            super::super::FILTER_PTP_V2_L4_EVENT,
            true,
            control,
        );
        for n in 1..=(3 * HEAL_AFTER as i64) {
            assert_eq!(
                arrive(&hardware, &state, n * 125_000_000, false, OTHER),
                ArrivalTime::Drop
            );
        }
        let status = hardware.status();
        assert!(!status.fallen_back && status.failing, "{status:?}");
        assert_eq!(status.heals, 3);
        assert!(matches!(
            arrive(&hardware, &state, 100 * 125_000_000, true, OTHER),
            ArrivalTime::At(_)
        ));
        assert!(!hardware.status().failing);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn departures_whose_stamps_never_come_fall_back_and_are_probed() {
        // A socket that asked for no stamps: none ever come.
        let socket = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let (hardware, _) = card(0.0, 0.0, false);
        let mut keys = TxKeys::default();
        let mut times = Vec::new();
        for n in 0..2 * HEAL_AFTER {
            let key = keys.sent(1, n as u16, true);
            times.push(hardware.departure_time(&socket, &mut keys, key, 0, false));
        }
        assert!(times.iter().all(|t| *t == DepartureTime::Missed(None)));
        let status = hardware.status();
        assert!(status.fallen_back);
        assert_eq!(status.tx_missed, 2 * HEAL_AFTER as u64);
        // Fallen back: software stamps, not waited for.
        let key = keys.sent(1, 99, true);
        let started = std::time::Instant::now();
        assert_eq!(
            hardware.departure_time(&socket, &mut keys, key, 0, false),
            DepartureTime::Software(None)
        );
        assert!(started.elapsed() < TX_STAMP_TIMEOUT);
        // Fallen back for departures, stamped arrivals alone do not put the
        // hardware path back until a probe of a departure succeeds.
        hardware.tx_probe_ok.store(false, Ordering::Relaxed);
        for _ in 0..2 * REARM_AFTER {
            hardware.arrival_time(&message(0, 1), Some(1_000), 1_000, OTHER, false, || true);
        }
        assert!(hardware.status().fallen_back);
        // A Delay_Req to a leader on this machine: software, counted apart.
        hardware.rearm();
        let key = keys.sent(1, 100, true);
        assert_eq!(
            hardware.departure_time(&socket, &mut keys, key, 0, true),
            DepartureTime::Software(None)
        );
        assert_eq!(hardware.status().tx_local_software, 1);
    }

    #[test]
    fn a_step_says_unlocked_restarts_the_map_and_drops_stamps_taken_before_it() {
        let leader = |local: i64| 1_000_000_000_000_000 + local;
        let (hardware, state) = card(1e15, 0.0, true);
        let mut t = 0;
        for _ in 0..200 {
            t += 125_000_000;
            if let ArrivalTime::At(local) = arrive(&hardware, &state, t, true, OTHER) {
                hardware.measured(heard(local, leader(t), leader(t)));
            }
        }
        assert!(hardware.status_at(t).servo_locked);
        let epoch = hardware.epoch();
        // The leader steps 5 ms: some Syncs say so, and then the time followed.
        let jump = 5_000_000;
        for _ in 0..3 {
            t += 125_000_000;
            let ArrivalTime::At(local) = arrive(&hardware, &state, t, true, OTHER) else {
                panic!()
            };
            hardware.measured(heard(local, leader(t) + jump, leader(t)));
            assert_eq!(hardware.epoch(), epoch);
        }
        t += 125_000_000;
        let ArrivalTime::At(local) = arrive(&hardware, &state, t, true, OTHER) else {
            panic!()
        };
        // A second Sync arrived (stamped) before the step, read after it.
        let early = recover(&state).phc(t + 10);
        hardware.measured(heard(local, leader(t) + jump, leader(t) + jump));
        let status = hardware.status();
        assert_eq!(hardware.epoch(), epoch + 1);
        assert_eq!(status.steps, epoch + 1);
        assert!(!status.servo_locked, "{status:?}");
        assert!(status.frequency_ppb.abs() < 100.0);
        // Its software arrival (before the step's end): dropped.
        assert_eq!(
            hardware.arrival_time(&message(0, 1), Some(early), t, OTHER, false, || true),
            ArrivalTime::Drop
        );
        assert_eq!(hardware.status().across_step, 1);
        // The arrivals kept from before the step are forgotten.
        assert!(recover(&hardware.arrivals).is_empty());
    }

    #[test]
    fn nothing_changes_the_card_when_its_clock_cannot_be_opened() {
        let control = FakeControl::off();
        let refused = set_up(
            caps(),
            hold(&control),
            HardwareTimestamps::Auto,
            true,
            false,
            |_| Err(std::io::Error::from_raw_os_error(13)),
            || Ok(()),
        );
        assert_eq!(refused.err(), Some(Refusal::ClockUnreadable(Some(13))));
        let refused = set_up(
            caps(),
            hold(&control),
            HardwareTimestamps::Auto,
            true,
            false,
            |_| {
                let state = Arc::new(Mutex::new(FakeState::default()));
                Ok(Box::new(FakeCard { state }) as Box<dyn StampClock>)
            },
            || Err(std::io::Error::from_raw_os_error(22)),
        );
        assert_eq!(refused.err(), Some(Refusal::DriverRefused(Some(22))));
        assert!(recover(&control.sets).is_empty());
        // All well: then, and only then, the card is set.
        let hardware = set_up(
            caps(),
            hold(&control),
            HardwareTimestamps::Required,
            true,
            false,
            |_| {
                let state = Arc::new(Mutex::new(FakeState::default()));
                Ok(Box::new(FakeCard { state }) as Box<dyn StampClock>)
            },
            || Ok(()),
        )
        .unwrap();
        assert_eq!(recover(&control.sets).len(), 1);
        assert_eq!(hardware.status().rx_filter, super::super::FILTER_ALL);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn stamped_syncs_do_not_hide_delay_reqs_whose_stamps_never_come() {
        // A socket that asked for no stamps: no departure's stamp comes.
        let socket = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        for required in [false, true] {
            let (hardware, state) = with(
                1e12,
                0.0,
                false,
                super::super::FILTER_PTP_V2_L4_EVENT,
                required,
                FakeControl::off(),
            );
            let mut keys = TxKeys::default();
            let mut t = 0;
            for n in 0..80u16 {
                let key = keys.sent(1, n, true);
                let time = hardware.departure_time(&socket, &mut keys, key, t, false);
                // Missed, until (in `auto`) fallen back to software stamps.
                let fallen = hardware.status().fallen_back;
                assert!(
                    time == DepartureTime::Missed(None)
                        || (fallen && time == DepartureTime::Software(None)),
                    "{time:?}"
                );
                if n % 2 == 1 {
                    // A Sync, stamped by the card, between each pair.
                    t += 125_000_000;
                    arrive(&hardware, &state, t, true, OTHER);
                }
            }
            let status = hardware.status();
            if required {
                assert!(status.failing && !status.fallen_back, "{status:?}");
            } else {
                assert!(status.fallen_back, "{status:?}");
                assert_eq!(status.heals, 1);
            }
        }
    }

    #[test]
    fn a_card_setting_that_cannot_be_read_is_never_written() {
        // At the start: refused, the card left alone.
        let control = FakeControl::default();
        let refused = set_up(
            caps(),
            hold(&control),
            HardwareTimestamps::Auto,
            true,
            false,
            |_| {
                let state = Arc::new(Mutex::new(FakeState::default()));
                Ok(Box::new(FakeCard { state }) as Box<dyn StampClock>)
            },
            || Ok(()),
        );
        assert!(matches!(refused.err(), Some(Refusal::SettingUnreadable(_))));
        // A card with no hardware stamps is said to be so first.
        let none = Capabilities {
            phc_index: None,
            ..caps()
        };
        let refused = set_up(
            none,
            hold(&control),
            HardwareTimestamps::Auto,
            true,
            false,
            |_| Err(std::io::Error::from_raw_os_error(2)),
            || Ok(()),
        );
        assert_eq!(refused.err(), Some(Refusal::NotOffered));
        assert!(recover(&control.sets).is_empty());
        // When healing: left alone, counted.
        let (hardware, state) = with(
            1e12,
            0.0,
            false,
            super::super::FILTER_PTP_V2_L4_EVENT,
            false,
            control.clone(),
        );
        for n in 1..=(2 * HEAL_AFTER as i64) {
            arrive(&hardware, &state, n * 125_000_000, false, OTHER);
        }
        let status = hardware.status();
        assert_eq!((status.heals, status.setting_unreadable), (1, 1));
        assert!(recover(&control.sets).is_empty());
        assert!(status.fallen_back);
    }

    #[test]
    fn a_servo_step_smaller_than_the_map_notices_still_restarts_it() {
        // The card is 50 µs ahead of the leader: over the servo's 20 µs,
        // under the map's own step threshold of 100 µs.
        let rate = 2e-6;
        let ahead = 50_000.0;
        assert!((ahead as i64) < PhcMap::STEP_NS);
        let leader = |local: i64| (1e12 + local as f64 * (1.0 + rate) - ahead).round() as i64;
        let (hardware, state) = card(1e12, rate, true);
        // Each reading a microsecond after the one before, as on a card.
        recover(&state).tick_ns = 1_000;
        let mut t = 0;
        while t < 2_000_000_000 {
            t += 125_000_000;
            if let ArrivalTime::At(local) = arrive(&hardware, &state, t, true, OTHER) {
                hardware.measured(heard(local, leader(t), leader(t)));
            }
        }
        let stepped = recover(&state).steps.clone();
        assert!(
            stepped.len() == 1 && (stepped[0] + ahead as i64).abs() < 1_000,
            "{stepped:?}"
        );
        // Measured on readings since the step alone, the rate is the
        // card's; across the step it would be off by 50 µs a second.
        let truth = rate + recover(&state).adjust_ppb * 1e-9;
        let measured = recover(&hardware.map).rate();
        assert!(
            (measured - truth).abs() < 1e-6,
            "{measured} against {truth}"
        );
    }

    #[test]
    fn a_step_made_while_a_stamp_is_converted_drops_the_stamp() {
        let (hardware, state) = card(1e12, 0.0, true);
        assert!(matches!(
            arrive(&hardware, &state, 125_000_000, true, OTHER),
            ArrivalTime::At(_)
        ));
        // Another thread's step lands between the generation's reads.
        *recover(&hardware.between) = Some(Box::new(|hardware: &Hardware| {
            hardware.step(1_000_000, 0.0).unwrap();
        }));
        assert_eq!(
            arrive(&hardware, &state, 250_000_000, true, OTHER),
            ArrivalTime::Drop
        );
        assert_eq!(hardware.epoch(), 1);
        assert_eq!(hardware.status().across_step, 1);
        // The next one, well after the step: converted.
        assert!(matches!(
            arrive(&hardware, &state, 375_000_000, true, OTHER),
            ArrivalTime::At(_)
        ));
    }

    /// With both asked for, the kernel's stamp comes first and the card's
    /// after it: the card's is waited for, the kernel's kept beside it,
    /// for when the card gives none.
    #[cfg(target_os = "linux")]
    #[test]
    fn the_kernels_stamp_stands_by_for_the_cards() {
        use crate::timestamping::linux::TxStamp;
        let stamp = |key, hardware_ns, software_ns| TxStamp {
            key,
            hardware_ns,
            software_ns,
        };
        let run = |card, stamps: &[TxStamp]| {
            let mut keys = TxKeys::default();
            keys.sent(0, 1, true);
            let key = keys.sent(0, 2, true);
            let mut stamps = stamps.iter().copied();
            let found = gather(&mut keys, key, card, || stamps.next());
            // Taken off the list, come or not.
            assert_eq!(keys.stamped(key), None);
            (found.hardware_ns, found.software_ns, stamps.count())
        };
        let (late, sw, hw) = (
            stamp(0, Some(5), None),
            stamp(1, None, Some(70)),
            stamp(1, Some(9), None),
        );
        assert_eq!(run(true, &[late, sw, hw]), (Some(9), Some(70), 0));
        assert_eq!(run(true, &[hw]), (Some(9), None, 0));
        assert_eq!(run(true, &[late, sw]), (None, Some(70), 0));
        // The kernel's alone: the card's, if it comes, is left for the next.
        assert_eq!(run(false, &[sw, hw]), (None, Some(70), 1));
        assert_eq!(run(false, &[]), (None, None, 0));
    }

    /// Whether a card stamps a message of PTP 2.`minor` under a filter.
    type Stamps = fn(filter: u32, minor: u8) -> bool;

    /// A Raspberry Pi 5's: PTP 2.0 alone under a "PTP version 2" filter,
    /// everything under "all".
    const PI: Stamps = |filter, minor| minor == 0 || filter == super::super::FILTER_ALL;
    /// One that offers "all" and stamps nothing under it, as Intel's 82574
    /// is described.
    const NOTHING_UNDER_ALL: Stamps = |filter, _| filter != super::super::FILTER_ALL;

    /// A fake card under a service, and what it stamps.
    struct Passing {
        hardware: Hardware,
        state: Arc<Mutex<FakeState>>,
        control: FakeControl,
        stamps: Stamps,
        now: i64,
    }

    /// `rx_filter`: the filter in place, set by another program; `all`:
    /// whether the card offers "all".
    fn passing(rx_filter: u32, all: bool, required: bool) -> Passing {
        let control = FakeControl::default();
        *recover(&control.setting) = Some(CardSetting {
            tx_type: super::super::TX_ON,
            rx_filter,
        });
        fake(PI, control, all, required, &Arc::default())
    }

    fn fake(
        stamps: Stamps,
        control: FakeControl,
        all: bool,
        required: bool,
        cards: &Arc<Cards>,
    ) -> Passing {
        let mut caps = caps();
        if !all {
            caps.rx_filters &= !(1 << super::super::FILTER_ALL);
        }
        let state = Arc::new(Mutex::new(FakeState::default()));
        let clock = FakeCard {
            state: state.clone(),
        };
        let nobody = || Some(std::collections::BTreeSet::new());
        let hardware = set_up(
            caps,
            Keep::on(cards.clone(), "fake", 0, Arc::new(control.clone()), nobody),
            match required {
                true => HardwareTimestamps::Required,
                false => HardwareTimestamps::Auto,
            },
            true,
            false,
            |_| Ok(Box::new(clock) as Box<dyn StampClock>),
            || Ok(()),
        )
        .unwrap();
        hardware.set_local_addresses(Vec::new());
        Passing {
            hardware,
            state,
            control,
            stamps,
            now: 0,
        }
    }

    impl Passing {
        fn filter(&self) -> u32 {
            recover(&self.control.setting).unwrap().rx_filter
        }

        /// A message of type `kind`, PTP 2.`minor`, from the port identity
        /// ending `from`, `after_ns` after the last.
        fn hear(&mut self, kind: u8, minor: u8, from: u8, after_ns: i64) -> ArrivalTime {
            self.now += after_ns;
            let raw = recover(&self.state).phc(self.now);
            recover(&self.state).now_local = self.now + 100_000;
            let mut message = message(kind, from);
            message[1] = minor << 4 | 2;
            self.hardware.arrival_time(
                &message,
                (self.stamps)(self.filter(), minor).then_some(raw),
                self.now + 50_000,
                OTHER,
                false,
                // The leader followed is 1.
                || kind != 0 || from == 1,
            )
        }

        /// A Sync, 8 a second.
        fn sync(&mut self, minor: u8, from: u8) -> ArrivalTime {
            self.hear(0, minor, from, 125_000_000)
        }

        /// How the last message is timed by the card, and in software.
        fn by_card(&self) -> ArrivalTime {
            ArrivalTime::At(self.now)
        }
        fn in_software(&self) -> ArrivalTime {
            ArrivalTime::At(self.now + 50_000)
        }
    }

    #[test]
    fn whose_syncs_come_without_a_stamp_is_known() {
        use super::super::FILTER_PTP_V2_EVENT;
        let mut card = passing(FILTER_PTP_V2_EVENT, false, true);
        let whose = |card: &Passing, after| {
            let from = card.hardware.unstamped_sync(card.now + after);
            from.map(|octets| octets[9])
        };
        assert_eq!(whose(&card, 0), None);
        card.sync(1, 3);
        assert_eq!(whose(&card, 0), Some(3));
        // The leader's come before another's.
        card.sync(1, 1);
        card.sync(1, 3);
        assert_eq!(whose(&card, 0), Some(1));
        assert_eq!(whose(&card, UNSTAMPED_KEPT_NS), None);
    }

    #[test]
    fn a_leader_of_ptp_2_1_that_the_filter_in_place_passes_over_gets_every_packet_stamped() {
        use super::super::{FILTER_ALL, FILTER_PTP_V2_EVENT, TX_ON};
        for required in [false, true] {
            let mut card = passing(FILTER_PTP_V2_EVENT, true, required);
            assert!(recover(&card.control.sets).is_empty(), "kept at first");
            for _ in 0..HEAL_AFTER {
                assert_eq!(card.sync(1, 1), ArrivalTime::Drop);
                // Another clock's, of PTP 2.0: stamped all the while.
                assert!(matches!(card.sync(0, 2), ArrivalTime::At(_)));
            }
            let all = CardSetting {
                tx_type: TX_ON,
                rx_filter: FILTER_ALL,
            };
            assert_eq!(*recover(&card.control.sets), [all]);
            for _ in 0..20 {
                assert!(matches!(card.sync(1, 1), ArrivalTime::At(_)));
            }
            let status = card.hardware.status();
            assert_eq!(status.rx_filter, FILTER_ALL);
            assert!(!status.fallen_back && !status.failing, "{status:?}");
        }
    }

    #[test]
    fn a_card_that_can_not_stamp_the_leader_at_all_falls_back_within_eight_syncs() {
        use super::super::FILTER_PTP_V2_L4_EVENT;
        let mut card = passing(FILTER_PTP_V2_L4_EVENT, false, false);
        for _ in 0..HEAL_AFTER {
            card.sync(0, 2);
            card.sync(1, 1);
        }
        assert!(card.hardware.status().fallen_back);
        // Once, however long the other clock's Syncs are stamped.
        for n in 0..200 {
            card.sync(0, 2);
            card.sync(0, 2);
            let sync = card.sync(1, 1);
            assert_eq!(sync, ArrivalTime::At(card.now + 50_000), "{n}");
        }
        assert_eq!(card.hardware.status().fallbacks, 1);
        assert!(recover(&card.control.sets).is_empty());
    }

    #[test]
    fn a_card_whose_clock_cannot_be_read_any_more_falls_back_and_comes_back() {
        for required in [false, true] {
            let mut card = passing(super::super::FILTER_ALL, true, required);
            assert!(matches!(card.sync(1, 1), ArrivalTime::At(_)));
            recover(&card.state).unreadable = Some(5);
            for _ in 0..HEAL_AFTER {
                assert_eq!(card.sync(1, 1), ArrivalTime::Drop);
            }
            let status = card.hardware.status();
            assert_eq!((status.fallen_back, status.failing), (!required, required));
            for _ in 0..3 * REARM_AFTER {
                let sync = card.sync(1, 1);
                let soft = ArrivalTime::At(card.now + 50_000);
                assert_eq!(sync, if required { ArrivalTime::Drop } else { soft });
            }
            assert_eq!(card.hardware.status().fallbacks, u64::from(!required));
            recover(&card.state).unreadable = None;
            for _ in 0..REARM_AFTER {
                card.sync(1, 1);
            }
            let status = card.hardware.status();
            assert!(!status.fallen_back && !status.failing, "{status:?}");
            assert_eq!(card.sync(1, 1), ArrivalTime::At(card.now));
        }
    }

    /// A card that offers "all" and stamps nothing under it: the other
    /// filter is tried before software, once, and known from then on.
    #[test]
    fn a_card_that_stamps_nothing_under_all_is_set_to_ptps_filter() {
        use super::super::{FILTER_ALL, FILTER_PTP_V2_EVENT};
        // Following, and leading.
        for (required, kind) in [(false, 0), (true, 0), (false, 1), (true, 1)] {
            let (cards, control) = (Arc::default(), FakeControl::off());
            let off = *recover(&control.setting);
            let begin = || fake(NOTHING_UNDER_ALL, control.clone(), true, required, &cards);
            let mut card = begin();
            assert_eq!(card.filter(), FILTER_ALL);
            for _ in 0..HEAL_AFTER {
                assert_eq!(card.hear(kind, 1, 1, 125_000_000), ArrivalTime::Drop);
            }
            assert_eq!(card.filter(), FILTER_PTP_V2_EVENT, "{required} {kind}");
            for _ in 0..100 {
                assert_eq!(card.hear(kind, 1, 1, 125_000_000), card.by_card());
            }
            let status = card.hardware.status();
            assert!(!status.fallen_back && !status.failing, "{status:?}");
            card.hardware.leave();
            assert_eq!(*recover(&control.setting), off);
            // The next clock of this run begins with what worked.
            let mut card = begin();
            assert_ne!(card.filter(), FILTER_ALL);
            assert_eq!(card.hear(kind, 1, 1, 125_000_000), card.by_card());
        }
    }

    /// The same card, which another program set to PTP's filter, and which
    /// then passes over 2.1: "all" is tried, and the other program gets its
    /// stamps back when that is worse.
    #[test]
    fn another_programs_filter_is_given_back_when_all_is_worse() {
        use super::super::{FILTER_ALL, FILTER_PTP_V2_EVENT, TX_ON};
        const NEITHER: Stamps = |filter, minor| minor == 0 && filter != FILTER_ALL;
        for required in [false, true] {
            let mut card = passing(FILTER_PTP_V2_EVENT, true, required);
            card.stamps = NEITHER;
            for _ in 0..200 {
                card.sync(1, 1);
            }
            let set = |rx_filter| CardSetting {
                tx_type: TX_ON,
                rx_filter,
            };
            let tried = [set(FILTER_ALL), set(FILTER_PTP_V2_EVENT)];
            assert_eq!(*recover(&card.control.sets), tried, "each once");
            let status = card.hardware.status();
            assert_eq!((status.fallen_back, status.failing), (!required, required));
            // A leader the filter does take: the card's stamps again.
            for _ in 0..REARM_AFTER {
                card.sync(0, 1);
            }
            let status = card.hardware.status();
            assert!(!status.fallen_back && !status.failing, "{status:?}");
            assert_eq!(recover(&card.control.sets).len(), 2);
        }
    }

    /// Leading, on a card without "all": one follower of PTP 2.1 costs the
    /// others nothing, however seldom or often it asks.
    #[test]
    fn a_follower_the_card_passes_over_costs_the_others_nothing() {
        for required in [false, true] {
            let mut card = passing(super::super::FILTER_PTP_V2_EVENT, false, required);
            // Before anybody else has asked: with `required`, nobody is
            // answered.
            for _ in 0..HEAL_AFTER {
                card.hear(1, 1, 9, 10_000_000);
            }
            assert_eq!(card.hardware.status().failing, required);
            for n in 0..120 {
                let odd = card.hear(1, 1, 9, 1_000_000_000);
                let soft = card.in_software();
                assert_eq!(odd, if required { ArrivalTime::Drop } else { soft });
                for from in 0..28 {
                    let time = card.hear(1, 0, from, 1_000_000_000);
                    assert_eq!(time, card.by_card(), "{n}");
                }
                let status = card.hardware.status();
                assert!(!status.fallen_back && !status.failing, "{status:?}");
            }
            for _ in 0..2 * HEAL_AFTER {
                card.hear(1, 1, 9, 1_000_000_000);
            }
            let why = card.hardware.status().delay_reqs;
            assert_eq!(why, Some(Refusal::ArrivalsUnstamped { minor: 1 }));
        }
    }

    /// Where the card has a filter that would do and this program may not
    /// set it, that is said, with what to do.
    #[test]
    fn a_missing_right_is_said_and_not_that_the_card_cannot() {
        let begin = |required| {
            let control = FakeControl {
                refuse: true,
                ..FakeControl::off()
            };
            *recover(&control.setting) = Some(CardSetting {
                tx_type: super::super::TX_ON,
                rx_filter: super::super::FILTER_PTP_V2_EVENT,
            });
            fake(PI, control, true, required, &Arc::default())
        };
        let refused = Refusal::ArrivalsNotPermitted { minor: 1 };
        assert!(refused.explain().contains("cap_net_admin"));
        assert!(refused.explain().contains("-t 1 -r 1)"));
        for required in [false, true] {
            let mut card = begin(required);
            for _ in 0..HEAL_AFTER {
                card.sync(1, 1);
            }
            let status = card.hardware.status();
            assert_eq!((status.fallen_back, status.failing), (!required, required));
            assert_eq!(status.why, Some(refused));
        }
        let mut card = begin(false);
        for _ in 0..HEAL_AFTER {
            card.hear(1, 1, 9, 1_000_000_000);
        }
        let status = card.hardware.status();
        assert_eq!(
            (status.fallen_back, status.delay_reqs),
            (false, Some(refused))
        );
    }

    /// Peer delay messages, which the port's own path is measured by: a card
    /// that passes over some of them is not used again as long as they come,
    /// however many others it stamps between two.
    #[test]
    fn stamped_messages_between_two_passed_over_do_not_bring_the_card_back() {
        let mut card = passing(super::super::FILTER_PTP_V2_EVENT, false, false);
        for _ in 0..HEAL_AFTER {
            card.hear(2, 1, 1, 100_000_000);
        }
        assert!(card.hardware.status().fallen_back);
        for _ in 0..20 {
            for _ in 0..3 * REARM_AFTER {
                assert_eq!(card.hear(2, 0, 2, 100_000_000), card.in_software());
            }
            card.hear(2, 1, 1, 100_000_000);
        }
        assert_eq!(card.hardware.status().fallbacks, 1);
        // Gone: back.
        card.hear(2, 0, 2, RETRY_NS);
        for _ in 0..REARM_AFTER {
            card.hear(2, 0, 2, 100_000_000);
        }
        assert!(!card.hardware.status().fallen_back);
    }

    #[test]
    fn readings_of_the_clock_that_fail_now_and_then_do_not_add_up() {
        for required in [false, true] {
            let mut card = passing(super::super::FILTER_ALL, true, required);
            for _ in 0..5 * HEAL_AFTER {
                recover(&card.state).unreadable = Some(5);
                for _ in 0..HEAL_AFTER - 1 {
                    assert_eq!(card.sync(1, 1), ArrivalTime::Drop);
                }
                recover(&card.state).unreadable = None;
                assert_eq!(card.sync(1, 1), card.by_card());
            }
            let status = card.hardware.status();
            assert!(!status.fallen_back && !status.failing, "{status:?}");
        }
    }

    /// What this clock does not time changes nothing: another domain's
    /// leader, or other followers' requests.
    #[test]
    fn unstamped_messages_that_this_clock_does_not_time_change_nothing() {
        let mut card = passing(super::super::FILTER_PTP_V2_EVENT, true, false);
        for _ in 0..100 {
            card.sync(1, 2);
        }
        let status = card.hardware.status();
        assert_eq!((status.heals, status.fallen_back), (0, false));
        // A leader of PTP 2.0 followed after one of 2.1: well again.
        let mut card = passing(super::super::FILTER_PTP_V2_EVENT, false, true);
        for _ in 0..HEAL_AFTER {
            card.sync(1, 1);
        }
        assert!(card.hardware.status().failing);
        card.sync(0, 1);
        assert!(!card.hardware.status().failing);
    }

    /// A driver that refuses "all" is asked for the next filter; one that
    /// gives too little has its card put back.
    #[test]
    fn a_filter_the_driver_does_not_take_is_passed_over_for_the_next() {
        use super::super::{FILTER_ALL, FILTER_PTP_V2_L4_EVENT, FILTER_PTP_V2_L4_SYNC, TX_ON};
        let begin = |control: &FakeControl| {
            set_up(
                caps(),
                hold(control),
                HardwareTimestamps::Auto,
                true,
                false,
                |_| {
                    let state = Arc::new(Mutex::new(FakeState::default()));
                    Ok(Box::new(FakeCard { state }) as Box<dyn StampClock>)
                },
                || Ok(()),
            )
        };
        let control = FakeControl {
            refuses: Some(FILTER_ALL),
            ..FakeControl::off()
        };
        let off = recover(&control.setting).unwrap();
        let hardware = begin(&control).unwrap();
        assert_eq!(hardware.status().rx_filter, FILTER_PTP_V2_L4_EVENT);
        // As the service ends, the card is as it was, and stays so.
        hardware.leave();
        assert_eq!(*recover(&control.setting), Some(off));
        assert!(hardware.heal(false) == Healed::Nothing);
        assert_eq!(*recover(&control.setting), Some(off));

        let control = FakeControl {
            gives: Some(CardSetting {
                tx_type: TX_ON,
                rx_filter: FILTER_PTP_V2_L4_SYNC,
            }),
            ..FakeControl::off()
        };
        assert_eq!(begin(&control).err(), Some(Refusal::DriverRefused(None)));
        assert_eq!(*recover(&control.setting), Some(off));
    }
}
