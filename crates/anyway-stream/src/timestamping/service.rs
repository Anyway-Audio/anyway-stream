// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! The PTP service's hardware path: the card's clock, the map that brings
//! its stamps onto the local clock, the departures awaiting their stamps,
//! and, when asked, the servo that steers the card's clock.

use std::collections::VecDeque;
use std::net::{Ipv4Addr, UdpSocket};
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU32, AtomicU64, Ordering};
use std::sync::{Mutex, MutexGuard};

use super::servo::{PiConfig, PiServo, Servo, Steer};
use super::{Capabilities, CardSetting, HardwareTimestamps, PhcMap, Refusal, StampClock, TxKeys};
use crate::clock::ClockModel;
use crate::follower::SyncMeasurement;

/// How long a departure's stamp is waited for: 20 ms. A card stamps
/// within a millisecond or so; some drivers are slower under load.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(crate) const TX_STAMP_TIMEOUT: std::time::Duration = std::time::Duration::from_millis(20);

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
    /// Departures to a master on this machine, timed in software as its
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
    /// With `required`: the card stopped stamping and the service cannot
    /// fall back. Timing has stopped; say so loudly.
    pub failing: bool,
    /// Whether this service steers the card's clock.
    pub steering: bool,
    /// Whether the servo holds it to the time followed.
    pub servo_locked: bool,
    /// The card clock's offset from the master at the last Sync, ns.
    pub offset_ns: Option<i64>,
    /// The frequency adjustment the servo asks, ppb.
    pub frequency_ppb: f64,
    /// Steps of the card's clock the servo made.
    pub steps: u64,
    /// Adjustments the card refused.
    pub steer_errors: u64,
    /// The width of the last reading of the card's clock against the
    /// local clock, ns (0 where the card latches both together).
    pub cross_window_ns: i64,
    /// Whether the media clock is read from the card's clock now.
    pub media_from_card: bool,
}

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
    /// The software stamp of the send (fallen back, or to a master on this
    /// machine).
    Software,
    /// No stamp: counted.
    Missed,
}

#[derive(Debug, Clone, Copy, Default)]
struct LastStep {
    /// Steps so far: the card clock's generation.
    epoch: u64,
    /// The local time the last one ended.
    ended_ns: i64,
}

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
    last_step: Mutex<Option<LastStep>>,
    servo: Option<Mutex<Box<dyn Servo>>>,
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
    /// Heals tried in this run of failures (0: none yet).
    heal_tries: AtomicU32,
    fallen_back: AtomicBool,
    /// While fallen back: card-stamped arrivals in a row, and whether the
    /// last departure tried with the card's stamp got one.
    rearm_in_a_row: AtomicU32,
    tx_probe_ok: AtomicBool,
    probe_due: AtomicBool,
    last_retry_ns: AtomicI64,
    failing: AtomicBool,
    steps: AtomicU64,
    steer_errors: AtomicU64,
    /// i64::MIN for none.
    offset_ns: AtomicI64,
    servo_locked: AtomicBool,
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
            last_step: Mutex::new(None),
            servo,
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
            heal_tries: AtomicU32::new(0),
            fallen_back: AtomicBool::new(false),
            rearm_in_a_row: AtomicU32::new(0),
            tx_probe_ok: AtomicBool::new(true),
            probe_due: AtomicBool::new(false),
            last_retry_ns: AtomicI64::new(0),
            failing: AtomicBool::new(false),
            steps: AtomicU64::new(0),
            steer_errors: AtomicU64::new(0),
            offset_ns: AtomicI64::new(i64::MIN),
            servo_locked: AtomicBool::new(false),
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
    /// taken before the last step of the card's clock (counted), `Ok(None)`
    /// when the card's clock could not be read. Under the lock a step is
    /// made under, so that no step comes between the check and the reading.
    fn convert(&self, raw: i64, software_ns: i64) -> Result<Option<i64>, ()> {
        let last = recover(&self.last_step);
        if last.is_some_and(|step| software_ns < step.ended_ns + STEP_GUARD_NS) {
            self.across_step.fetch_add(1, Ordering::Relaxed);
            return Err(());
        }
        let local = self.read_card().and_then(|map| map.to_local(raw));
        drop(last);
        Ok(local)
    }

    /// The card clock's generation: steps made so far.
    #[cfg(test)]
    pub(crate) fn epoch(&self) -> u64 {
        recover(&self.last_step).map_or(0, |step| step.epoch)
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

    /// Whether `master` (a sourcePortIdentity's ten octets) is a PTP clock
    /// on this machine, heard lately.
    pub(crate) fn is_local_source(&self, master: [u8; 10], now_ns: i64) -> bool {
        recover(&self.local_sources)
            .iter()
            .any(|&(id, at)| id == master && now_ns.saturating_sub(at) < LOCAL_SOURCE_KEPT_NS)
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
            self.heal_tries.store(0, Ordering::Relaxed);
            self.failing.store(false, Ordering::Relaxed);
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
        let tries = self.heal_tries.fetch_add(1, Ordering::Relaxed) + 1;
        if tries == 1 || self.required {
            self.heal();
            if tries > 1 {
                self.failing.store(true, Ordering::Relaxed);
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
    /// is timed now.
    fn heal(&self) -> bool {
        self.heals.fetch_add(1, Ordering::Relaxed);
        let current = self.card.setting().ok();
        match super::plan(self.caps, current, self.serving) {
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
        self.heal_tries.store(0, Ordering::Relaxed);
    }

    /// How a departure numbered `key` on `socket`, sent from local time
    /// `sent_ns`, is to be timed: the card's stamp, waited for (up to
    /// [`TX_STAMP_TIMEOUT`]); the software stamp while fallen back (the
    /// card's not waited for but once every [`RETRY_NS`]) or for a
    /// Delay_Req to a master on this machine (`to_local_master`).
    pub(crate) fn departure_time(
        &self,
        socket: &UdpSocket,
        keys: &mut TxKeys,
        key: u32,
        sent_ns: i64,
        to_local_master: bool,
    ) -> DepartureTime {
        let fallen = self.fallen_back.load(Ordering::Relaxed);
        if fallen && !self.probe_due.swap(false, Ordering::Relaxed) {
            self.drain(socket, keys);
            return DepartureTime::Software;
        }
        let stamp = self.wait_stamp(socket, keys, key);
        if fallen {
            self.tx_probe_ok.store(stamp.is_some(), Ordering::Relaxed);
            return DepartureTime::Software;
        }
        if to_local_master {
            self.tx_local_software.fetch_add(1, Ordering::Relaxed);
            return DepartureTime::Software;
        }
        let Some(raw) = stamp else {
            self.tx_missed.fetch_add(1, Ordering::Relaxed);
            if self.tx_in_a_row.fetch_add(1, Ordering::Relaxed) + 1 >= HEAL_AFTER {
                self.tx_in_a_row.store(0, Ordering::Relaxed);
                self.failed(true);
            }
            return DepartureTime::Missed;
        };
        self.tx_in_a_row.store(0, Ordering::Relaxed);
        match self.convert(raw, sent_ns) {
            Ok(Some(local)) => {
                self.tx_stamped.fetch_add(1, Ordering::Relaxed);
                DepartureTime::Card(local)
            }
            _ => DepartureTime::Missed,
        }
    }

    /// The card's stamp of departure `key`, if it comes in time.
    #[cfg(target_os = "linux")]
    fn wait_stamp(&self, socket: &UdpSocket, keys: &mut TxKeys, key: u32) -> Option<i64> {
        let deadline = std::time::Instant::now() + TX_STAMP_TIMEOUT;
        loop {
            let left = deadline.saturating_duration_since(std::time::Instant::now());
            match super::linux::tx_stamp(socket, left) {
                Ok(Some(stamp)) if stamp.key == key => {
                    keys.stamped(key);
                    return stamp.hardware_ns;
                }
                // An older departure's, late: passed over.
                Ok(Some(stamp)) => {
                    keys.stamped(stamp.key);
                }
                Ok(None) | Err(_) => {
                    keys.give_up(key);
                    return None;
                }
            }
        }
    }

    #[cfg(not(target_os = "linux"))]
    fn wait_stamp(&self, _socket: &UdpSocket, keys: &mut TxKeys, key: u32) -> Option<i64> {
        keys.give_up(key);
        None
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
        // The card's clock less the master's time at the arrival.
        let offset = raw
            .saturating_sub(measurement.origin_ns)
            .saturating_sub(delay);
        self.offset_ns.store(offset, Ordering::Relaxed);
        let mut servo = recover(servo);
        let steer = servo.sample(offset, measurement.rx_local_ns);
        let applied = match steer {
            Steer::Hold => Ok(()),
            Steer::Frequency(ppb) => self.clock.set_frequency_ppb(ppb),
            Steer::Step {
                by_ns,
                frequency_ppb,
            } => {
                // Under the lock that `before_step` reads, from before the
                // step until the map is read again after it.
                let mut last = recover(&self.last_step);
                let stepped = self
                    .clock
                    .step_ns(by_ns)
                    .and_then(|()| self.clock.set_frequency_ppb(frequency_ppb));
                self.steps.fetch_add(1, Ordering::Relaxed);
                // Stamps taken before the step are of the old time: the
                // map starts again from a reading after it, and arrivals
                // kept are forgotten so that no Sync measured later is
                // taken on the old time.
                recover(&self.map).restart();
                recover(&self.arrivals).clear();
                let ended_ns = self
                    .read_card()
                    .and_then(|map| map.last())
                    .map_or_else(crate::net::local_now_ns, |reading| reading.local_ns);
                *last = Some(LastStep {
                    epoch: last.map_or(0, |step| step.epoch) + 1,
                    ended_ns,
                });
                drop(last);
                stepped
            }
        };
        if applied.is_err() {
            self.steer_errors.fetch_add(1, Ordering::Relaxed);
            servo.reset();
        }
        self.servo_locked.store(servo.locked(), Ordering::Relaxed);
        self.frequency_bits
            .store(servo.frequency_ppb().to_bits(), Ordering::Relaxed);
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

    pub(crate) fn status(&self) -> HardwareStatus {
        let offset = self.offset_ns.load(Ordering::Relaxed);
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
            failing: self.failing.load(Ordering::Relaxed),
            steering: self.servo.is_some(),
            servo_locked: self.servo_locked.load(Ordering::Relaxed),
            offset_ns: (offset != i64::MIN).then_some(offset),
            frequency_ppb: f64::from_bits(self.frequency_bits.load(Ordering::Relaxed)),
            steps: self.steps.load(Ordering::Relaxed),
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
    let current = card.setting().ok();
    let plan = super::plan(caps, current, serving)?;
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
    }

    impl FakeState {
        pub fn phc(&self, local: i64) -> i64 {
            (self.offset_ns + local as f64 * (1.0 + self.rate + self.adjust_ppb * 1e-9)).round()
                as i64
        }
    }

    impl StampClock for FakeCard {
        fn cross_stamp(&self) -> std::io::Result<CrossStamp> {
            let state = recover(&self.state);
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
            *recover(&self.setting) = Some(setting);
            Ok(setting)
        }
    }

    fn caps() -> Capabilities {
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

    fn card(offset_ns: f64, rate: f64, steer: bool) -> (Hardware, Arc<Mutex<FakeState>>) {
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
    fn steered_the_card_comes_to_the_master_and_gives_the_media_clock() {
        // The master's time is local time plus 1e18 exactly; the card starts
        // 3 ms behind it and runs 25 ppm fast. Path delay 50 µs.
        let master = |local: i64| 1_000_000_000_000_000 + local;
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
                origin_ns: master(arrival) - delay,
                path_delay_ns: Some(delay),
            });
        }
        let status = hardware.status();
        assert!(status.servo_locked, "{status:?}");
        assert!(status.offset_ns.unwrap().abs() < 100, "{status:?}");
        assert_eq!(recover(&state).steps.len(), 1);
        assert!((status.frequency_ppb + 25_000.0).abs() < 100.0);
        let now = recover(&state).now_local;
        let followed = ClockModel::fixed(now, master(now));
        let media = hardware.media_model(Some(followed), now).unwrap();
        assert!(hardware.status().media_from_card);
        assert!((media.ptp_ns(now) - master(now)).abs() < 1_000);
        // A followed time that disagrees (a step held back, a new master)
        // is given as it is.
        let other = ClockModel::fixed(now, master(now) + 1_000_000);
        assert_eq!(hardware.media_model(Some(other), now), Some(other));
        assert!(!hardware.status().media_from_card);
        assert_eq!(hardware.media_model(None, now), None);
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
            ..FakeControl::default()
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
        assert!(times.iter().all(|t| *t == DepartureTime::Missed));
        let status = hardware.status();
        assert!(status.fallen_back);
        assert_eq!(status.tx_missed, 2 * HEAL_AFTER as u64);
        // Fallen back: software stamps, not waited for.
        let key = keys.sent(1, 99, true);
        let started = std::time::Instant::now();
        assert_eq!(
            hardware.departure_time(&socket, &mut keys, key, 0, false),
            DepartureTime::Software
        );
        assert!(started.elapsed() < TX_STAMP_TIMEOUT);
        // Fallen back for departures, stamped arrivals alone do not put the
        // hardware path back until a probe of a departure succeeds.
        hardware.tx_probe_ok.store(false, Ordering::Relaxed);
        for _ in 0..2 * REARM_AFTER {
            hardware.arrival_time(&message(0, 1), Some(1_000), 1_000, OTHER, false);
        }
        assert!(hardware.status().fallen_back);
        // A Delay_Req to a master on this machine: software, counted apart.
        hardware.rearm();
        let key = keys.sent(1, 100, true);
        assert_eq!(
            hardware.departure_time(&socket, &mut keys, key, 0, true),
            DepartureTime::Software
        );
        assert_eq!(hardware.status().tx_local_software, 1);
    }

    #[test]
    fn a_step_says_unlocked_restarts_the_map_and_drops_stamps_taken_before_it() {
        let master = |local: i64| 1_000_000_000_000_000 + local;
        let (hardware, state) = card(1e15, 0.0, true);
        let delay = 0;
        let mut t = 0;
        for _ in 0..200 {
            t += 125_000_000;
            if let ArrivalTime::At(local) = arrive(&hardware, &state, t, true, OTHER) {
                hardware.measured(SyncMeasurement {
                    rx_local_ns: local,
                    origin_ns: master(t) - delay,
                    path_delay_ns: Some(delay),
                });
            }
        }
        assert!(hardware.status().servo_locked);
        let epoch = hardware.epoch();
        // The master steps 5 ms.
        let jump = 5_000_000;
        t += 125_000_000;
        let ArrivalTime::At(local) = arrive(&hardware, &state, t, true, OTHER) else {
            panic!()
        };
        // A second Sync arrived (stamped) before the step, read after it.
        let early = recover(&state).phc(t + 10);
        hardware.measured(SyncMeasurement {
            rx_local_ns: local,
            origin_ns: master(t) + jump,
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
        let control = FakeControl::default();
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
}
