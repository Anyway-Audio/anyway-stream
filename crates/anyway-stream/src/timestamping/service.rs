// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! The PTP service's hardware path: the card's clock, the map that brings
//! its stamps onto the local clock, the departures awaiting their stamps,
//! and, when asked, the servo that steers the card's clock.

use std::collections::VecDeque;
use std::net::{Ipv4Addr, UdpSocket};
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU32, AtomicU64, Ordering};
use std::sync::{Mutex, MutexGuard};

use super::gate::Gate;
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
/// before the card's setting is read again and set again if another
/// program changed it; as many again, and in `auto` the service falls
/// back to software stamps ([`HardwareStatus::fallen_back`]).
pub(crate) const HEAL_AFTER: u32 = 8;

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
pub(crate) const RETRY_NS: i64 = 30_000_000_000;

/// A stamp of a message whose (software) arrival or send came within this
/// of the end of a step of the card's clock, or before it, may have been
/// taken before the step and is not converted after it: 1 ms.
pub(crate) const STEP_GUARD_NS: i64 = 1_000_000;

/// How long a message's source is taken as a PTP clock on this machine
/// (its messages heard back over loopback, without the card's stamp):
/// 10 s.
const LOCAL_SOURCE_KEPT_NS: i64 = 10_000_000_000;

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
    /// Whether this service steers the card's clock.
    pub steering: bool,
    /// Whether the servo holds it to the time followed: false too when no
    /// Sync has measured it for 5 s, as it then runs on alone.
    pub servo_locked: bool,
    /// Whether it runs on the leader's time as audio needs it: the last 8
    /// Syncs found it within 20 µs, or once did and not 8 in a row since
    /// missed, and the last is no older than 5 s.
    pub held: bool,
    /// How long ago a Sync last measured it, ns; `None` before the first.
    pub measured_age_ns: Option<i64>,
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

/// One direction's run of failures: heals tried in it (0: none yet), and
/// whether `required` says it is failing. Arrivals and departures keep
/// their own, so that stamped Syncs never hide Delay_Reqs whose stamps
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

#[cfg(test)]
type Between = Mutex<Option<Box<dyn FnMut(&Hardware) + Send>>>;

pub(crate) struct Hardware {
    clock: Box<dyn StampClock>,
    card: Box<dyn CardControl>,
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
    servo: Option<Mutex<Box<dyn Servo>>>,
    /// Which measurements the servo is given. Locked after it.
    gate: Mutex<Gate>,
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
    rx_in_a_row: AtomicU32,
    tx_in_a_row: AtomicU32,
    rx_run: Run,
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
    pub card: Box<dyn CardControl>,
    pub caps: Capabilities,
    pub phc_index: u32,
    pub rx_filter: u32,
    pub one_step_capable: bool,
    pub serving: bool,
    pub required: bool,
    pub steer: bool,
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
            Mutex::new(Box::new(PiServo::new(config, frequency)) as Box<dyn Servo>)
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
            servo,
            gate: Mutex::default(),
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
            rx_in_a_row: AtomicU32::new(0),
            tx_in_a_row: AtomicU32::new(0),
            rx_run: Run::default(),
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
        let stamp = self.clock.cross_stamp().ok()?;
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
        Ok(local)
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
    /// clock's own, heard back.
    ///
    /// The card's stamp when there is one and no step came between. A
    /// message from another PTP program on this machine (heard back over
    /// loopback, which no card stamps) or this clock's own is timed in
    /// software, counted apart. So is one the card's filter does not
    /// stamp. Any other without the card's stamp is not used, and counts
    /// towards [`HEAL_AFTER`].
    pub(crate) fn arrival_time(
        &self,
        message: &[u8],
        hardware_ns: Option<i64>,
        software_ns: i64,
        source: Option<Ipv4Addr>,
        own: bool,
    ) -> ArrivalTime {
        let fallen = self.fallen_back.load(Ordering::Relaxed);
        if let Some(raw) = hardware_ns {
            if fallen {
                let rearm = self.rearm_in_a_row.fetch_add(1, Ordering::Relaxed) + 1;
                if rearm >= REARM_AFTER && self.tx_probe_ok.load(Ordering::Relaxed) {
                    self.rearm();
                } else {
                    return ArrivalTime::At(software_ns);
                }
            }
            self.rx_in_a_row.store(0, Ordering::Relaxed);
            self.rx_run.clear();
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
        if fallen {
            self.rearm_in_a_row.store(0, Ordering::Relaxed);
            return ArrivalTime::At(software_ns);
        }
        if own {
            return ArrivalTime::At(software_ns);
        }
        if source.is_some_and(|address| self.is_local_address(address, software_ns)) {
            self.rx_local_software.fetch_add(1, Ordering::Relaxed);
            self.note_local_source(message, software_ns);
            return ArrivalTime::At(software_ns);
        }
        let kind = message.first().map_or(0xff, |b| b & 0x0f);
        if !super::filter_stamps(self.rx_filter.load(Ordering::Relaxed), kind) {
            return ArrivalTime::At(software_ns);
        }
        self.rx_unstamped.fetch_add(1, Ordering::Relaxed);
        if self.rx_in_a_row.fetch_add(1, Ordering::Relaxed) + 1 >= HEAL_AFTER {
            self.rx_in_a_row.store(0, Ordering::Relaxed);
            self.failed(false);
        }
        ArrivalTime::Drop
    }

    /// A run of [`HEAL_AFTER`] failures (departures when `tx`): the first
    /// time, the card's setting is read and set again as
    /// [`super::plan`] allows; the next, `auto` falls back to software
    /// stamps and `required` says it is failing.
    fn failed(&self, tx: bool) {
        let run = if tx { &self.tx_run } else { &self.rx_run };
        let tries = run.tries.fetch_add(1, Ordering::Relaxed) + 1;
        if tries == 1 || self.required {
            self.heal();
            if tries > 1 {
                run.failing.store(true, Ordering::Relaxed);
            }
            return;
        }
        self.fallen_back.store(true, Ordering::Relaxed);
        self.fallbacks.fetch_add(1, Ordering::Relaxed);
        self.rearm_in_a_row.store(0, Ordering::Relaxed);
        self.tx_probe_ok.store(!tx, Ordering::Relaxed);
    }

    /// Reads the card's setting again and sets it again if another program
    /// changed it (only as [`super::plan`] allows); whether it covers what
    /// is timed now. A setting that cannot be read is left alone, counted:
    /// it may be another program's, which is never overwritten unseen.
    fn heal(&self) -> bool {
        self.heals.fetch_add(1, Ordering::Relaxed);
        let Ok(current) = self.card.setting() else {
            self.setting_unreadable.fetch_add(1, Ordering::Relaxed);
            return false;
        };
        match super::plan(self.caps, Some(current), self.serving) {
            Ok(plan) => match plan.set {
                None => {
                    self.rx_filter.store(plan.rx_filter, Ordering::Relaxed);
                    true
                }
                Some(setting) => match self
                    .card
                    .set(setting)
                    .ok()
                    .and_then(|given| super::accept_reply(given, self.serving).ok())
                {
                    Some(filter) => {
                        self.rx_filter.store(filter, Ordering::Relaxed);
                        true
                    }
                    None => false,
                },
            },
            Err(_) => false,
        }
    }

    fn rearm(&self) {
        self.fallen_back.store(false, Ordering::Relaxed);
        self.rearm_in_a_row.store(0, Ordering::Relaxed);
        self.rx_in_a_row.store(0, Ordering::Relaxed);
        self.tx_in_a_row.store(0, Ordering::Relaxed);
        self.rx_run.clear();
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
                self.failed(true);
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

    /// A Sync measured by the clock: steers the card's clock by it, when
    /// steering, if it arrived with the card's stamp since the last step.
    pub(crate) fn measured(&self, measurement: SyncMeasurement) {
        let Some(servo) = &self.servo else {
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
        // The card's clock less the leader's time at the arrival.
        let offset = raw
            .saturating_sub(measurement.origin_ns)
            .saturating_sub(delay)
            .max(-i64::MAX);
        let mut servo = recover(servo);
        let held = self.held.load(Ordering::Relaxed);
        if !recover(&self.gate).takes(offset, measurement.rx_local_ns, held) {
            // Far off, and alone with it so far. It says nothing of how the
            // clock stands; many of them say that it is not held.
            self.judge_held(offset, false);
            return;
        }
        self.offset_ns.store(offset, Ordering::Relaxed);
        self.measured_ns
            .store(measurement.rx_local_ns, Ordering::Relaxed);
        let steer = servo.sample(offset, measurement.rx_local_ns);
        self.judge_held(offset, matches!(steer, Steer::Step { .. }));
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
        self.servo_locked.store(servo.locked(), Ordering::Relaxed);
        self.frequency_bits
            .store(servo.frequency_ppb().to_bits(), Ordering::Relaxed);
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
            self.heal();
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
        let measured_age_ns = some(&self.measured_ns).map(|at| now_ns.saturating_sub(at).max(0));
        let fresh = measured_age_ns.is_some_and(|age| age < HELD_NS);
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
            fallen_back: self.fallen_back.load(Ordering::Relaxed),
            fallbacks: self.fallbacks.load(Ordering::Relaxed),
            failing: self.rx_run.failing.load(Ordering::Relaxed)
                || self.tx_run.failing.load(Ordering::Relaxed),
            setting_unreadable: self.setting_unreadable.load(Ordering::Relaxed),
            steering: self.servo.is_some(),
            servo_locked: self.servo_locked.load(Ordering::Relaxed) && fresh,
            held: self.held.load(Ordering::Relaxed) && fresh,
            measured_age_ns,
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
    let name = linux::interface_name(interface).ok_or(Refusal::NoCapabilities(None))?;
    let caps = linux::capabilities(&name).map_err(|e| Refusal::NoCapabilities(errno(e)))?;
    set_up(
        caps,
        Box::new(LinuxCard(name)),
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
/// changed.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(crate) fn set_up(
    caps: Capabilities,
    card: Box<dyn CardControl>,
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
    let current = card
        .setting()
        .map_err(|e| Refusal::SettingUnreadable(errno(e)))?;
    let plan = super::plan(caps, Some(current), serving)?;
    let clock = open_clock(plan.phc_index).map_err(|e| Refusal::ClockUnreadable(errno(e)))?;
    enable_socket().map_err(|e| Refusal::DriverRefused(errno(e)))?;
    let rx_filter = match plan.set {
        None => plan.rx_filter,
        Some(setting) => match card.set(setting) {
            Ok(given) => super::accept_reply(given, serving)?,
            Err(error) if error.raw_os_error() == Some(libc_eperm()) => {
                return Err(Refusal::NotPermitted)
            }
            Err(error) => return Err(Refusal::DriverRefused(errno(error))),
        },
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
    use super::super::gate::AGREEING;
    use super::*;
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
            state.now_local += state.tick_ns;
            Ok(CrossStamp {
                phc_ns: state.phc(state.now_local),
                local_ns: state.now_local,
                window_ns: 0,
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
            state.adjust_ppb = ppb;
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

    /// A card's stamping setting that another program may change.
    #[derive(Clone, Default)]
    pub(crate) struct FakeControl {
        pub setting: Arc<Mutex<Option<CardSetting>>>,
        pub sets: Arc<Mutex<Vec<CardSetting>>>,
        pub refuse: bool,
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
            recover(&self.sets).push(setting);
            let off = setting.tx_type == super::super::TX_OFF;
            let setting = self.gives.filter(|_| !off).unwrap_or(setting);
            *recover(&self.setting) = Some(setting);
            Ok(self.replies.filter(|_| !off).unwrap_or(setting))
        }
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
                card: Box::new(control),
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
                hardware.arrival_time(&message(0, 1), Some(raw), arrival, OTHER, false)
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
            let ArrivalTime::At(local) =
                hardware.arrival_time(&message(0, 1), Some(raw), arrival + 50_000, OTHER, false)
            else {
                continue;
            };
            hardware.measured(SyncMeasurement {
                rx_local_ns: local,
                origin_ns: leader(arrival) - delay,
                path_delay_ns: Some(delay),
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

    /// A switch that scatters Syncs by some microseconds keeps the servo from
    /// its own lock; the clock is held for audio all the same. One wild Sync
    /// changes nothing, and a leader that jumps does.
    #[test]
    fn a_scattered_leader_holds_the_card_and_one_that_jumps_does_not() {
        let (hardware, state) = card(1e15, 5e-6, true);
        let mut t = 0;
        let mut sync = |extra: i64| {
            t += 125_000_000;
            if let ArrivalTime::At(local) = arrive(&hardware, &state, t, true, OTHER) {
                hardware.measured(SyncMeasurement {
                    rx_local_ns: local,
                    origin_ns: 1_000_000_000_000_000 + t + extra,
                    path_delay_ns: Some(0),
                });
            }
            hardware.status_at(t)
        };
        let scatter = |n: i64| if n % 2 == 0 { 6_000 } else { -6_000 };
        for n in 0..80 {
            sync(scatter(n));
        }
        let status = sync(scatter(0));
        assert!(status.held && !status.servo_locked, "{status:?}");
        assert!(sync(300_000).held);
        for n in 0..20 {
            assert!(sync(scatter(n)).held, "{n}");
        }
        for _ in 1..AGREEING {
            assert!(sync(5_000_000).held);
        }
        let status = sync(5_000_000);
        assert!(!status.held, "{status:?}");
        assert_eq!(status.last_step_ns.map(|by| by / 1_000_000), Some(5));
        let again = (0..40).position(|n| sync(5_000_000 + scatter(n)).held);
        assert!(again.is_some_and(|n| n < 20), "{again:?}");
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
                hardware.measured(SyncMeasurement {
                    rx_local_ns: local,
                    origin_ns: 1_000_000_000_000_000 + t + extra,
                    path_delay_ns: Some(0),
                });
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

    /// A leader whose rate jumps is followed all the same: what the gate holds
    /// back at first does not keep the card from it.
    #[test]
    fn a_leader_that_runs_faster_from_now_on_is_followed() {
        for ppm in [20.0, 100.0, 400.0] {
            let (hardware, state) = card(1e15, 5e-6, true);
            let (mut t, mut leader) = (0, 1_000_000_000_000_000_f64);
            let mut sync = |ppm: f64| {
                t += 125_000_000;
                leader += 125_000_000.0 * (1.0 + ppm * 1e-6);
                if let ArrivalTime::At(local) = arrive(&hardware, &state, t, true, OTHER) {
                    hardware.measured(SyncMeasurement {
                        rx_local_ns: local,
                        origin_ns: leader.round() as i64,
                        path_delay_ns: Some(0),
                    });
                }
                hardware.status_at(t)
            };
            for _ in 0..80 {
                sync(0.0);
            }
            assert!(sync(0.0).held);
            let after: Vec<bool> = (0..400).map(|_| sync(ppm).held).collect();
            let since = after.iter().rposition(|held| !held).map_or(0, |n| n + 1);
            // 0, 24 and 32 without the gate.
            assert!(since < 50, "{ppm} ppm: {since} Syncs");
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
        hardware.measured(SyncMeasurement {
            rx_local_ns: 0,
            origin_ns: 0,
            path_delay_ns: Some(0),
        });
        assert_eq!(hardware.status().offset_ns, None);
    }

    #[test]
    fn a_measurement_of_an_arrival_not_stamped_by_the_card_steers_nothing() {
        let (hardware, state) = card(0.0, 0.0, true);
        hardware.measured(SyncMeasurement {
            rx_local_ns: 12345,
            origin_ns: 0,
            path_delay_ns: Some(0),
        });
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
            hardware.arrival_time(&message(0, 1), None, 7, OTHER, true),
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
                hardware.arrival_time(&message(1, 2), None, n, OTHER, false),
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
                rx_filter: FILTER_PTP_V2_L4_EVENT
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
            hardware.arrival_time(&message(0, 1), None, at, OTHER, false),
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
            hardware.arrival_time(&message(0, 1), Some(1_000), 1_000, OTHER, false);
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
        let delay = 0;
        let mut t = 0;
        for _ in 0..200 {
            t += 125_000_000;
            if let ArrivalTime::At(local) = arrive(&hardware, &state, t, true, OTHER) {
                hardware.measured(SyncMeasurement {
                    rx_local_ns: local,
                    origin_ns: leader(t) - delay,
                    path_delay_ns: Some(delay),
                });
            }
        }
        assert!(hardware.status_at(t).servo_locked);
        let epoch = hardware.epoch();
        // The leader steps 5 ms, and several Syncs say so.
        let jump = 5_000_000;
        for _ in 1..AGREEING {
            t += 125_000_000;
            arrive(&hardware, &state, t, true, OTHER);
            hardware.measured(SyncMeasurement {
                rx_local_ns: t,
                origin_ns: leader(t) + jump,
                path_delay_ns: Some(0),
            });
            assert_eq!(hardware.epoch(), epoch);
        }
        t += 125_000_000;
        let ArrivalTime::At(local) = arrive(&hardware, &state, t, true, OTHER) else {
            panic!()
        };
        // A second Sync arrived (stamped) before the step, read after it.
        let early = recover(&state).phc(t + 10);
        hardware.measured(SyncMeasurement {
            rx_local_ns: local,
            origin_ns: leader(t) + jump,
            path_delay_ns: Some(0),
        });
        let status = hardware.status();
        assert_eq!(hardware.epoch(), epoch + 1);
        assert_eq!(status.steps, epoch + 1);
        assert!(!status.servo_locked, "{status:?}");
        assert!(status.frequency_ppb.abs() < 100.0);
        // Its software arrival (before the step's end): dropped.
        assert_eq!(
            hardware.arrival_time(&message(0, 1), Some(early), t, OTHER, false),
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
            Box::new(control.clone()),
            HardwareTimestamps::Auto,
            true,
            false,
            |_| Err(std::io::Error::from_raw_os_error(13)),
            || Ok(()),
        );
        assert_eq!(refused.err(), Some(Refusal::ClockUnreadable(Some(13))));
        let refused = set_up(
            caps(),
            Box::new(control.clone()),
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
            Box::new(control.clone()),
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
        assert_eq!(
            hardware.status().rx_filter,
            super::super::FILTER_PTP_V2_L4_EVENT
        );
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
            Box::new(control.clone()),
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
            Box::new(control.clone()),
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
                hardware.measured(SyncMeasurement {
                    rx_local_ns: local,
                    origin_ns: leader(t),
                    path_delay_ns: Some(0),
                });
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
}
