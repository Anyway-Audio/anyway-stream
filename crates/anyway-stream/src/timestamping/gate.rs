// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! What a Sync may do to a card's clock. PTP is not authenticated and a
//! message may be held up on its way, so one Sync alone never moves the clock
//! far. [`AGREEING`] in a row that say the same do, and so does one that says
//! what the time followed says, which many Syncs made: else somebody who sends
//! one false Sync a second would keep a leader of slow Syncs from the clock.

/// Syncs in a row that must say the same before the card's clock is set by
/// them, at the start and later. A true one between them starts the count
/// again.
pub(crate) const AGREEING: u32 = 4;

/// Further than this from a clock that is held to the leader, a Sync is not
/// taken alone: 100 µs, five times what counts as held.
pub(crate) const APART_HELD_NS: i64 = 100_000;
/// The same of a clock that is not held: 1 ms, where the servo steps.
pub(crate) const APART_NS: i64 = 1_000_000;
/// A Sync says what the time followed says within this: 100 µs, no more than
/// a clock that is held takes from one alone.
pub(crate) const FOLLOWED_NS: i64 = 100_000;

/// Two say the same when they are no further apart than this, and what a clock
/// may drift from one to the other (600 ppm).
const SAME_NS: i64 = 200_000;

/// Which measurements go to the servo.
#[derive(Debug, Default)]
pub(crate) struct Gate {
    /// Whether several have agreed once: the clock is somewhere since.
    begun: bool,
    /// The last one that was not near, by offset and local time, and how many
    /// in a row said the same.
    last: Option<(i64, i64)>,
    agreeing: u32,
}

impl Gate {
    /// Whether the measurement `offset_ns` at local time `local_ns` is to be
    /// used; `held`: the clock is held to the leader; `from_followed_ns`: how
    /// far this Sync is from the time followed, while that is locked.
    pub(crate) fn takes(
        &mut self,
        offset_ns: i64,
        local_ns: i64,
        held: bool,
        from_followed_ns: Option<i64>,
    ) -> bool {
        if from_followed_ns.is_some_and(|ns| ns.unsigned_abs() <= FOLLOWED_NS as u64) {
            (self.begun, self.last) = (true, None);
            return true;
        }
        let bound = if held { APART_HELD_NS } else { APART_NS };
        if self.begun && offset_ns.unsigned_abs() <= bound as u64 {
            // The next one that is far starts the count again.
            self.last = None;
            return true;
        }
        let same = self.last.is_some_and(|(was, at)| {
            let between = local_ns.saturating_sub(at);
            let drift = between.max(0) / 1_000_000 * 600;
            between > 0 && offset_ns.abs_diff(was) <= SAME_NS.saturating_add(drift) as u64
        });
        self.agreeing = if same {
            self.agreeing.saturating_add(1)
        } else {
            1
        };
        self.last = Some((offset_ns, local_ns));
        self.begun |= self.agreeing >= AGREEING;
        self.agreeing >= AGREEING
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const EVERY: i64 = 125_000_000;

    fn taken(gate: &mut Gate, held: bool, offsets: &[i64]) -> Vec<bool> {
        static NOW: std::sync::atomic::AtomicI64 = std::sync::atomic::AtomicI64::new(0);
        let next = || EVERY + NOW.fetch_add(EVERY, std::sync::atomic::Ordering::Relaxed);
        let one = |&offset: &i64| gate.takes(offset, next(), held, None);
        offsets.iter().map(one).collect()
    }

    #[test]
    fn far_ones_are_taken_only_when_several_in_a_row_agree() {
        let mut gate = Gate::default();
        // Nothing is known yet: one that is near is no better than the others.
        let start = [9, 5_000_000_000, 8, 7, 6, 5];
        let expected = [false, false, false, false, false, true];
        assert_eq!(taken(&mut gate, false, &start), expected);
        // Forged ones among true ones, as many as there are, however far.
        for far in [2_000_000, -5_000_000_000, i64::MAX, i64::MIN] {
            for held in [false, true] {
                let mixed: Vec<i64> = (0..40).map(|n| if n % 2 == 0 { far } else { 7 }).collect();
                let expected: Vec<bool> = (0..40).map(|n| n % 2 == 1).collect();
                assert_eq!(taken(&mut gate, held, &mixed), expected, "{far}");
            }
        }
        // Some that do not agree with one another.
        let wild: Vec<i64> = (2..40).map(|n| n * n * 1_000_000).collect();
        assert!(!taken(&mut gate, false, &wild).contains(&true));
        // A leader that has jumped, on a clock that drifts by 500 ppm.
        let jumped: Vec<i64> = (0..6).map(|n| 5_000_000 + n * 62_500).collect();
        let expected = [false, false, false, true, true, true];
        assert_eq!(taken(&mut gate, false, &jumped), expected);
    }

    #[test]
    fn a_clock_that_is_held_is_not_pulled_by_one_either() {
        let mut gate = Gate::default();
        taken(&mut gate, false, &[1; 4]);
        assert_eq!(taken(&mut gate, false, &[300_000]), [true]);
        assert_eq!(
            taken(&mut gate, true, &[300_000, 9, 90_000]),
            [false, true, true]
        );
    }

    /// The reviewer's forger of 2026-12-28: one false Sync a second beside a
    /// leader that sends one a second. No four in a row agree, ever.
    #[test]
    fn a_forger_does_not_keep_the_leader_that_is_followed_from_the_clock() {
        let every = 500_000_000;
        let mut gate = Gate::default();
        let mut takes = |followed: bool| -> Vec<bool> {
            let one = |n: i64| {
                let off = if n % 2 == 0 { 7_000_000 } else { 0 };
                gate.takes(
                    5_000_000_000 + off,
                    n * every,
                    false,
                    followed.then_some(off),
                )
            };
            (0..20).map(one).collect()
        };
        assert!(!takes(false).contains(&true));
        // With the time followed the true ones are told from the others.
        let expected: Vec<bool> = (0..20).map(|n| n % 2 == 1).collect();
        assert_eq!(takes(true), expected);
    }

    #[test]
    fn slow_syncs_agree_too_and_ones_out_of_order_do_not() {
        let mut gate = Gate::default();
        let two_s = 2_000_000_000;
        let takes: Vec<bool> = (1..5)
            .map(|n| gate.takes(7_000_000 + n * 1_000_000, n * two_s, false, None))
            .collect();
        assert_eq!(takes, [false, false, false, true]);
        assert!(!gate.takes(7_000_000, 0, false, None));
    }
}
