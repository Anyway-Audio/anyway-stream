// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! Steering a card's PTP hardware clock to the time followed: the
//! [`Servo`] interface, and [`PiServo`], a plain proportional-integral
//! servo behind it.
//!
//! A servo is given, for each Sync measured, the card clock's offset from
//! the time followed, which many Syncs made (never from what one Sync says:
//! that may be late), and answers with what to do to the
//! card's clock: step it, set its frequency, or nothing. It does no I/O,
//! so another servo (a Kalman filter, being built separately) can take
//! its place by implementing [`Servo`].

/// What a servo asks of the card's clock.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Steer {
    /// Nothing yet (it is still measuring).
    Hold,
    /// Step the clock by this many nanoseconds (added), and run at
    /// `frequency_ppb` from now.
    Step {
        /// Added to the clock, ns.
        by_ns: i64,
        /// The frequency adjustment to run at, parts per billion.
        frequency_ppb: f64,
    },
    /// Run at this frequency adjustment, parts per billion (positive:
    /// faster).
    Frequency(f64),
}

/// A servo for a card's clock.
pub trait Servo: Send {
    /// Takes one measurement: the card's clock less the time followed,
    /// `offset_ns`, measured at local time `local_ns`; answers with what to
    /// do to the clock.
    fn sample(&mut self, offset_ns: i64, local_ns: i64) -> Steer;
    /// Instead of a measurement, at local time `local_ns`, while the time
    /// followed cannot be trusted: the clock goes on at its last good rate.
    fn coast(&mut self, _local_ns: i64) -> Steer {
        Steer::Hold
    }
    /// Whether the clock is held to the leader's time.
    fn locked(&self) -> bool;
    /// Starts again (a new leader, a step of its time, a sleep), keeping
    /// the frequency it last asked for.
    fn reset(&mut self);
    /// The frequency adjustment it last asked for, ppb.
    fn frequency_ppb(&self) -> f64;
}

/// How far from the rate it holds a clock is run to take an offset off, ppb:
/// 200 ppm, twice the rate at which the time followed itself is slewed
/// ([`crate::ordinary_clock::SLEW_RATE`]), so that 1 ms goes in 5 s.
const PULL_PPB: f64 = 2e9 * crate::ordinary_clock::SLEW_RATE;

/// Settings for [`PiServo`].
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PiConfig {
    /// The share of the offset taken off at each measurement (the loop's
    /// proportional gain per update, so its speed does not depend on the
    /// Sync rate), 0 to 1.
    pub kp: f64,
    /// The share of the offset added to the frequency at each measurement.
    pub ki: f64,
    /// An offset beyond this is stepped, not steered, ns: 1 ms, the bound
    /// past which [`crate::ordinary_clock::SLEW_LIMIT_NS`] steps too.
    pub step_ns: i64,
    /// The clock is locked once [`PiConfig::lock_count`] offsets in a row
    /// are within this, ns.
    pub lock_ns: i64,
    /// See [`PiConfig::lock_ns`].
    pub lock_count: u32,
    /// The largest frequency adjustment asked for, ppb (a card states its
    /// own, `max_adj`; the smaller is used).
    pub max_ppb: f64,
}

impl Default for PiConfig {
    /// For hardware stamps at 8 Syncs a second: a loop settling in about
    /// a second and a half, locked within 1 µs.
    fn default() -> Self {
        PiConfig {
            kp: 0.2,
            ki: 0.02,
            step_ns: 1_000_000,
            lock_ns: 1_000,
            lock_count: 8,
            max_ppb: 500_000.0,
        }
    }
}

/// A proportional-integral servo. The first two measurements measure the
/// clock's frequency error; the clock is then stepped onto the leader's
/// time (or not, when it is within [`PiConfig::step_ns`]) and steered.
///
/// With `e` the offset at a measurement `T` seconds after the last, it
/// asks for `-(kp e + I) / T` ppb with `I` accumulating `ki e`: the
/// offset then shrinks by `kp` of itself at each measurement, whatever
/// the Sync rate, but by no more than 200 millionths of the time that passes
/// (`I` then stands still). With the defaults (0.2, 0.02) the loop's poles are
/// within 0.9 of the origin (stable, slightly underdamped).
#[derive(Debug, Clone)]
pub struct PiServo {
    config: PiConfig,
    /// The frequency adjustment the integral holds, ppb.
    integral_ppb: f64,
    frequency_ppb: f64,
    /// What the integral was, on average, over the last 16 or so measurements
    /// that found the clock locked: its last good rate.
    good_ppb: Option<f64>,
    /// The first measurement, while the frequency is being measured.
    first: Option<(i64, i64)>,
    last_local_ns: Option<i64>,
    last_offset_ns: i64,
    within: u32,
    locked: bool,
}

impl PiServo {
    /// A servo starting from the frequency adjustment the card has now,
    /// `frequency_ppb` (a card keeps it across runs).
    pub fn new(config: PiConfig, frequency_ppb: f64) -> Self {
        PiServo {
            config,
            integral_ppb: frequency_ppb,
            frequency_ppb,
            good_ppb: None,
            first: None,
            last_local_ns: None,
            last_offset_ns: 0,
            within: 0,
            locked: false,
        }
    }

    fn clamp(&self, ppb: f64) -> f64 {
        ppb.clamp(-self.config.max_ppb, self.config.max_ppb)
    }
}

impl Servo for PiServo {
    fn sample(&mut self, offset_ns: i64, local_ns: i64) -> Steer {
        let Some(last) = self.last_local_ns.filter(|&last| local_ns > last) else {
            self.first = Some((offset_ns, local_ns));
            self.last_local_ns = Some(local_ns);
            return Steer::Hold;
        };
        let interval_s = (local_ns - last) as f64 / 1e9;
        self.last_local_ns = Some(local_ns);
        if let Some((first_offset, first_local)) = self.first.take() {
            // The offset's change over the interval is the frequency error:
            // the card runs fast by that, so slow it by as much.
            let span_s = (local_ns - first_local) as f64 / 1e9;
            let error_ppb = offset_ns.saturating_sub(first_offset) as f64 / span_s;
            if error_ppb.abs() > 2.0 * self.config.max_ppb {
                // No clock runs so: the time jumped between the two.
                self.first = Some((offset_ns, local_ns));
                return Steer::Hold;
            }
            self.integral_ppb = self.clamp(self.frequency_ppb - error_ppb);
            self.frequency_ppb = self.integral_ppb;
            self.within = 0;
            if offset_ns.abs() > self.config.step_ns.min(20_000) {
                // Onto the leader's time at once on a start, where linuxptp
                // steps beyond 20 µs too.
                return Steer::Step {
                    by_ns: -offset_ns,
                    frequency_ppb: self.frequency_ppb,
                };
            }
            return Steer::Frequency(self.frequency_ppb);
        }
        if offset_ns.abs() > self.config.step_ns {
            self.locked = false;
            self.within = 0;
            return Steer::Step {
                by_ns: -offset_ns,
                frequency_ppb: self.frequency_ppb,
            };
        }
        let e = offset_ns as f64;
        let pull = self.config.kp * e / interval_s;
        // At the limit the offset says nothing of the rate, unless it does not
        // go as it should: by half of the pull at least.
        let at_limit = |e: f64| (self.config.kp * e / interval_s).abs() > PULL_PPB;
        let was = self.last_offset_ns as f64;
        let gone = (was - e) * was.signum();
        if !at_limit(e) || (at_limit(was) && gone < PULL_PPB * interval_s / 2.0) {
            let most = PULL_PPB * self.config.ki / self.config.kp;
            let more = (self.config.ki * e / interval_s).clamp(-most, most);
            self.integral_ppb = self.clamp(self.integral_ppb - more);
        }
        self.last_offset_ns = offset_ns;
        self.frequency_ppb = self.clamp(self.integral_ppb - pull.clamp(-PULL_PPB, PULL_PPB));
        if offset_ns.abs() <= self.config.lock_ns {
            self.within = self.within.saturating_add(1);
            if self.within >= self.config.lock_count {
                self.locked = true;
            }
        } else {
            self.within = 0;
            // Out by ten times the bound: no longer locked.
            if offset_ns.abs() > self.config.lock_ns.saturating_mul(10) {
                self.locked = false;
            }
        }
        if self.locked && self.within > 0 {
            let good = self.good_ppb.unwrap_or(self.integral_ppb);
            self.good_ppb = Some(good + (self.integral_ppb - good) / 16.0);
        }
        Steer::Frequency(self.frequency_ppb)
    }

    fn coast(&mut self, local_ns: i64) -> Steer {
        if self.last_local_ns.is_none() || self.first.is_some() {
            return Steer::Hold; // Not begun.
        }
        self.last_local_ns = Some(local_ns);
        // Not the integral of a loop that was settling.
        self.integral_ppb = self.good_ppb.unwrap_or(self.integral_ppb);
        if self.frequency_ppb == self.integral_ppb {
            return Steer::Hold;
        }
        self.frequency_ppb = self.integral_ppb;
        Steer::Frequency(self.frequency_ppb)
    }

    fn locked(&self) -> bool {
        self.locked
    }

    fn reset(&mut self) {
        self.first = None;
        self.last_local_ns = None;
        self.within = 0;
        self.locked = false;
        self.integral_ppb = self.frequency_ppb;
    }

    fn frequency_ppb(&self) -> f64 {
        self.frequency_ppb
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A card's clock against a perfect leader: its own frequency error
    /// (ppb), the adjustment asked, and its offset.
    struct FakeCard {
        error_ppb: f64,
        adjust_ppb: f64,
        offset_ns: f64,
    }

    impl FakeCard {
        fn run(&mut self, seconds: f64) {
            self.offset_ns += (self.error_ppb + self.adjust_ppb) * seconds;
        }

        fn apply(&mut self, steer: Steer) {
            match steer {
                Steer::Hold => {}
                Steer::Step {
                    by_ns,
                    frequency_ppb,
                } => {
                    self.offset_ns += by_ns as f64;
                    self.adjust_ppb = frequency_ppb;
                }
                Steer::Frequency(ppb) => self.adjust_ppb = ppb,
            }
        }
    }

    /// Small noise, deterministic: up to ± `amplitude` ns.
    fn noise(n: u64, amplitude: f64) -> f64 {
        let x = n
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407)
            >> 33;
        (x as f64 / (1u64 << 31) as f64 - 0.5) * 2.0 * amplitude
    }

    fn run(
        error_ppb: f64,
        start_offset_ns: f64,
        noise_ns: f64,
        syncs: u64,
    ) -> (FakeCard, PiServo, f64) {
        let mut card = FakeCard {
            error_ppb,
            adjust_ppb: 0.0,
            offset_ns: start_offset_ns,
        };
        let mut servo = PiServo::new(PiConfig::default(), 0.0);
        let interval_ns = 125_000_000;
        let mut worst_late = 0.0f64;
        for n in 0..syncs {
            card.run(0.125);
            let measured = card.offset_ns + noise(n, noise_ns);
            let steer = servo.sample(measured.round() as i64, (n as i64 + 1) * interval_ns);
            card.apply(steer);
            if n > syncs / 2 {
                worst_late = worst_late.max(card.offset_ns.abs());
            }
        }
        (card, servo, worst_late)
    }

    #[test]
    fn a_card_30_ppm_off_is_stepped_on_and_held_within_a_microsecond() {
        let (card, servo, worst) = run(30_000.0, 3_000_000.0, 0.0, 200);
        assert!(servo.locked());
        assert!(worst < 50.0, "worst {worst} ns");
        assert!(
            (card.adjust_ppb + 30_000.0).abs() < 50.0,
            "{}",
            card.adjust_ppb
        );
    }

    #[test]
    fn noise_of_hardware_stamps_is_filtered_not_amplified() {
        let (_, servo, worst) = run(-12_000.0, 5_000.0, 40.0, 400);
        assert!(servo.locked());
        assert!(worst < 200.0, "worst {worst} ns");
    }

    #[test]
    fn a_leader_step_beyond_a_millisecond_is_stepped_and_relocks() {
        let mut card = FakeCard {
            error_ppb: 5_000.0,
            adjust_ppb: 0.0,
            offset_ns: 0.0,
        };
        let mut servo = PiServo::new(PiConfig::default(), 0.0);
        let mut t = 0;
        for _ in 0..100 {
            card.run(0.125);
            t += 125_000_000;
            card.apply(servo.sample(card.offset_ns as i64, t));
        }
        assert!(servo.locked());
        card.offset_ns += 2_000_000.0;
        card.run(0.125);
        t += 125_000_000;
        let steer = servo.sample(card.offset_ns as i64, t);
        assert!(matches!(steer, Steer::Step { .. }));
        assert!(!servo.locked());
        card.apply(steer);
        for _ in 0..100 {
            card.run(0.125);
            t += 125_000_000;
            card.apply(servo.sample(card.offset_ns as i64, t));
        }
        assert!(servo.locked());
        assert!(card.offset_ns.abs() < 100.0);
    }

    #[test]
    fn the_frequency_asked_is_held_to_the_limit() {
        let config = PiConfig {
            max_ppb: 1_000.0,
            ..PiConfig::default()
        };
        let mut servo = PiServo::new(config, 0.0);
        servo.sample(0, 0);
        let steer = servo.sample(200, 125_000_000);
        match steer {
            Steer::Step { frequency_ppb, .. } | Steer::Frequency(frequency_ppb) => {
                assert!(frequency_ppb.abs() <= 1_000.0)
            }
            Steer::Hold => panic!("held"),
        }
        // Nothing drifts by 40 000 ppm: the time jumped, and that says nothing
        // of the rate.
        let mut servo = PiServo::new(config, 0.0);
        servo.sample(0, 0);
        assert_eq!(servo.sample(5_000_000, 125_000_000), Steer::Hold);
        let step = Steer::Step {
            by_ns: -5_000_000,
            frequency_ppb: 0.0,
        };
        assert_eq!(servo.sample(5_000_000, 250_000_000), step);
    }

    /// Pulled no faster than the limit; and what goes on while the time cannot be
    /// trusted is the rate that held it, not that of a pull under way.
    #[test]
    fn an_offset_goes_by_rate_within_a_limit_and_coasting_is_at_the_good_rate() {
        let mut card = FakeCard {
            offset_ns: 0.0,
            error_ppb: 30_000.0,
            adjust_ppb: 0.0,
        };
        let mut servo = PiServo::new(PiConfig::default(), 0.0);
        let mut t = 0;
        let mut next = |card: &mut FakeCard, servo: &mut PiServo| {
            card.run(0.125);
            t += 125_000_000;
            card.apply(servo.sample(card.offset_ns as i64, t));
            t
        };
        for _ in 0..200 {
            next(&mut card, &mut servo);
        }
        assert!(servo.locked());
        card.offset_ns += 900_000.0;
        for _ in 0..10 {
            next(&mut card, &mut servo);
            let pull = servo.frequency_ppb() + 30_000.0;
            assert!(pull.abs() <= 1.01 * PULL_PPB, "{pull}");
        }
        let t = next(&mut card, &mut servo);
        assert!(matches!(servo.coast(t + 125_000_000), Steer::Frequency(_)));
        let from_good = servo.frequency_ppb() + 30_000.0;
        assert!(from_good.abs() < 100.0, "{from_good}");
        assert_eq!(servo.coast(t + 250_000_000), Steer::Hold);
    }

    #[test]
    fn a_reset_measures_again_from_the_frequency_it_had() {
        let (_, mut servo, _) = run(8_000.0, 0.0, 0.0, 100);
        let before = servo.frequency_ppb();
        servo.reset();
        assert!(!servo.locked());
        assert_eq!(servo.sample(10, 1), Steer::Hold);
        assert_eq!(servo.frequency_ppb(), before);
    }
}
