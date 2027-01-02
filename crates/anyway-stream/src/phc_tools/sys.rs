// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! The system clock kept in step with a PHC, with no I/O: [`SysSync`]
//! takes readings of the PHC against the system clock ([`Reading`]) and
//! answers with [`Action`]s for the system clock and a [`SysStatus`].
//!
//! The offset handed to the servo is the system clock less the PHC's
//! time on the system clock's timescale (UTC): on a PHC that keeps TAI,
//! the PHC less TAI − UTC. Positive: the system clock is ahead.
//!
//! A reading brackets the PHC's time between two readings of the system
//! clock ([`best_of`] takes the narrowest of several brackets and its
//! middle), or has the card latch both at once (`PTP_SYS_OFFSET_PRECISE`,
//! a window of 0).

use anyway_ptp_servo::{Sample, Servo, ServoKind, ServoState, StampSource, StepPolicy};

use super::utc_offset::UtcOffset;
use super::{make_servo, Action, Oscillator, Recent, Timescale};

/// How a reading was made.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Method {
    /// `PTP_SYS_OFFSET_PRECISE`: the card latched both clocks together.
    Precise,
    /// `PTP_SYS_OFFSET_EXTENDED`: system clock read by the driver just
    /// before and after the card's clock.
    Extended,
    /// `PTP_SYS_OFFSET`: system clock read by the kernel around the
    /// driver's read of the card's clock.
    Basic,
    /// A PTP follower's time ([`super::ptp_sys`]): the time it has fitted
    /// to the leader's Syncs, on the local clock, read between two
    /// readings of the local clock around one of the system clock.
    Follower,
}

impl Method {
    /// A short name for a status line.
    pub fn name(self) -> &'static str {
        match self {
            Method::Precise => "precise",
            Method::Extended => "extended",
            Method::Basic => "basic",
            Method::Follower => "ptp",
        }
    }
}

/// One reading of the PHC against the system clock.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Reading {
    /// The system clock's time (`CLOCK_REALTIME`), ns since 1970.
    pub sys_ns: i64,
    /// The PHC's time at the same instant, ns.
    pub phc_ns: i64,
    /// The width of the bracket of system clock readings, ns (0 when
    /// latched together).
    pub window_ns: i64,
    /// How it was made.
    pub method: Method,
}

/// The narrowest of several brackets `(system before, PHC, system
/// after)`, as a reading at the bracket's middle. `None` with none, or
/// with none whose system readings are in order.
pub fn best_of(brackets: &[(i64, i64, i64)], method: Method) -> Option<Reading> {
    brackets
        .iter()
        .filter(|(before, _, after)| after >= before)
        .min_by_key(|(before, _, after)| after - before)
        .map(|&(before, phc, after)| Reading {
            sys_ns: before + (after - before) / 2,
            phc_ns: phc,
            window_ns: after - before,
            method,
        })
}

/// A reading's offset: the system clock less the PHC's time on UTC
/// (the PHC less TAI − UTC when it keeps TAI), ns. Positive: the system
/// clock is ahead.
pub fn system_minus_phc(r: &Reading, timescale: Timescale, utc_offset: &UtcOffset) -> i64 {
    let phc_utc = match timescale {
        Timescale::Tai => r.phc_ns - utc_offset.ns(),
        Timescale::Utc => r.phc_ns,
    };
    r.sys_ns - phc_utc
}

/// Locked, it stays so while the last [`USUAL_COUNT`] offsets are usually
/// (their median) within this many times [`SysConfig::locked_within_ns`]: the
/// noise of software timestamps passes that limit every few seconds on a
/// clock that is steady.
const KEPT_WITHIN: f64 = 2.0;
/// See [`KEPT_WITHIN`].
const USUAL_COUNT: usize = 8;
/// One offset past this many times [`SysConfig::locked_within_ns`] is no
/// noise: it ends the lock by itself.
const LOST_PAST: f64 = 10.0;

/// How it runs.
#[derive(Debug, Clone)]
pub struct SysConfig {
    /// TAI − UTC and its source (used when the PHC keeps TAI).
    pub utc_offset: UtcOffset,
    /// The PHC's timescale.
    pub timescale: Timescale,
    /// The servo.
    pub servo: ServoKind,
    /// The system clock's oscillator, for the Kalman servo's model.
    pub oscillator: Oscillator,
    /// Its step thresholds (as phc2sys: a first step beyond 20 µs).
    pub steps: StepPolicy,
    /// Seconds between readings.
    pub interval_s: f64,
    /// Locked once the last [`SysConfig::locked_count`] offsets are within
    /// this, ns, and the servo is locked; then for as long as the last 8 are
    /// usually (their median) within twice this and none is past ten times it.
    pub locked_within_ns: f64,
    /// See [`SysConfig::locked_within_ns`].
    pub locked_count: usize,
    /// Readings failing for this long, s: holdover.
    pub holdover_after_s: f64,
}

impl Default for SysConfig {
    fn default() -> Self {
        SysConfig {
            utc_offset: UtcOffset::built_in(),
            timescale: Timescale::Tai,
            servo: ServoKind::Kalman,
            oscillator: Oscillator::CRYSTAL,
            steps: StepPolicy {
                // CLOCK_REALTIME takes at most 500 ppm (the kernel's
                // MAXFREQ).
                max_freq_ppb: 500_000.0,
                ..StepPolicy::default()
            },
            interval_s: 1.0,
            locked_within_ns: 2_000.0,
            locked_count: 4,
            holdover_after_s: 3.0,
        }
    }
}

/// Where it is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SysState {
    /// No reading yet.
    Starting,
    /// Pulling the system clock in.
    Locking,
    /// In step with the PHC.
    Locked,
    /// Readings failing: the system clock runs on the holdover frequency.
    Holdover,
}

impl SysState {
    /// A short name for a status line.
    pub fn name(self) -> &'static str {
        match self {
            SysState::Starting => "starting",
            SysState::Locking => "locking",
            SysState::Locked => "locked",
            SysState::Holdover => "holdover",
        }
    }
}

/// The state for a status line.
#[derive(Debug, Clone)]
pub struct SysStatus {
    /// Where it is.
    pub state: SysState,
    /// The last offset, system clock − PHC (on UTC), ns.
    pub offset_ns: Option<f64>,
    /// Mean and standard deviation of the last offsets, ns.
    pub mean_ns: Option<f64>,
    /// See [`SysStatus::mean_ns`].
    pub std_ns: Option<f64>,
    /// The frequency adjustment set on the system clock, ppb.
    pub freq_ppb: f64,
    /// The last reading's window and method.
    pub window_ns: Option<i64>,
    /// See [`SysStatus::window_ns`].
    pub method: Option<Method>,
    /// TAI − UTC in use and its source.
    pub utc_offset: UtcOffset,
    /// Readings taken, steps asked, readings that failed.
    pub readings: u64,
    /// See [`SysStatus::readings`].
    pub steps: u64,
    /// See [`SysStatus::readings`].
    pub failures: u64,
    /// Readings passed over at a leap second.
    pub passed_over: u64,
}

/// The discipline. See the module's documentation.
pub struct SysSync {
    cfg: SysConfig,
    servo: Box<dyn Servo + Send>,
    state: SysState,
    recent: Recent,
    offset_ns: Option<f64>,
    last: Option<Reading>,
    readings: u64,
    steps: u64,
    failures: u64,
    passed_over: u64,
    failing_since_s: Option<f64>,
}

impl SysSync {
    /// A discipline, the system clock's frequency adjustment set now being
    /// `current_freq_ppb`.
    pub fn new(cfg: SysConfig, current_freq_ppb: f64) -> Self {
        let mut servo = make_servo(
            cfg.servo,
            cfg.steps,
            StampSource::Hardware,
            cfg.oscillator,
            current_freq_ppb,
        );
        servo.set_interval(cfg.interval_s);
        SysSync {
            cfg,
            servo,
            state: SysState::Starting,
            recent: Recent::default(),
            offset_ns: None,
            last: None,
            readings: 0,
            steps: 0,
            failures: 0,
            passed_over: 0,
            failing_since_s: None,
        }
    }

    /// The offset of a reading: system clock − PHC on UTC, ns.
    pub fn offset_of(&self, r: &Reading) -> i64 {
        system_minus_phc(r, self.cfg.timescale, &self.cfg.utc_offset)
    }

    /// Takes a reading; returns what to do to the system clock, in order.
    pub fn reading(&mut self, r: Reading) -> Vec<Action> {
        self.readings += 1;
        self.failing_since_s = None;
        let offset = self.offset_of(&r);
        self.last = Some(r);
        if self.state == SysState::Holdover {
            self.state = SysState::Locking;
        }
        let d = self.servo.sample(&Sample {
            local_ns: r.sys_ns,
            offset_ns: offset as f64,
            delay_ns: None,
            source: StampSource::Hardware,
        });
        let mut actions = Vec::new();
        let mut after = offset as f64;
        if d.state == ServoState::Jump && d.step_ns != 0.0 {
            let by = d.step_ns.round() as i64;
            actions.push(Action::Step(by));
            self.steps += 1;
            self.recent.clear();
            after += by as f64;
        }
        actions.push(Action::SetFrequency(d.freq_ppb));
        self.offset_ns = Some(offset as f64);
        self.recent.push(after);
        // (A step or a reading after a holdover locks anew.)
        let held = self.state == SysState::Locked && self.recent.len() > 1;
        let close = if held {
            self.stays_close(after)
        } else {
            self.comes_close()
        };
        self.state = if close && d.state == ServoState::Locked {
            SysState::Locked
        } else {
            SysState::Locking
        };
        actions
    }

    /// Whether the last offsets are close enough to call it locked.
    fn comes_close(&self) -> bool {
        let (n, within) = (self.cfg.locked_count, self.cfg.locked_within_ns);
        self.recent.len() >= n && self.recent.last(n).all(|o| o.abs() <= within)
    }

    /// Whether the last offsets, `newest` the newest, are close enough to go
    /// on calling it locked.
    fn stays_close(&self, newest: f64) -> bool {
        let within = self.cfg.locked_within_ns;
        newest.abs() <= LOST_PAST * within
            && self
                .usual_ns()
                .is_some_and(|usual| usual <= KEPT_WITHIN * within)
    }

    /// How far off the last offsets usually are, ns.
    pub(crate) fn usual_ns(&self) -> Option<f64> {
        self.recent.usual(USUAL_COUNT)
    }

    /// A reading failed at time `now_s` (any steady count of seconds).
    /// Returns the holdover frequency to set when it is time to.
    pub fn failed(&mut self, now_s: f64) -> Vec<Action> {
        self.failures += 1;
        let since = *self.failing_since_s.get_or_insert(now_s);
        if self.state != SysState::Holdover
            && self.state != SysState::Starting
            && now_s - since >= self.cfg.holdover_after_s
        {
            self.state = SysState::Holdover;
            return vec![Action::SetFrequency(self.servo.enter_holdover())];
        }
        Vec::new()
    }

    /// The status now.
    pub fn status(&self) -> SysStatus {
        SysStatus {
            state: self.state,
            offset_ns: self.offset_ns,
            mean_ns: self.recent.mean(),
            std_ns: self.recent.std(),
            freq_ppb: self.servo.freq_ppb(),
            window_ns: self.last.map(|r| r.window_ns),
            method: self.last.map(|r| r.method),
            utc_offset: self.cfg.utc_offset.clone(),
            readings: self.readings,
            steps: self.steps,
            failures: self.failures,
            passed_over: self.passed_over,
        }
    }

    /// Takes a reading with TAI − UTC as it was at the reading's PHC time
    /// (`utc_offset`; see [`super::utc_offset::LeapTable::at_tai`]). The
    /// system clock is never stepped for a leap second here: the kernel
    /// inserts or deletes it, armed beforehand. A reading where the figure
    /// changed, or `near_leap` (within a second or two of a leap second's
    /// edge, where the two clocks' readings may straddle it), is passed
    /// over, so that the servo never sees the second.
    pub fn reading_with(
        &mut self,
        r: Reading,
        utc_offset: UtcOffset,
        near_leap: bool,
    ) -> Vec<Action> {
        let changed = utc_offset.seconds != self.cfg.utc_offset.seconds;
        self.cfg.utc_offset = utc_offset;
        if (changed || near_leap) && self.cfg.timescale == Timescale::Tai {
            self.passed_over += 1;
            return Vec::new();
        }
        self.reading(r)
    }

    /// Starts the servo afresh, as for a new reference (a new leader):
    /// everything learnt is forgotten but the frequency set now, and the
    /// next decision is a first one (a step past the first threshold).
    pub fn restart(&mut self) {
        let freq = self.servo.freq_ppb();
        self.servo = make_servo(
            self.cfg.servo,
            self.cfg.steps,
            StampSource::Hardware,
            self.cfg.oscillator,
            freq,
        );
        self.servo.set_interval(self.cfg.interval_s);
        self.recent.clear();
        self.offset_ns = None;
        self.failing_since_s = None;
        if self.state != SysState::Starting {
            self.state = SysState::Locking;
        }
    }

    /// The configuration's step policy.
    pub fn steps(&self) -> StepPolicy {
        self.cfg.steps
    }

    /// Passes over a reading (counted with those passed over at a leap
    /// second): one that straddles a step this program made, say.
    pub fn pass_over(&mut self) {
        self.passed_over += 1;
    }

    /// The frequency to leave set when it stops: the holdover frequency.
    pub fn leave(&mut self) -> f64 {
        self.servo.enter_holdover()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_narrowest_bracket_is_taken_at_its_middle() {
        let r = best_of(
            &[(100, 5_000, 180), (200, 6_000, 210), (300, 7_000, 250)],
            Method::Extended,
        )
        .unwrap();
        assert_eq!(
            r,
            Reading {
                sys_ns: 205,
                phc_ns: 6_000,
                window_ns: 10,
                method: Method::Extended
            }
        );
        assert_eq!(best_of(&[], Method::Basic), None);
        // Only a bracket out of order: nothing.
        assert_eq!(best_of(&[(300, 7_000, 250)], Method::Basic), None);
    }

    #[test]
    fn the_system_clock_s_servo_models_the_oscillator_given() {
        // The same readings (a steady clock, the PHC on TAI) into two
        // syncs that differ only in the oscillator: the servo's bound
        // 60 s on is the model's.
        let bound = |oscillator| {
            let mut sync = SysSync::new(
                SysConfig {
                    oscillator,
                    ..SysConfig::default()
                },
                0.0,
            );
            for i in 0..60_i64 {
                let t = 1_000_000_000_000 + i * 1_000_000_000;
                sync.reading(Reading {
                    sys_ns: t,
                    phc_ns: t + 37_000_000_000 + (i % 3) * 10,
                    window_ns: 0,
                    method: Method::Precise,
                });
            }
            sync.servo.uncertainty(60.0).unwrap()
        };
        let crystal = bound(Oscillator::CRYSTAL);
        let ocxo = bound(Oscillator::OCXO);
        assert!(ocxo < crystal / 2.0, "OCXO {ocxo} ns, crystal {crystal} ns");
        assert_eq!(SysConfig::default().oscillator, Oscillator::CRYSTAL);
    }

    #[test]
    fn offsets_have_the_system_clock_ahead_positive() {
        let sync = SysSync::new(SysConfig::default(), 0.0);
        let r = Reading {
            sys_ns: 1_000_000_000_000,
            phc_ns: 1_000_000_000_000 + 37_000_000_000 - 500,
            window_ns: 0,
            method: Method::Precise,
        };
        assert_eq!(sync.offset_of(&r), 500);
        let utc = SysSync::new(
            SysConfig {
                timescale: Timescale::Utc,
                ..SysConfig::default()
            },
            0.0,
        );
        assert_eq!(utc.offset_of(&r), 500 - 37_000_000_000);
    }

    #[test]
    fn a_fast_system_clock_is_stepped_then_locked() {
        for kind in [ServoKind::Pi, ServoKind::Kalman] {
            let mut sync = SysSync::new(
                SysConfig {
                    servo: kind,
                    ..SysConfig::default()
                },
                0.0,
            );
            let tai = 37_000_000_000_i64;
            let mut phc = 1_800_000_000_000_000_000_i64 + tai;
            let mut err = 3_000_000.0_f64; // 3 ms ahead
            let mut freq = 0.0_f64;
            let mut seed = 7_u64;
            let mut last = Vec::new();
            for i in 0..120 {
                phc += 1_000_000_000;
                // 25 ppm fast, less the frequency set.
                err += 25_000.0 + freq;
                seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
                let jitter = ((seed >> 33) % 41) as f64 - 20.0;
                let sys = phc - tai + (err + jitter).round() as i64;
                for a in sync.reading(Reading {
                    sys_ns: sys,
                    phc_ns: phc,
                    window_ns: 60,
                    method: Method::Extended,
                }) {
                    match a {
                        Action::Step(by) => err += by as f64,
                        Action::SetFrequency(f) => freq = f,
                    }
                }
                if i >= 90 {
                    last.push(err);
                }
            }
            let s = sync.status();
            assert_eq!(s.state, SysState::Locked, "{kind:?}: {s:?}");
            assert!(s.steps >= 1, "{kind:?}");
            assert!(
                (freq + 25_000.0).abs() < 50.0,
                "{kind:?}: frequency {freq} ppb"
            );
            let worst = last.iter().map(|e| e.abs()).fold(0.0, f64::max);
            assert!(worst < 200.0, "{kind:?}: {worst} ns");
        }
    }

    /// The offsets (ns) of 200 s on a Raspberry Pi 5 with software timestamps,
    /// a second apart, from the first second within 2 us on (2027-01-02, a quiet
    /// wired network). Two outside comparisons showed its clock steady.
    #[rustfmt::skip]
    const SOFTWARE_STAMPS: &[i64] = &[
        -1739, -1601, -1145, -185, -1365, -725, 813, -116, 772, 258, -771,
        1209, 4965, 1634, 1397, 2024, 4795, 3470, 846, 628, 1014, 2474, 2708,
        1561, 400, -1176, -2968, -1606, 633, 132, -2140, -580, -1470, -301,
        -801, -2207, -139, -4708, -3198, -1289, 1930, 2623, -165, 752, 2580,
        1114, -866, -516, 1662, -943, -1718, -3188, -3395, -2982, -1598, -938,
        104, 2334, 170, 2916, 3639, 1970, 3076, 1778, 786, 730, 1657, 1404,
        329, 981, 733, 943, -126, 2264, 1968, 439, 1221, 372, 1047, -249, 353,
        -4839, -1830, -367, -156, -854, 434, -1181, -1974, -2141, -1939,
        -2911, -2437, -234, 390, -4288, -1006, -964, -580, 684, 596, 1326,
        3589, -71, 2158, -741, 1750, -1101, -594, -2418, -411, -2809, -1677,
        -954, -1660, -3118, -2903, -3037, -301, -373, -169, -2078, -1006,
        -580, 2535, 2391, 1766, 665, 4565, 4722, 2270, 1299, 2929, 3282, 1375,
        -50, -474, -1751, -1150, -2162, -3165, -2583, -284, 1683, 1217, -157,
        -1156, 319, 1309, 962, -54, 1378, 640, -518, -782, -1128, -264, -57,
        -833, 55, 1958, 3379, -2814, 166, 1888, 1621, 770, -139, 426, -691,
        647, -753, -1852, 85, 519, -12, 2376, 1694, -1149, -441, 2139, 1687,
        -1087, -1077, 3492, 2965, 2486, -961, -40, 1677, 872, 569, 3008, 1510,
        -1117, -531, -1120, -1436, -1436, -2293,
    ];

    /// The states a second apart, as the offsets given are read.
    fn states(offsets: impl IntoIterator<Item = i64>) -> Vec<SysState> {
        let mut sync = SysSync::new(SysConfig::default(), 0.0);
        let tai = 37_000_000_000_i64;
        let mut phc = 1_800_000_000_000_000_000_i64 + tai;
        let mut out = Vec::new();
        for offset in offsets {
            phc += 1_000_000_000;
            sync.reading(Reading {
                sys_ns: phc - tai + offset,
                phc_ns: phc,
                window_ns: 0,
                method: Method::Basic,
            });
            out.push(sync.status().state);
        }
        out
    }

    #[test]
    fn the_noise_of_software_stamps_does_not_end_the_lock() {
        let states = states(SOFTWARE_STAMPS.iter().copied());
        let first = states.iter().position(|s| *s == SysState::Locked);
        let first = first.expect("never locked");
        assert!(first < 10, "locked only after {first} s");
        let lost = states[first..].iter().filter(|s| **s != SysState::Locked);
        assert_eq!(lost.count(), 0, "{states:?}");
    }

    #[test]
    fn a_real_offset_ends_the_lock() {
        // After 60 s the system clock is off by this much more, for good.
        for (by, within_s) in [(8_000, 8), (-8_000, 8), (25_000, 1), (-25_000, 1)] {
            let moved = |(i, o): (usize, &i64)| o + if i < 60 { 0 } else { by };
            let states = states(SOFTWARE_STAMPS.iter().enumerate().map(moved));
            assert_eq!(states[59], SysState::Locked);
            let seen = states[60..].iter().position(|s| *s != SysState::Locked);
            let seen = seen.expect("never seen") + 1;
            assert!(seen <= within_s, "{by} ns: seen after {seen} s");
            // And it is not called locked again while it stays so.
            let again = states[60 + seen..].contains(&SysState::Locked);
            assert!(!again, "{by} ns: {states:?}");
        }
    }

    #[test]
    fn it_locks_only_on_four_close_offsets_in_a_row() {
        let s = states([1_000, 1_000, 3_000, 1_000, 1_000, 1_000, 1_000]);
        assert_eq!(s.iter().position(|s| *s == SysState::Locked), Some(6));
    }

    #[test]
    fn the_kernel_s_leap_second_is_not_seen_by_the_servo() {
        use crate::phc_tools::utc_offset::LeapTable;
        // A leap second inserted at L: TAI − UTC 37 → 38.
        const NS: i64 = 1_000_000_000;
        let l = 2_000_000_000_i64;
        let table = LeapTable {
            entries: vec![(0, 37), (l, 38)],
            expires_unix: i64::MAX,
        };
        for kind in [ServoKind::Pi, ServoKind::Kalman] {
            let mut sync = SysSync::new(
                SysConfig {
                    servo: kind,
                    interval_s: 0.25,
                    utc_offset: UtcOffset::given(37),
                    ..SysConfig::default()
                },
                0.0,
            );
            // Readings every 250 ms from 60 s before to 60 s after; the
            // system clock on time, the kernel setting it back a
            // second at L.
            let mut phc = (l - 60 + 37) * NS;
            let mut steps = 0;
            let mut worst_freq = 0.0_f64;
            while phc < (l + 60 + 38) * NS {
                phc += NS / 4;
                let tai = phc.div_euclid(NS);
                let utc_true = phc - i64::from(table.at_tai(tai).unwrap()) * NS;
                let r = Reading {
                    sys_ns: utc_true,
                    phc_ns: phc,
                    window_ns: 50,
                    method: Method::Precise,
                };
                let o = UtcOffset::from_table_at_tai("f", &table, tai).unwrap();
                for a in sync.reading_with(r, o, table.near_leap(tai, 2)) {
                    match a {
                        Action::Step(by) => {
                            steps += 1;
                            assert!(by.abs() < NS / 2, "{kind:?}: a step of {by}");
                        }
                        Action::SetFrequency(f) => worst_freq = worst_freq.max(f.abs()),
                    }
                }
                if let Some(off) = sync.status().offset_ns {
                    assert!(off.abs() < 1e6, "{kind:?}: the servo saw {off} ns");
                }
            }
            let st = sync.status();
            assert_eq!(st.utc_offset.seconds, 38);
            assert!(st.passed_over >= 16, "{kind:?}: {}", st.passed_over);
            assert!(steps <= 1, "{kind:?}: only the first step, if any");
            assert!(worst_freq < 100.0, "{kind:?}: {worst_freq} ppb");
        }
    }

    /// |offset| median and 99th percentile after 60 s of a 600 s run on a
    /// crystal-like clock: random-walk FM of `rw_ppb` at 1 s and white
    /// reading noise of `noise_ns`, both servos as made here.
    fn wandering_clock(kind: ServoKind, rw_ppb: f64, noise_ns: f64, seed: u64) -> (f64, f64) {
        let mut sync = SysSync::new(
            SysConfig {
                servo: kind,
                utc_offset: UtcOffset::given(0),
                ..SysConfig::default()
            },
            0.0,
        );
        let mut seed = seed;
        let mut gauss = move || {
            // Box-Muller on a 64-bit LCG.
            let mut u = || {
                seed = seed
                    .wrapping_mul(6_364_136_223_846_793_005)
                    .wrapping_add(1_442_695_040_888_963_407);
                ((seed >> 11) as f64 + 0.5) / (1u64 << 53) as f64
            };
            let (a, b) = (u(), u());
            (-2.0 * a.ln()).sqrt() * (2.0 * std::f64::consts::PI * b).cos()
        };
        let (mut x, mut y, mut f) = (0.0_f64, -22_400.0_f64, 22_400.0_f64);
        let mut phc = 1_800_000_000_000_000_000_i64;
        let mut errs = Vec::new();
        for k in 0..600 {
            phc += 1_000_000_000;
            let r = Reading {
                sys_ns: phc + (x + noise_ns * gauss()).round() as i64,
                phc_ns: phc,
                window_ns: 1_000,
                method: Method::Extended,
            };
            for a in sync.reading(r) {
                match a {
                    Action::Step(by) => x += by as f64,
                    Action::SetFrequency(v) => f = v,
                }
            }
            if k >= 60 {
                errs.push(x.abs());
            }
            x += y + f;
            y += (3.0 * rw_ppb * rw_ppb).sqrt() * gauss();
        }
        errs.sort_by(f64::total_cmp);
        (errs[errs.len() / 2], errs[errs.len() * 99 / 100])
    }

    #[test]
    fn a_wandering_crystal_is_followed_as_closely_as_by_pi() {
        // The noise measured on a Raspberry Pi 5 (see
        // CRYSTAL_RWFM_ADEV_1S): 1.75 ppb random-walk FM, 18 ns readings.
        let (mut kalman, mut pi) = ((0.0, 0.0), (0.0, 0.0));
        for seed in 1..=4 {
            let k = wandering_clock(ServoKind::Kalman, 1.75, 18.0, seed);
            let p = wandering_clock(ServoKind::Pi, 1.75, 18.0, seed);
            kalman = (kalman.0 + k.0 / 4.0, kalman.1 + k.1 / 4.0);
            pi = (pi.0 + p.0 / 4.0, pi.1 + p.1 / 4.0);
        }
        // With the servo's default model it was 72/264 ns here, PI 13/48.
        assert!(
            kalman.0 <= pi.0 * 1.2,
            "median: Kalman {kalman:?}, PI {pi:?}"
        );
        assert!(kalman.1 <= pi.1 * 1.2, "p99: Kalman {kalman:?}, PI {pi:?}");
    }

    #[test]
    fn a_restarted_servo_steps_again_on_its_first_decision() {
        for kind in [ServoKind::Pi, ServoKind::Kalman] {
            let mut sync = SysSync::new(
                SysConfig {
                    servo: kind,
                    utc_offset: UtcOffset::given(0),
                    ..SysConfig::default()
                },
                0.0,
            );
            let read = |sync: &mut SysSync, k: i64, off: i64| {
                let t = 1_000_000_000_000 + k * 1_000_000_000;
                sync.reading(Reading {
                    sys_ns: t + off,
                    phc_ns: t,
                    window_ns: 0,
                    method: Method::Precise,
                })
            };
            for k in 0..10 {
                read(&mut sync, k, 0);
            }
            // 1 ms off now: a locked servo slews it (no later step policy).
            let slewed = read(&mut sync, 10, 1_000_000);
            assert!(
                !slewed.iter().any(|a| matches!(a, Action::Step(_))),
                "{kind:?}"
            );
            sync.restart();
            let steps: usize = (11..16)
                .map(|k| {
                    read(&mut sync, k, 1_000_000)
                        .iter()
                        .filter(|a| matches!(a, Action::Step(_)))
                        .count()
                })
                .sum();
            assert_eq!(steps, 1, "{kind:?}: one first step after the restart");
        }
    }

    #[test]
    fn failed_readings_bring_holdover() {
        let mut sync = SysSync::new(SysConfig::default(), 0.0);
        // Nothing to hold over before any reading.
        assert!(sync.failed(0.0).is_empty());
        sync.reading(Reading {
            sys_ns: 0,
            phc_ns: 37_000_000_000,
            window_ns: 0,
            method: Method::Precise,
        });
        assert!(sync.failed(10.0).is_empty());
        assert!(sync.failed(12.0).is_empty());
        let a = sync.failed(13.0);
        assert!(matches!(a[..], [Action::SetFrequency(_)]));
        assert_eq!(sync.status().state, SysState::Holdover);
        assert!(sync.failed(14.0).is_empty());
        assert_eq!(sync.status().failures, 5);
    }
}
