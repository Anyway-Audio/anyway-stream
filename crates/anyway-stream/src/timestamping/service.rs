// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! The PTP service's hardware path: the card's clock, the map that brings
//! its stamps onto the local clock, the departures awaiting their stamps,
//! and, when asked, the servo that steers the card's clock.

use std::collections::VecDeque;
use std::net::UdpSocket;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, Ordering};
use std::sync::{Mutex, MutexGuard};

use super::servo::{PiConfig, PiServo, Servo, Steer};
use super::{HardwareTimestamps, PhcMap, Refusal, StampClock, TxKeys};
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
    /// Event messages that came without the card's stamp, and so were not
    /// used (this clock's own, heard back, are not counted).
    pub rx_unstamped: u64,
    /// Departures whose stamps came back from the card.
    pub tx_stamped: u64,
    /// Departures whose stamps did not come within 20 ms: a Sync's
    /// Follow_Up then carries the software stamp of its send; a
    /// Delay_Req's measurement is dropped.
    pub tx_missed: u64,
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

pub(crate) struct Hardware {
    clock: Box<dyn StampClock>,
    map: Mutex<PhcMap>,
    pub(crate) keys: Mutex<TxKeys>,
    arrivals: Mutex<VecDeque<(i64, i64)>>,
    servo: Option<Mutex<Box<dyn Servo>>>,
    phc_index: u32,
    rx_filter: u32,
    one_step_capable: bool,
    rx_unstamped: AtomicU64,
    tx_stamped: AtomicU64,
    tx_missed: AtomicU64,
    steps: AtomicU64,
    steer_errors: AtomicU64,
    /// i64::MIN for none.
    offset_ns: AtomicI64,
    servo_locked: AtomicBool,
    frequency_bits: AtomicU64,
    cross_window_ns: AtomicI64,
    media_from_card: AtomicBool,
}

impl Hardware {
    /// Over `clock`, the card's clock `phc_index` stamping under
    /// `rx_filter`; steered when `steer`.
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    pub(crate) fn new(
        clock: Box<dyn StampClock>,
        phc_index: u32,
        rx_filter: u32,
        one_step_capable: bool,
        steer: bool,
    ) -> Hardware {
        let frequency = clock.frequency_ppb().unwrap_or(0.0);
        let servo = steer.then(|| {
            let config = PiConfig {
                max_ppb: PiConfig::default().max_ppb.min(clock.max_frequency_ppb()),
                ..PiConfig::default()
            };
            Mutex::new(Box::new(PiServo::new(config, frequency)) as Box<dyn Servo>)
        });
        let hardware = Hardware {
            clock,
            map: Mutex::new(PhcMap::new()),
            keys: Mutex::new(TxKeys::default()),
            arrivals: Mutex::new(VecDeque::with_capacity(ARRIVALS_KEPT)),
            servo,
            phc_index,
            rx_filter,
            one_step_capable,
            rx_unstamped: AtomicU64::new(0),
            tx_stamped: AtomicU64::new(0),
            tx_missed: AtomicU64::new(0),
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

    /// An arrival the card stamped at `phc_ns`, on the local clock.
    pub(crate) fn arrival(&self, phc_ns: i64) -> Option<i64> {
        let local = self.read_card()?.to_local(phc_ns)?;
        let mut arrivals = recover(&self.arrivals);
        if arrivals.len() >= ARRIVALS_KEPT {
            arrivals.pop_front();
        }
        arrivals.push_back((local, phc_ns));
        Some(local)
    }

    /// An event message that came without the card's stamp.
    pub(crate) fn unstamped(&self) {
        self.rx_unstamped.fetch_add(1, Ordering::Relaxed);
    }

    /// Waits for the stamp of the departure numbered `key` on `socket`
    /// and gives it on the local clock; `None` (counted) when it did not
    /// come.
    #[cfg(target_os = "linux")]
    pub(crate) fn departure(&self, socket: &UdpSocket, keys: &mut TxKeys, key: u32) -> Option<i64> {
        let deadline = std::time::Instant::now() + TX_STAMP_TIMEOUT;
        loop {
            let left = deadline.saturating_duration_since(std::time::Instant::now());
            match super::linux::tx_stamp(socket, left) {
                Ok(Some(stamp)) if stamp.key == key => {
                    keys.stamped(key);
                    let local = stamp
                        .hardware_ns
                        .and_then(|raw| self.read_card()?.to_local(raw));
                    if local.is_some() {
                        self.tx_stamped.fetch_add(1, Ordering::Relaxed);
                    } else {
                        self.tx_missed.fetch_add(1, Ordering::Relaxed);
                    }
                    return local;
                }
                // An older departure's, late: passed over.
                Ok(Some(stamp)) => {
                    keys.stamped(stamp.key);
                }
                Ok(None) | Err(_) => {
                    keys.give_up(key);
                    self.tx_missed.fetch_add(1, Ordering::Relaxed);
                    return None;
                }
            }
        }
    }

    #[cfg(not(target_os = "linux"))]
    pub(crate) fn departure(
        &self,
        _socket: &UdpSocket,
        keys: &mut TxKeys,
        key: u32,
    ) -> Option<i64> {
        keys.give_up(key);
        self.tx_missed.fetch_add(1, Ordering::Relaxed);
        None
    }

    /// A Sync measured by the clock: steers the card's clock by it, when
    /// steering, if it arrived with the card's stamp.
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
                self.steps.fetch_add(1, Ordering::Relaxed);
                self.clock
                    .step_ns(by_ns)
                    .and_then(|()| self.clock.set_frequency_ppb(frequency_ppb))
            }
        };
        if applied.is_err() {
            self.steer_errors.fetch_add(1, Ordering::Relaxed);
            servo.reset();
        }
        if matches!(steer, Steer::Step { .. }) {
            // Read again at once, so that the next stamp is converted
            // across the step.
            drop(servo);
            self.read_card();
            return;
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
        let card = (self.servo.is_some() && self.servo_locked.load(Ordering::Relaxed))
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

    /// Takes a reading of the card's clock for the media clock, when
    /// steering, so that its model is fresh between Syncs.
    pub(crate) fn refresh(&self) {
        if self.servo.is_some() {
            self.read_card();
        }
    }

    pub(crate) fn status(&self) -> HardwareStatus {
        let offset = self.offset_ns.load(Ordering::Relaxed);
        HardwareStatus {
            phc_index: self.phc_index,
            rx_filter: self.rx_filter,
            one_step_capable: self.one_step_capable,
            rx_unstamped: self.rx_unstamped.load(Ordering::Relaxed),
            tx_stamped: self.tx_stamped.load(Ordering::Relaxed),
            tx_missed: self.tx_missed.load(Ordering::Relaxed),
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
    let current = linux::card_setting(&name).ok();
    let plan = super::plan(caps, current, serving)?;
    let rx_filter = match plan.set {
        None => plan.rx_filter,
        Some(setting) => match linux::set_card(&name, setting) {
            Ok(given) => super::accept_reply(given, serving)?,
            Err(error) if error.raw_os_error() == Some(libc::EPERM) => {
                return Err(Refusal::NotPermitted)
            }
            Err(error) => return Err(Refusal::DriverRefused(errno(error))),
        },
    };
    let phc =
        linux::Phc::open(plan.phc_index, steer).map_err(|e| Refusal::ClockUnreadable(errno(e)))?;
    linux::enable_timestamping(event, true).map_err(|e| Refusal::DriverRefused(errno(e)))?;
    Ok(Hardware::new(
        Box::new(phc),
        plan.phc_index,
        rx_filter,
        plan.one_step_capable,
        steer,
    ))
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

    fn card(offset_ns: f64, rate: f64, steer: bool) -> (Hardware, Arc<Mutex<FakeState>>) {
        let state = Arc::new(Mutex::new(FakeState {
            offset_ns,
            rate,
            ..FakeState::default()
        }));
        let hardware = Hardware::new(
            Box::new(FakeCard {
                state: state.clone(),
            }),
            0,
            super::super::FILTER_PTP_V2_L4_EVENT,
            false,
            steer,
        );
        (hardware, state)
    }

    #[test]
    fn a_card_stamp_is_brought_onto_the_local_clock() {
        let (hardware, state) = card(5e14, 40e-6, false);
        for n in 1..=30i64 {
            let arrival = n * 125_000_000;
            let raw = recover(&state).phc(arrival);
            // Read 200 µs after the arrival.
            recover(&state).now_local = arrival + 200_000;
            let local = hardware.arrival(raw).unwrap();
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
            let local = hardware.arrival(raw).unwrap();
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
}
