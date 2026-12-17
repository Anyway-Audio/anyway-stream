// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! Detects a synchronisation failure: a stream timed by this network's PTP
//! whose sender's clock is not that time (AES67-2023 clause 8.2, PICS
//! 8.2-6: a receiver that connects on a matching domain with another
//! grandmaster, or with references not known traceable, should be ready
//! for its synchronisation to fail).
//!
//! What is measured is each packet's transit by PTP: its arrival, read on
//! the PTP clock, less the PTP time its timestamp stands for. With a common
//! clock the floor of the transit (the earliest packets of each second) is
//! flat but for steps when the route changes; with a wrong clock it ramps
//! at the difference of the two clocks. The test is the stream clock's own
//! (see [`crate::stream_clock`]): the smallest transit of each second, then
//! the median of the slopes between seconds 30 apart, which the network's
//! delays (minima) and a change of route (the median, and the slopes across
//! a step left out) hardly move.
//!
//! A failure is declared when, over a full history of [`HISTORY_WINDOWS`]
//! seconds:
//! - the median slope is over [`SYNC_FAILURE_PPM`], and
//! - the floor has moved more than [`SYNC_FAILURE_MOVE_NS`] since the
//!   history began, the same way,
//! - in [`CONFIRM_WINDOWS`] seconds in a row.
//!
//! The history starts again on any step or relock of the PTP time (its
//! generation), a loss of lock and a change of grandmaster, and then no
//! second is counted for [`SETTLE_HOLD_NS`] while the servo settles. The
//! same hold runs from the lock itself where its time is known (a PTP
//! service's), so a stream started just after a lock is not judged on the
//! servo's settling either; a host's clock gives no lock time and is
//! judged from its first second. A
//! second during which the lock's jitter was over [`NOISY_LOCK_NS`] (the
//! limit under which a stream is timed by PTP at all) is left out.
//!
//! **The thresholds are provisional**: [`SYNC_FAILURE_PPM`] (10 ppm),
//! [`SYNC_FAILURE_MOVE_NS`] (2 ms), [`STEP_BAND_NS`] (1 ms) and
//! [`SETTLE_HOLD_NS`] (60 s) are proposals that suit a LAN, where the
//! seconds' minima are clean to microseconds. They are to be set from
//! measurement on wide-area paths (stage W0 of the WAN study), where the
//! median's own noise is of the order of 10 ppm.
//!
//! The floor's movement is measured from the first second counted since
//! the history last started again, not within the sliding 120 s: a
//! difference just over 10 ppm moves the floor only 1.2 ms in 120 s, and
//! is found once it has moved 2 ms since the reset.
//!
//! What it catches, at the proposed thresholds (arithmetic, and the tests
//! here): a 50 ppm difference at about 122 s after the history began, which
//! is before the first late audio at a 10 ms network allowance (about 200
//! s); just over 10 ppm only once the floor has moved 2 ms (11 ppm: about
//! 184 s). A difference of 10 ppm or less is not reported. Two route
//! changes within 120 s that are not seen as steps can still bias the
//! median.

use std::collections::VecDeque;

/// The median slope over which the clocks are taken to differ, in parts
/// per million. Provisional (see the module's description).
pub const SYNC_FAILURE_PPM: f64 = 10.0;
/// How far the transit's floor must have moved since the history began, in
/// nanoseconds. Provisional (see the module's description).
pub const SYNC_FAILURE_MOVE_NS: i64 = 2_000_000;
/// The seconds of history a decision needs: all of them. With slopes 30
/// apart, one step in the floor spoils up to 30 of the 90 slopes, a
/// minority, only from 91 seconds up.
pub const HISTORY_WINDOWS: usize = 120;
/// Seconds in a row that must say so before a failure is declared.
pub const CONFIRM_WINDOWS: u32 = 3;
/// The time no second is counted after the PTP time stepped, relocked or
/// changed grandmaster, while its servo settles, in nanoseconds.
/// Provisional: how long this crate's follower takes to settle was not
/// measured.
pub const SETTLE_HOLD_NS: i64 = 60_000_000_000;
/// A lock with more jitter than this, in nanoseconds, is not one a stream
/// is timed by ([`crate::receive_session::Why::NoisyLock`]); seconds while
/// it is so are left out.
pub const NOISY_LOCK_NS: f64 = 1_000_000.0;
/// A second whose floor is further than this from the floor before it is
/// a step (a change of route) if three in a row are, in
/// nanoseconds. Provisional: the band the network's delay leaves the
/// seconds' minima in, on a LAN well under this.
pub const STEP_BAND_NS: i64 = 1_000_000;

/// One second of history.
const WINDOW_NS: i64 = 1_000_000_000;
/// Slopes are taken between seconds this far apart.
const LAG: usize = 30;
/// Fewer slopes than this left once those across a step are dropped, and
/// nothing is decided.
const MIN_SLOPES: usize = 60;
/// Seconds in a row beyond the band that make a step.
const STEP_WINDOWS: u32 = 3;

/// What the PTP clock a stream is timed by says of itself, for each packet.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct PtpState {
    /// Goes up when the time steps or relocks (see
    /// [`crate::ptp_service::StatusSnapshot::generation`]).
    pub(crate) generation: u64,
    /// Whether it has a time to give.
    pub(crate) locked: bool,
    /// The lock's jitter, in nanoseconds (0 where it is not known).
    pub(crate) jitter_ns: f64,
    /// The grandmaster followed, as its identity's eight bytes.
    pub(crate) grandmaster: Option<u64>,
    /// When (local time) the clock last locked or relocked, where that is
    /// known: no second is counted until [`SETTLE_HOLD_NS`] after it, so a
    /// stream started just after a lock is not judged on the servo's
    /// settling.
    pub(crate) locked_since_ns: Option<i64>,
}

impl PtpState {
    /// A host's own clock: no steps, jitter or grandmaster known; locked
    /// when it has a time.
    pub(crate) fn host(locked: bool) -> PtpState {
        PtpState {
            generation: 0,
            locked,
            jitter_ns: 0.0,
            grandmaster: None,
            locked_since_ns: None,
        }
    }
}

/// One closed second: when it began (local time), its smallest transit,
/// and whether a step was found between it and the second before.
#[derive(Clone, Copy, Debug)]
struct Window {
    at_ns: i64,
    floor_ns: i64,
    step_before: bool,
}

/// See the module's description. Allocates only when made.
#[derive(Debug)]
pub(crate) struct SyncWatch {
    /// Where the current second began, and its smallest transit so far.
    window_start: Option<i64>,
    window_min: Option<i64>,
    /// Whether the lock was noisy at some packet of this second.
    window_noisy: bool,
    history: VecDeque<Window>,
    slopes: Vec<f64>,
    /// The floor seconds are compared with to find a step.
    level: Option<i64>,
    /// Seconds in a row beyond the band, and the floor of the first.
    off: u32,
    off_floor: i64,
    /// The floor of the first second counted since the history began.
    first_floor: Option<i64>,
    /// Seconds in a row that said the clocks differ.
    over: u32,
    /// No second is counted before this (local time).
    hold_until: Option<i64>,
    /// The PTP clock's state at the last packet.
    last: Option<PtpState>,
    fired: bool,
}

impl Default for SyncWatch {
    fn default() -> Self {
        Self::new()
    }
}

impl SyncWatch {
    pub(crate) fn new() -> Self {
        SyncWatch {
            window_start: None,
            window_min: None,
            window_noisy: false,
            history: VecDeque::with_capacity(HISTORY_WINDOWS),
            slopes: Vec::with_capacity(HISTORY_WINDOWS),
            level: None,
            off: 0,
            off_floor: 0,
            first_floor: None,
            over: 0,
            hold_until: None,
            last: None,
            fired: false,
        }
    }

    /// Starts the history again, with no hold: for a sender that restarted
    /// or a stream re-anchored or retimed. Allocates nothing.
    pub(crate) fn reset(&mut self) {
        self.window_start = None;
        self.window_min = None;
        self.window_noisy = false;
        self.history.clear();
        self.slopes.clear();
        self.level = None;
        self.off = 0;
        self.off_floor = 0;
        self.first_floor = None;
        self.over = 0;
        self.hold_until = None;
        self.fired = false;
    }

    /// Starts the history again and counts nothing for
    /// [`SETTLE_HOLD_NS`] from `now_ns`: the PTP time changed under it.
    fn reset_holding(&mut self, now_ns: i64) {
        self.reset();
        self.hold_until = Some(now_ns + SETTLE_HOLD_NS);
    }

    /// How many seconds the history holds.
    #[cfg(test)]
    pub(crate) fn windows(&self) -> usize {
        self.history.len()
    }

    /// One packet taken at `now_ns` (local time), its transit by PTP in
    /// nanoseconds (`None`: the PTP clock had no time for it), and the PTP
    /// clock's state. A failure, when it is declared: the sender's clock
    /// against PTP, in parts per million, positive when it runs fast.
    /// Declared once until the history starts again. Allocates nothing.
    pub(crate) fn packet(
        &mut self,
        now_ns: i64,
        transit_ns: Option<i64>,
        ptp: PtpState,
    ) -> Option<f64> {
        // The PTP time changed under the history: a step or relock (a new
        // generation), another grandmaster, or no lock.
        let changed = self.last.is_some_and(|last| {
            last.generation != ptp.generation || last.grandmaster != ptp.grandmaster
        });
        self.last = Some(ptp);
        let Some(transit_ns) = transit_ns.filter(|_| ptp.locked) else {
            // Held from the lock's return, however long it is gone.
            self.reset_holding(now_ns);
            return None;
        };
        if changed {
            self.reset_holding(now_ns);
        }
        let start = *self.window_start.get_or_insert(now_ns);
        let mut found = None;
        if now_ns - start >= WINDOW_NS {
            found = self.close_window(start);
            self.window_start = Some(now_ns);
        }
        if self.window_min.is_none_or(|least| transit_ns < least) {
            self.window_min = Some(transit_ns);
        }
        if ptp.jitter_ns > NOISY_LOCK_NS {
            self.window_noisy = true;
        }
        found
    }

    /// Ends the second that began at `start_ns`: counted, unless the lock
    /// was noisy in it or the history is held; then judged.
    fn close_window(&mut self, start_ns: i64) -> Option<f64> {
        let least = self.window_min.take();
        let noisy = std::mem::take(&mut self.window_noisy);
        let settling = self
            .last
            .and_then(|ptp| ptp.locked_since_ns)
            .is_some_and(|since| start_ns < since.saturating_add(SETTLE_HOLD_NS));
        let held = settling || self.hold_until.is_some_and(|until| start_ns < until);
        let floor_ns = least?;
        if noisy || held {
            return None;
        }
        self.hold_until = None;
        if self.history.len() == HISTORY_WINDOWS {
            self.history.pop_front();
        }
        let step_before = self.note_floor(floor_ns);
        self.history.push_back(Window {
            at_ns: start_ns,
            floor_ns,
            step_before,
        });
        self.first_floor.get_or_insert(floor_ns);
        self.judge()
    }

    /// Follows the floor second by second; true when this second completes
    /// a step (found [`STEP_WINDOWS`] seconds in a row beyond the band, all
    /// alike), which is then marked where it began.
    fn note_floor(&mut self, floor_ns: i64) -> bool {
        let Some(level) = self.level else {
            self.level = Some(floor_ns);
            return false;
        };
        let beyond = (floor_ns - level).abs() > STEP_BAND_NS;
        let alike = self.off == 0 || (floor_ns - self.off_floor).abs() <= STEP_BAND_NS;
        if !beyond {
            // Back within the band: what was beyond was the network's
            // delay, not a step.
            self.off = 0;
            self.level = Some(floor_ns);
            return false;
        }
        if !alike {
            self.off = 0;
        }
        if self.off == 0 {
            self.off_floor = floor_ns;
        }
        self.off += 1;
        if self.off < STEP_WINDOWS {
            return false;
        }
        // A step: marked at its first second, now in the history.
        let first = self.history.len() + 1 - STEP_WINDOWS as usize;
        if let Some(window) = self.history.get_mut(first) {
            window.step_before = true;
        }
        self.off = 0;
        self.level = Some(floor_ns);
        // This second is not the step's first unless STEP_WINDOWS is 1.
        STEP_WINDOWS == 1
    }

    /// Whether the full history says the clocks differ, in enough seconds
    /// in a row: the sender's rate against PTP in parts per million, once.
    fn judge(&mut self) -> Option<f64> {
        let count = self.history.len();
        if count < HISTORY_WINDOWS {
            return None;
        }
        // Seconds still beyond the band (a step not yet confirmed) are
        // taken as one, from the first of them.
        let pending_from = (self.off > 0).then(|| count - self.off as usize);
        self.slopes.clear();
        for from in 0..count - LAG {
            let to = from + LAG;
            let spans_step = (from + 1..=to).any(|n| self.history[n].step_before)
                || pending_from.is_some_and(|first| from < first && first <= to);
            if spans_step {
                continue;
            }
            let (a, b) = (self.history[from], self.history[to]);
            self.slopes
                .push((b.floor_ns - a.floor_ns) as f64 / (b.at_ns - a.at_ns) as f64);
        }
        let moved = self.history[count - 1].floor_ns - self.first_floor.unwrap_or(0);
        let differs = if self.slopes.len() < MIN_SLOPES {
            None
        } else {
            self.slopes.sort_unstable_by(f64::total_cmp);
            let slope = self.slopes[self.slopes.len() / 2];
            let fast = slope.abs() * 1e6 > SYNC_FAILURE_PPM;
            let far = moved.abs() > SYNC_FAILURE_MOVE_NS;
            // A floor that rises is a sender that is slow.
            (fast && far && (slope > 0.0) == (moved > 0)).then_some(-slope * 1e6)
        };
        match differs {
            Some(ppm) => {
                self.over += 1;
                if self.over >= CONFIRM_WINDOWS && !self.fired {
                    self.fired = true;
                    return Some(ppm);
                }
            }
            None => self.over = 0,
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MS: i64 = 1_000_000;
    const S: i64 = 1_000_000_000;

    struct Lcg(u64);
    impl Lcg {
        fn next(&mut self) -> f64 {
            self.0 = self
                .0
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            (self.0 >> 11) as f64 / (1u64 << 53) as f64
        }
    }

    /// The network's delay: a floor, most packets a little above it, one
    /// in five up to `burst_ns` above.
    #[derive(Clone, Copy)]
    struct Pdv {
        base_ns: i64,
        small_ns: i64,
        burst_ns: i64,
    }

    /// A wired LAN: 1 ms through the stack, 50 µs of queueing, bursts to
    /// 2 ms.
    const LAN: Pdv = Pdv {
        base_ns: MS,
        small_ns: 50_000,
        burst_ns: 2 * MS,
    };
    /// A wide-area path: 20 ms, half a millisecond of queueing, bursts to
    /// 30 ms (illustrative; W0 measures real ones).
    const WAN: Pdv = Pdv {
        base_ns: 20 * MS,
        small_ns: MS / 2,
        burst_ns: 30 * MS,
    };

    /// A sender whose clock runs `ppm` against PTP, sending a packet each
    /// millisecond of its own clock, over a path with `pdv` and a route
    /// that adds `step_ns` from `step_at_ns`.
    struct Sim {
        ppm: f64,
        pdv: Pdv,
        rng: Lcg,
        steps: Vec<(i64, i64)>,
    }

    impl Sim {
        fn new(ppm: f64, pdv: Pdv) -> Sim {
            Sim {
                ppm,
                pdv,
                rng: Lcg(11),
                steps: Vec::new(),
            }
        }
        fn step(mut self, at_ns: i64, by_ns: i64) -> Sim {
            self.steps.push((at_ns, by_ns));
            self
        }
        /// Packet k: when it arrives by PTP (which local time is, here),
        /// and its transit by PTP.
        fn packet(&mut self, k: i64) -> (i64, i64) {
            let stamped = k * MS;
            let sent = (stamped as f64 / (1.0 + self.ppm * 1e-6)).round() as i64;
            let span = if self.rng.next() < 0.2 {
                self.pdv.burst_ns
            } else {
                self.pdv.small_ns
            };
            let routed: i64 = self
                .steps
                .iter()
                .filter(|(at, _)| sent >= *at)
                .map(|(_, by)| by)
                .sum();
            let arrival = sent + self.pdv.base_ns + routed + (self.rng.next() * span as f64) as i64;
            (arrival, arrival - stamped)
        }
    }

    const LOCKED: PtpState = PtpState {
        generation: 1,
        locked: true,
        jitter_ns: 20_000.0,
        grandmaster: Some(7),
        locked_since_ns: None,
    };

    /// Runs packets from..to, the PTP state given by `ptp` for each
    /// arrival; the first declaration, as (arrival, ppm).
    fn run(
        watch: &mut SyncWatch,
        sim: &mut Sim,
        from_s: i64,
        to_s: i64,
        ptp: impl Fn(i64) -> PtpState,
    ) -> Option<(i64, f64)> {
        let mut found = None;
        for k in from_s * 1000..to_s * 1000 {
            let (arrival, transit) = sim.packet(k);
            let state = ptp(arrival);
            let transit = state.locked.then_some(transit);
            if let Some(ppm) = watch.packet(arrival, transit, state) {
                found = found.or(Some((arrival, ppm)));
            }
        }
        found
    }

    fn detect(ppm: f64, pdv: Pdv, seconds: i64) -> Option<(i64, f64)> {
        run(
            &mut SyncWatch::new(),
            &mut Sim::new(ppm, pdv),
            0,
            seconds,
            |_| LOCKED,
        )
    }

    #[test]
    fn a_sender_50_ppm_slow_is_caught_before_its_audio_is_late() {
        // Slow: its packets come later and later by PTP.
        let mut sim = Sim::new(-50.0, LAN);
        let mut watch = SyncWatch::new();
        let mut caught = None;
        let mut first_late = None;
        for k in 0..300_000 {
            let (arrival, transit) = sim.packet(k);
            if let Some(ppm) = watch.packet(arrival, Some(transit), LOCKED) {
                caught = caught.or(Some((arrival, ppm)));
            }
            // Played 10 ms after its timestamp, the network allowance.
            if transit > NETWORK_ALLOWANCE_NS && first_late.is_none() {
                first_late = Some(arrival);
            }
        }
        let (at, ppm) = caught.expect("caught");
        let late = first_late.expect("late at last");
        assert!(at < late, "caught at {at}, first late audio at {late}");
        assert!((120 * S..126 * S).contains(&at), "caught at {at}");
        assert!((ppm + 50.0).abs() < 2.0, "{ppm}");
    }

    const NETWORK_ALLOWANCE_NS: i64 = 10 * MS;

    #[test]
    fn a_fast_sender_is_caught_with_its_sign_and_size() {
        for (ppm, pdv) in [(50.0, LAN), (200.0, LAN), (-200.0, LAN), (50.0, WAN)] {
            let (at, said) = detect(ppm, pdv, 200).unwrap_or_else(|| panic!("{ppm} ppm"));
            assert!((120 * S..126 * S).contains(&at), "{ppm} ppm caught at {at}");
            assert!(
                (said - ppm).abs() < ppm.abs() * 0.05,
                "{ppm} ppm said as {said}"
            );
        }
    }

    #[test]
    fn nothing_is_decided_before_the_history_is_full() {
        let mut watch = SyncWatch::new();
        let mut sim = Sim::new(500.0, LAN);
        assert_eq!(run(&mut watch, &mut sim, 0, 119, |_| LOCKED), None);
        assert!(watch.windows() < HISTORY_WINDOWS);
        assert!(run(&mut watch, &mut sim, 119, 130, |_| LOCKED).is_some());
    }

    #[test]
    fn eleven_ppm_is_caught_once_the_floor_has_moved_2_ms() {
        // 2 ms at 11 ppm: 182 s.
        let (at, ppm) = detect(-11.0, LAN, 400).expect("caught");
        assert!((182 * S..186 * S).contains(&at), "caught at {at}");
        assert!((ppm + 11.0).abs() < 1.0, "{ppm}");
    }

    #[test]
    fn under_10_ppm_is_not_reported() {
        assert_eq!(detect(8.0, LAN, 1200), None);
        assert_eq!(detect(-8.0, LAN, 1200), None);
    }

    #[test]
    fn a_common_clock_never_trips_whatever_the_network() {
        for pdv in [LAN, WAN] {
            assert_eq!(detect(0.0, pdv, 1800), None);
        }
    }

    #[test]
    fn a_3_ms_route_step_does_not_trip() {
        for at_s in [60, 75, 90, 119, 150] {
            for by in [3 * MS, -3 * MS] {
                let mut sim = Sim::new(0.0, LAN).step(at_s * S, by);
                let found = run(&mut SyncWatch::new(), &mut sim, 0, 600, |_| LOCKED);
                assert_eq!(found, None, "a step of {by} ns at {at_s} s");
            }
        }
    }

    #[test]
    fn two_steps_the_same_way_within_the_history_do_not_trip() {
        // Between them, the slopes across a step are the majority: kept,
        // their median would read 100 ppm with the floor 6 ms on.
        for by in [3 * MS, -3 * MS] {
            let mut sim = Sim::new(0.0, LAN).step(40 * S, by).step(80 * S, by);
            let found = run(&mut SyncWatch::new(), &mut sim, 0, 600, |_| LOCKED);
            assert_eq!(found, None, "two steps of {by} ns");
        }
    }

    #[test]
    fn a_route_step_does_not_hide_a_real_difference() {
        // A step back towards where a slow sender's floor came from.
        let mut sim = Sim::new(-50.0, LAN).step(70 * S, -3 * MS);
        let (at, ppm) = run(&mut SyncWatch::new(), &mut sim, 0, 300, |_| LOCKED).expect("caught");
        assert!(at < 200 * S, "caught at {at}");
        assert!((ppm + 50.0).abs() < 2.5, "{ppm}");
    }

    /// The known weakness: two route changes within the history. Measured,
    /// not asserted; printed with --nocapture.
    #[test]
    fn two_route_flaps_inside_120_s_are_measured() {
        for (ppm, by) in [(0.0, 3 * MS), (0.0, 10 * MS), (-5.0, 3 * MS)] {
            let mut sim = Sim::new(ppm, LAN)
                .step(40 * S, by)
                .step(90 * S, -by)
                .step(140 * S, by)
                .step(190 * S, -by);
            let found = run(&mut SyncWatch::new(), &mut sim, 0, 600, |_| LOCKED);
            eprintln!("two flaps of {by} ns in 120 s, sender at {ppm} ppm: {found:?}");
        }
    }

    #[test]
    fn a_relock_starts_the_history_again_and_holds_while_the_servo_settles() {
        let relocked_at = 100 * S;
        let ptp = |at: i64| PtpState {
            generation: if at < relocked_at { 1 } else { 2 },
            ..LOCKED
        };
        let mut watch = SyncWatch::new();
        let mut sim = Sim::new(50.0, LAN);
        assert_eq!(run(&mut watch, &mut sim, 0, 130, ptp), None);
        assert!(watch.windows() == 0, "held after the relock");
        let (at, _) = run(&mut watch, &mut sim, 130, 400, ptp).expect("caught at last");
        // 60 s held, then 120 s of history.
        let from = relocked_at + SETTLE_HOLD_NS + 120 * S;
        assert!((from..from + 6 * S).contains(&at), "caught at {at}");
    }

    #[test]
    fn a_loss_of_lock_starts_the_history_again() {
        let lost = 100 * S..102 * S;
        let ptp = |at: i64| PtpState {
            locked: !lost.contains(&at),
            ..LOCKED
        };
        let mut watch = SyncWatch::new();
        let (at, _) = run(&mut watch, &mut Sim::new(50.0, LAN), 0, 400, ptp).expect("caught");
        let from = lost.end + SETTLE_HOLD_NS + 120 * S;
        assert!((from..from + 6 * S).contains(&at), "caught at {at}");
    }

    #[test]
    fn a_change_of_grandmaster_starts_the_history_again() {
        let ptp = |at: i64| PtpState {
            grandmaster: Some(if at < 100 * S { 7 } else { 8 }),
            ..LOCKED
        };
        let mut watch = SyncWatch::new();
        let (at, _) = run(&mut watch, &mut Sim::new(50.0, LAN), 0, 400, ptp).expect("caught");
        assert!(at > 100 * S + SETTLE_HOLD_NS + 120 * S, "caught at {at}");
    }

    /// A servo just locked: its frequency is still off and the transit by
    /// PTP ramps (here 200 ppm for 50 s, 10 ms in all) before it settles.
    fn settling(locked_since_ns: Option<i64>) -> Option<(i64, f64)> {
        let mut sim = Sim::new(0.0, LAN);
        let mut watch = SyncWatch::new();
        let ptp = PtpState {
            locked_since_ns,
            ..LOCKED
        };
        let mut found = None;
        for k in 0..600_000 {
            let (arrival, transit) = sim.packet(k);
            let ramp = (arrival.min(50 * S) as f64 * 200e-6) as i64;
            if let Some(ppm) = watch.packet(arrival, Some(transit + ramp), ptp) {
                found = found.or(Some((arrival, ppm)));
            }
        }
        found
    }

    #[test]
    fn a_stream_started_just_after_a_lock_is_not_judged_on_the_servos_settling() {
        // Locked a second before the first packet: held to 59 s.
        assert_eq!(settling(Some(-S)), None);
        // With no lock time known (a host's clock), the ramp is taken for
        // a sender's drift: what the hold is for.
        assert!(settling(None).is_some());
        // A lock long before: nothing held, the stream judged at once.
        let mut watch = SyncWatch::new();
        let ptp = |_| PtpState {
            locked_since_ns: Some(-3600 * S),
            ..LOCKED
        };
        let (at, _) = run(&mut watch, &mut Sim::new(50.0, LAN), 0, 200, ptp).expect("caught");
        assert!(at < 126 * S, "caught at {at}");
    }

    #[test]
    fn seconds_while_the_lock_is_noisy_are_left_out() {
        // Noisy for the first minute: those seconds are not counted, and
        // the history fills a minute later.
        let ptp = |at: i64| PtpState {
            jitter_ns: if at < 60 * S {
                2.0 * NOISY_LOCK_NS
            } else {
                20_000.0
            },
            ..LOCKED
        };
        let mut watch = SyncWatch::new();
        let (at, _) = run(&mut watch, &mut Sim::new(50.0, LAN), 0, 400, ptp).expect("caught");
        assert!((180 * S..186 * S).contains(&at), "caught at {at}");
    }

    #[test]
    fn a_failure_is_said_once_and_again_only_after_a_reset() {
        let mut watch = SyncWatch::new();
        let mut sim = Sim::new(50.0, LAN);
        let mut said = 0;
        for k in 0..400_000 {
            let (arrival, transit) = sim.packet(k);
            said += watch.packet(arrival, Some(transit), LOCKED).is_some() as u32;
        }
        assert_eq!(said, 1);
        watch.reset();
        let mut again = 0;
        for k in 400_000..550_000 {
            let (arrival, transit) = sim.packet(k);
            again += watch.packet(arrival, Some(transit), LOCKED).is_some() as u32;
        }
        assert_eq!(again, 1, "a reset holds nothing: 120 s more");
    }

    #[test]
    fn watching_allocates_nothing() {
        use crate::send_session::tests::counting::{COUNTING, EVENTS};
        use std::cell::Cell;
        let mut watch = SyncWatch::new();
        let mut sim = Sim::new(50.0, LAN).step(30 * S, 3 * MS);
        let packets: Vec<(i64, i64)> = (0..200_000).map(|k| sim.packet(k)).collect();
        let before = EVENTS.with(Cell::get);
        COUNTING.with(|c| c.set(true));
        let mut found = None;
        for (n, &(arrival, transit)) in packets.iter().enumerate() {
            let state = PtpState {
                generation: if n < 150_000 { 1 } else { 2 },
                ..LOCKED
            };
            found = found.or(watch.packet(arrival, Some(transit), state));
            if n == 160_000 {
                watch.reset();
            }
        }
        COUNTING.with(|c| c.set(false));
        assert_eq!(EVENTS.with(Cell::get) - before, 0, "allocated");
        assert!(found.is_some());
    }
}
