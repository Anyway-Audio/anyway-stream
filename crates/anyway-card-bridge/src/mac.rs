// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! The Anyway Card on macOS: its owner side ([`MacCard`]), its
//! real-time side as the engine drives it ([`RtCard`]), the Mach host clock
//! it is timed in, and the Mach thread policy the real-time thread leaves
//! real time by. macOS only.

use std::cell::Cell;
use std::sync::OnceLock;
use std::time::Duration;

use anyway_card::{
    control, AttachError, Card, CardTime, ClockTarget, Reconfigured, DEFAULT_INPUT_LEAD,
    DEFAULT_OUTPUT_LAG,
};
use anyway_stream::net::local_now_ns;

use crate::host::{CardError, CardHost, OwnError};
use crate::line::{CardHealth, CardIo, Reattach, Reattached, Stale};
use crate::rules::card_idle;

/// The most channels the Mac's card has, each way (the driver's own
/// limit, `anyway_card_layout::MAX_CHANNELS`).
const MOST_CHANNELS: usize = 256;

/// Frames the ring of the card's outputs holds
/// (`anyway_card_layout::RING_FRAMES`, part of the shared layout: 171 ms at
/// 48 kHz, 43 ms at 192 kHz).
const RING_FRAMES: u64 = 8_192;

/// How long the card may take to change its size before start.
const RESIZE_NS: i64 = 5_000_000_000;

/// The Anyway Card for macOS, owned by this process: the
/// [`CardHost`] of [`MacBridge`](crate::MacBridge).
///
/// It holds the card (the shared memory, which is the claim) until
/// [`CardHost::io`] hands it to the real-time side; from then on its
/// resizes and renames go to Core Audio's controls of the card and return
/// once Core Audio took them, and the real-time side keeps the claim alive.
/// Its heartbeat ([`CardHost::beat`]) is the card's: another program may
/// take a card whose owner is silent for 2 s.
pub struct MacCard {
    /// The card, until handed to the real-time side.
    card: Option<Card>,
    /// The card's (inputs, outputs) when it was handed over.
    handed: (usize, usize),
}

/// Asks the card for `call`. (In this crate's tests no call reaches the
/// card: one panics, on the thread that made it.)
fn on_card<T>(call: impl FnOnce() -> T) -> T {
    if cfg!(test) {
        panic!("a test asked the card");
    }
    call()
}

/// Core Audio's refusal of a control call, in its words.
fn refused(error: control::ControlError) -> CardError {
    CardError::refused(error.to_string())
}

impl MacCard {
    /// Waits (up to 5 s, the heartbeat kept up) for `card`, which was
    /// asked for `want`, to be attached again with it.
    fn wait_for_size(card: &mut Card, want: (usize, usize)) -> Result<(), CardError> {
        let give_up = local_now_ns() + RESIZE_NS;
        while local_now_ns() < give_up {
            // It does nothing until the card is ours again.
            card.publish_clock(1.0);
            std::thread::sleep(Duration::from_millis(100));
            match card.reattach() {
                Ok(()) if Card::channels(card) == want => return Ok(()),
                Ok(()) => {}
                Err(AttachError::Busy { pid }) => return Err(CardError::owned(Some(pid))),
                Err(_) => {}
            }
        }
        Err(CardError::timed_out())
    }
}

/// The rate the Anyway Card runs at: its plug-in's only rate
/// (`SAMPLE_RATE` of `macos-driver/layout`), and so the only one
/// [`CardHost::set_rate`] takes of it (the trait's default refusal). A
/// card at other rates needs the plug-in to offer them first.
pub(crate) const MAC_RATE: u32 = crate::rules::CARD_RATE;

impl CardHost for MacCard {
    type Io = RtCard;

    fn rate(&self) -> u32 {
        MAC_RATE
    }

    /// [`OwnError::Missing`] when the driver is not installed.
    fn own() -> Result<MacCard, OwnError> {
        on_card(|| {
            if !control::installed() {
                return Err(OwnError::Missing);
            }
            let card = Card::own().map_err(|error| match error {
                AttachError::NotInstalled => OwnError::Missing,
                AttachError::Busy { pid } => OwnError::Owned { pid: Some(pid) },
                error => OwnError::Other(error.to_string()),
            })?;
            Ok(MacCard {
                card: Some(card),
                handed: (0, 0),
            })
        })
    }

    /// After [`CardHost::io`]: the channels it had then.
    fn channels(&self) -> (usize, usize) {
        self.card.as_ref().map_or(self.handed, Card::channels)
    }

    fn most_channels(&self) -> usize {
        MOST_CHANNELS
    }

    /// Before start it waits up to 5 s for the card to come back with the
    /// size: [`CardError::TimedOut`] if it did not come, and
    /// [`CardError::Owned`] if another program took the card meanwhile.
    fn set_channels(&mut self, inputs: usize, outputs: usize) -> Result<(), CardError> {
        on_card(|| control::set_channels(inputs as u32, outputs as u32)).map_err(refused)?;
        match &mut self.card {
            Some(card) => MacCard::wait_for_size(card, (inputs, outputs)),
            None => Ok(()),
        }
    }

    /// Names apply at once and leave the card as it is (not stale); the
    /// channels not given keep their names.
    fn set_names(
        &mut self,
        inputs: &[(u32, String)],
        outputs: &[(u32, String)],
    ) -> Result<(), CardError> {
        on_card(|| control::set_names(inputs, outputs)).map_err(refused)
    }

    fn clear_names(&mut self) -> Result<(), CardError> {
        on_card(control::clear_names).map_err(refused)
    }

    /// Publishes the card's clock as its owner's heartbeat, while it holds
    /// the card.
    fn beat(&self) {
        if let Some(card) = &self.card {
            card.publish_clock(1.0);
        }
    }

    fn io(&mut self) -> Result<RtCard, CardError> {
        let card = self
            .card
            .take()
            .ok_or_else(|| CardError::other("the card was handed over already"))?;
        self.handed = Card::channels(&card);
        // Read once, on this thread, before the real-time thread starts.
        timebase();
        Ok(RtCard::new(card))
    }
}

/// The Mach timebase (numerator, denominator: ns = ticks * numer / denom),
/// read once on the main thread before the real-time thread starts.
static TIMEBASE: OnceLock<(u32, u32)> = OnceLock::new();

#[repr(C)]
struct Timebase {
    numer: u32,
    denom: u32,
}

extern "C" {
    fn mach_timebase_info(info: *mut Timebase) -> i32;
    fn mach_absolute_time() -> u64;
}

pub(crate) fn timebase() -> (u32, u32) {
    *TIMEBASE.get_or_init(|| {
        let mut tb = Timebase { numer: 0, denom: 0 };
        // SAFETY: writes one Timebase.
        let status = unsafe { mach_timebase_info(&mut tb) };
        if status != 0 || tb.numer == 0 || tb.denom == 0 {
            (1, 1)
        } else {
            (tb.numer, tb.denom)
        }
    })
}

/// Host ticks (`mach_absolute_time`) for a time of
/// [`local_now_ns`](anyway_stream::net::local_now_ns).
///
/// On macOS that clock is `CLOCK_UPTIME_RAW`, which the system documents as
/// `mach_absolute_time` converted by the timebase: one counter, stopping in sleep
/// alike, so the conversion is exact (to a tick) with no offset to sample.
fn ns_to_ticks(ns: i64, (numer, denom): (u32, u32)) -> u64 {
    let ticks = (ns.max(0) as i128 * denom as i128 + numer as i128 / 2) / numer as i128;
    ticks as u64
}

/// The card on the real-time thread. Its time is read with the layout's
/// real-time read, which gives up after a few tries while the plug-in is
/// writing it rather than spin; a read that gave up is taken as the last
/// good one, whose line the card runs on until the next. (A give-up read
/// as all zeros would put the card at frame 0 and unlock the line.)
pub struct RtCard {
    card: Card,
    last: Cell<CardTime>,
    /// The plug-in's count of missed input frames when this owner took
    /// the card: the plug-in counts for as long as it lives, whoever read
    /// the card before, and `health` reports what was missed since (see
    /// `missing_since`).
    missing_at_start: Cell<u64>,
    /// Host ticks a second, from the timebase.
    ticks_per_second: f64,
}

impl RtCard {
    /// Off the real-time thread: reads the card's time the patient way.
    pub(crate) fn new(card: Card) -> RtCard {
        let last = Cell::new(card.time());
        let missing_at_start = Cell::new(card.input_missing());
        let (numer, denom) = timebase();
        let ticks_per_second = 1e9 * denom as f64 / numer as f64;
        RtCard {
            card,
            last,
            missing_at_start,
            ticks_per_second,
        }
    }

    /// The card's latest zero timestamp, or the last good one.
    fn time(&self) -> CardTime {
        latest_time(self.card.time_rt(), &self.last)
    }

    /// After a reattach, off the real-time thread: the time afresh.
    fn reread(&self) {
        self.last.set(self.card.time());
        // A change of the card's size zeroes the plug-in's counter: what
        // it counts from then on is all this owner's.
        if self.card.input_missing() < self.missing_at_start.get() {
            self.missing_at_start.set(0);
        }
    }
}

impl Reattach for RtCard {
    fn reattach(&mut self) -> Reattached {
        match self.card.reattach() {
            Ok(()) => {
                self.reread();
                let (inputs, outputs) = Card::channels(&self.card);
                Reattached::Counts(inputs, outputs)
            }
            Err(AttachError::Busy { pid }) => Reattached::Busy(Some(pid)),
            Err(_) => Reattached::Unavailable,
        }
    }
}

/// The time read if it was, else the last good one; keeps the latest good.
fn latest_time(read: Option<CardTime>, last: &Cell<CardTime>) -> CardTime {
    if let Some(time) = read {
        last.set(time);
    }
    last.get()
}

/// The card's frame at a local time on the line of zero timestamp `time`,
/// at the host ticks of that time.
fn frame_on(time: CardTime, local_ns: i64) -> f64 {
    if time.ticks_per_frame.is_finite() && time.ticks_per_frame > 0.0 {
        time.frame_at(ns_to_ticks(local_ns, timebase()))
    } else {
        // No zero timestamp yet: the card stands at its frame.
        time.frame as f64
    }
}

/// The card, as the bridge sees it.
impl CardIo for RtCard {
    fn channels(&self) -> (usize, usize) {
        Card::channels(&self.card)
    }

    fn input_lead(&self) -> u32 {
        DEFAULT_INPUT_LEAD as u32
    }

    fn output_lag(&self) -> u32 {
        DEFAULT_OUTPUT_LAG as u32
    }

    fn frame_at(&self, local_ns: i64) -> f64 {
        frame_on(self.time(), local_ns)
    }

    fn publish_line(&self, local_ns: i64, frame: f64, ratio: f64) {
        self.card.publish_target(ClockTarget {
            host_ticks: ns_to_ticks(local_ns, timebase()),
            frame,
            ratio,
        });
    }

    fn write_input(&self, frame: u64, samples: &[f32]) -> Result<(), Stale> {
        Card::write_input(&self.card, frame, samples).map_err(|Reconfigured| Stale)
    }

    fn read_output(&self, frame: u64, out: &mut [f32]) -> Result<usize, Stale> {
        Card::read_output(&self.card, frame, out).map_err(|Reconfigured| Stale)
    }

    fn oldest_output(&self, _: u64) -> u64 {
        self.card.status().output_head.saturating_sub(RING_FRAMES)
    }

    /// The input frames the plug-in missed since this owner took the card
    /// (not those an earlier program left it counting), and whether the
    /// card's clock is still: its latest zero timestamp is old by the host clock (see
    /// [`card_idle`]).
    fn health(&self) -> CardHealth {
        let input_missing = missing_since(self.missing_at_start.get(), self.card.input_missing());
        // SAFETY: reads the host clock.
        let now_ticks = unsafe { mach_absolute_time() };
        let idle = card_idle(self.time().host_ticks, now_ticks, self.ticks_per_second);
        CardHealth::new(input_missing, idle)
    }
}

/// The input frames missed since the owner took the card: the plug-in's
/// count `now` less its count `at_start`. A count below the start means
/// the plug-in zeroed it since (the card changed size), so all of it is
/// the owner's.
fn missing_since(at_start: u64, now: u64) -> u64 {
    if now >= at_start {
        now - at_start
    } else {
        now
    }
}

/// Puts the calling thread back on the ordinary policy, for work that may
/// block or allocate. Mach's standard policy takes no settings.
pub(crate) fn leave_real_time() {
    const THREAD_STANDARD_POLICY: u32 = 1;
    extern "C" {
        fn mach_thread_self() -> u32;
        fn mach_port_deallocate(task: u32, name: u32) -> i32;
        static mach_task_self_: u32;
        fn thread_policy_set(thread: u32, flavor: u32, info: *mut u32, count: u32) -> i32;
    }
    let mut none = 0u32;
    // SAFETY: sets the policy of the calling thread and frees the port
    // name mach_thread_self gave.
    unsafe {
        let thread = mach_thread_self();
        thread_policy_set(thread, THREAD_STANDARD_POLICY, &mut none, 0);
        mach_port_deallocate(mach_task_self_, thread);
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::Ordering;
    use std::sync::Arc;

    use anyway_stream::clock::ClockModel;
    use anyway_stream::net::local_now_ns;

    use super::*;
    use crate::rt::{Capacity, Clock, Engine, Shared};

    const PTP_NOW: i64 = 1_797_000_000_000_000_000;
    const START: i64 = 6_000_000_000;
    const MS: i64 = 1_000_000;

    #[test]
    fn missed_frames_are_counted_from_when_the_owner_took_the_card() {
        // What an earlier reader left on the plug-in's counter is not ours.
        assert_eq!(missing_since(1_821_184, 1_821_184), 0);
        assert_eq!(missing_since(1_821_184, 1_821_232), 48);
        assert_eq!(missing_since(0, 17), 17);
        // The plug-in zeroed its counter (the card changed size): all of
        // the new count is ours.
        assert_eq!(missing_since(1_821_184, 5), 5);
    }

    #[test]
    fn the_macs_card_reads_receives_at_least_288_frames_behind() {
        // The command (`anyway card`) keeps a copy of this rule for its
        // --link-offset-ms note: the card's default input lead, a packet
        // and 2 ms, 288 frames (6 ms).
        assert_eq!(
            crate::rt::least_delay(
                anyway_card::DEFAULT_INPUT_LEAD as u32,
                crate::CardFormat::DEFAULT
            ),
            288
        );
    }

    fn model(drift: f64) -> ClockModel {
        ClockModel {
            local_ref: START,
            ptp_ref: PTP_NOW,
            drift,
        }
    }

    #[test]
    fn the_engines_fake_card_has_the_mac_cards_lead_and_lag() {
        // `rt`'s tests run on every system with a fake card of these.
        assert_eq!((DEFAULT_INPUT_LEAD, DEFAULT_OUTPUT_LAG), (144, 48));
    }

    #[test]
    fn local_time_becomes_host_ticks_exactly() {
        // Apple silicon: 125/3 ns a tick.
        assert_eq!(ns_to_ticks(0, (125, 3)), 0);
        assert_eq!(ns_to_ticks(1_000_000_000, (125, 3)), 24_000_000);
        assert_eq!(ns_to_ticks(125, (125, 3)), 3);
        assert_eq!(ns_to_ticks(41, (125, 3)), 1);
        // Intel: a tick is a nanosecond.
        assert_eq!(ns_to_ticks(123_456_789, (1, 1)), 123_456_789);
        // Large times keep their precision.
        let day = 86_400 * 1_000_000_000i64;
        assert_eq!(ns_to_ticks(day * 365, (125, 3)), 24_000_000 * 86_400 * 365);
        assert_eq!(ns_to_ticks(-5, (125, 3)), 0);
    }

    #[test]
    fn the_local_clock_is_the_host_clock() {
        // Read in close order, the two agree within the reads' spacing.
        for _ in 0..10 {
            // SAFETY: reads the host clock.
            let before = unsafe { mach_absolute_time() };
            let ticks = ns_to_ticks(local_now_ns(), timebase());
            let after = unsafe { mach_absolute_time() };
            let slack = 2 * 24_000; // 2 ms, at most, in ticks of 1/24 MHz
            assert!(
                ticks + slack >= before && ticks <= after + slack,
                "{before} {ticks} {after}"
            );
        }
    }

    #[test]
    fn a_card_time_read_that_gave_up_is_the_last_good_one() {
        let good = CardTime {
            host_ticks: 24_000_000,
            frame: 48_000,
            ticks_per_frame: 500.0,
        };
        let last = Cell::new(CardTime {
            host_ticks: 0,
            frame: 0,
            ticks_per_frame: 0.0,
        });
        assert_eq!(latest_time(Some(good), &last), good);
        assert_eq!(latest_time(None, &last), good);
        let at = 2_000_000_000;
        let frame = frame_on(latest_time(None, &last), at);
        assert!(frame.is_finite());
        assert_eq!(frame, good.frame_at(ns_to_ticks(at, timebase())));
    }

    /// A card running on this Mac's clock at exactly 48 kHz, as a card with
    /// no owner does (it takes no published line), whose time reads give up
    /// on every third try.
    struct FlakyCard {
        tries: Cell<u64>,
        last: Cell<CardTime>,
        /// A give-up read as all zeros, as Card::time gives after its tries.
        as_zeros: bool,
    }

    impl FlakyCard {
        /// Its zero timestamp: frame 2,000,000 at START.
        fn card_time(&self) -> CardTime {
            let (numer, denom) = timebase();
            CardTime {
                host_ticks: ns_to_ticks(START, (numer, denom)),
                frame: 2_000_000,
                ticks_per_frame: 1e9 * denom as f64 / numer as f64 / MAC_RATE as f64,
            }
        }
    }

    impl CardIo for FlakyCard {
        fn channels(&self) -> (usize, usize) {
            (6, 4)
        }
        fn input_lead(&self) -> u32 {
            DEFAULT_INPUT_LEAD as u32
        }
        fn output_lag(&self) -> u32 {
            DEFAULT_OUTPUT_LAG as u32
        }
        fn frame_at(&self, local_ns: i64) -> f64 {
            let tries = self.tries.get() + 1;
            self.tries.set(tries);
            let read = (!tries.is_multiple_of(3)).then(|| self.card_time());
            let time = match (read, self.as_zeros) {
                (None, true) => CardTime {
                    host_ticks: 0,
                    frame: 0,
                    ticks_per_frame: 0.0,
                },
                (read, _) => latest_time(read, &self.last),
            };
            frame_on(time, local_ns)
        }
        fn publish_line(&self, _: i64, _: f64, _: f64) {}
        fn write_input(&self, _: u64, _: &[f32]) -> Result<(), Stale> {
            Ok(())
        }
        fn read_output(&self, _: u64, out: &mut [f32]) -> Result<usize, Stale> {
            out.fill(0.0);
            Ok(out.len() / 4)
        }
    }

    #[test]
    fn card_time_reads_that_give_up_neither_resync_nor_unlock_the_line() {
        let resyncs = |as_zeros: bool| {
            let shared = Arc::new(Shared::new(Capacity::default()));
            let card = FlakyCard {
                tries: Cell::new(0),
                last: Cell::new(CardTime {
                    host_ticks: 0,
                    frame: 0,
                    ticks_per_frame: 0.0,
                }),
                as_zeros,
            };
            card.last.set(card.card_time());
            let mut engine: Engine<FlakyCard> = Engine::new(
                card,
                Clock::Fixed(model(0.0)),
                Capacity::default(),
                shared.clone(),
                MOST_CHANNELS,
            )
            .unwrap();
            let mut now = START;
            let mut locked_at = None;
            for ms in 0..20_000 {
                now += MS;
                engine.tick(now).unwrap();
                if locked_at.is_none() && shared.line_state.load(Ordering::Relaxed) == 2 {
                    locked_at = Some(ms);
                }
            }
            (
                locked_at,
                shared.resyncs.load(Ordering::Relaxed),
                shared.line_state.load(Ordering::Relaxed),
            )
        };
        let (locked_at, resyncs_kept, state) = resyncs(false);
        assert!(locked_at.is_some());
        assert_eq!((resyncs_kept, state), (0, 2));
        // Read as zeros instead, the give-ups keep it from locking at all.
        let (locked_at, resyncs, _) = resyncs(true);
        assert!(
            locked_at.is_none() || resyncs > 0,
            "{locked_at:?} {resyncs}"
        );
    }
}
