// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! The stage 2 round trip: a pattern played to the render endpoint that
//! comes back on the capture endpoint, checked frame by frame.
//!
//! Every sample is k / 2^23 for an integer k with |k| <= 2^22, so it is the
//! same in float32 and in 24-bit PCM, and survives either device format
//! unchanged. Channel 0 carries the frame number (mod 2^23), so the checker
//! can find where the pattern is; the other channels carry a hash of the
//! frame number and the channel, always an odd k, so no frame of the
//! pattern is all zeros and a zero frame always means "nothing was there".

pub const SCALE: f32 = 8_388_608.0; // 2^23
const WRAP: u64 = 1 << 23;
const HALF: i64 = 1 << 22;

fn mix(mut x: u64) -> u64 {
    x ^= x >> 33;
    x = x.wrapping_mul(0xff51_afd7_ed55_8ccd);
    x ^= x >> 33;
    x = x.wrapping_mul(0xc4ce_b9fe_1a85_ec53);
    x ^ (x >> 33)
}

/// Sample `channel` of pattern frame `n`.
pub fn sample(n: u64, channel: usize) -> f32 {
    let k = if channel == 0 {
        (n % WRAP) as i64 - HALF
    } else {
        let h = mix(n ^ ((channel as u64) << 48)) % (1 << 21);
        (2 * h as i64 + 1) - (1 << 21)
    };
    k as f32 / SCALE
}

/// The frame number (mod 2^23) that channel 0 carries, if it is a value
/// of the pattern.
pub fn frame_of(s0: f32) -> Option<u64> {
    let k = s0 * SCALE;
    if k.fract() != 0.0 || !(-(HALF as f32)..HALF as f32).contains(&k) {
        return None;
    }
    Some((k as i64 + HALF) as u64)
}

/// A run of all-zero frames after the pattern was found.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ZeroRun {
    pub position: u64,
    pub frames: u64,
}

/// Matching frames in a row before the check counts errors: a render
/// stream's first engine period can be ramped in by the audio engine, so
/// the pattern is only "found" once it has come back intact this long.
pub const SETTLE_FRAMES: u64 = 4_800;

#[derive(Default, Debug)]
pub struct Check {
    /// Frames seen before the pattern settled (not checked).
    pub before_settled: u64,
    run: u64,
    candidate: Option<i64>,
    /// Capture position minus pattern frame, once found.
    pub round_trip: Option<i64>,
    /// Round trips seen after the first (each a change).
    pub round_trip_changes: Vec<(u64, i64)>,
    pub frames: u64,
    pub checked: u64,
    pub leading_zeros: u64,
    pub wrong: u64,
    pub first_wrong: Vec<u64>,
    pub zero_runs: Vec<ZeroRun>,
    pub gaps: u64,
    next_position: Option<u64>,
    zero_start: Option<u64>,
}

impl Check {
    /// One captured frame at device position `position`.
    pub fn frame(&mut self, position: u64, samples: &[f32]) {
        self.frames += 1;
        if let Some(next) = self.next_position {
            if next != position {
                self.gaps += 1;
            }
        }
        self.next_position = Some(position + 1);

        let zero = samples.iter().all(|&s| s == 0.0);
        let Some(rt) = self.round_trip else {
            self.before_settled += 1;
            if zero {
                self.leading_zeros += 1;
                self.run = 0;
                return;
            }
            let found = self
                .find(position, samples)
                .map(|n| position as i64 - n as i64);
            match (found, self.candidate) {
                (Some(r), Some(c)) if r == c => self.run += 1,
                (Some(r), _) => {
                    self.candidate = Some(r);
                    self.run = 1;
                }
                (None, _) => self.run = 0,
            }
            if self.run >= SETTLE_FRAMES {
                self.round_trip = self.candidate;
            }
            return;
        };
        if zero {
            self.zero_start.get_or_insert(position);
            return;
        }
        if let Some(start) = self.zero_start.take() {
            self.zero_runs.push(ZeroRun {
                position: start,
                frames: position - start,
            });
        }
        let n = position as i64 - rt;
        if n >= 0 && Self::matches(n as u64, samples) {
            self.checked += 1;
            return;
        }
        self.mark_wrong(position);
        // The pattern elsewhere: the round trip changed.
        if let Some(m) = self.find(position, samples) {
            let rt2 = position as i64 - m as i64;
            self.round_trip = Some(rt2);
            self.round_trip_changes.push((position, rt2));
        }
    }

    /// Closes a zero run still open at the end.
    pub fn finish(&mut self) {
        if let (Some(start), Some(next)) = (self.zero_start.take(), self.next_position) {
            self.zero_runs.push(ZeroRun {
                position: start,
                frames: next - start,
            });
        }
    }

    fn mark_wrong(&mut self, position: u64) {
        self.wrong += 1;
        if self.first_wrong.len() < 16 {
            self.first_wrong.push(position);
        }
    }

    fn matches(n: u64, samples: &[f32]) -> bool {
        samples
            .iter()
            .enumerate()
            .all(|(c, &s)| s.to_bits() == sample(n, c).to_bits())
    }

    /// The pattern frame these samples are, taking the frame number from
    /// channel 0 and the 2^23 wrap from the capture position (the pattern
    /// starts no later than the capture).
    fn find(&self, position: u64, samples: &[f32]) -> Option<u64> {
        let low = frame_of(*samples.first()?)?;
        // The largest n <= position with n % WRAP == low.
        let r = position % WRAP;
        let n = if r >= low {
            position - (r - low)
        } else {
            position.checked_sub(r + WRAP - low)?
        };
        Self::matches(n, samples).then_some(n)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn frame(n: u64, channels: usize) -> Vec<f32> {
        (0..channels).map(|c| sample(n, c)).collect()
    }

    #[test]
    fn samples_are_exact_in_24_bits_and_never_all_zero() {
        for n in (0..3_000_000u64).step_by(997) {
            for c in 0..8 {
                let s = sample(n, c);
                let k = s * SCALE;
                assert_eq!(k.fract(), 0.0);
                assert!(k.abs() <= HALF as f32);
                // 24-bit PCM and back.
                let pcm = (s as f64 * 8_388_608.0).round() as i32;
                assert_eq!(pcm as f32 / SCALE, s);
            }
            assert!(frame(n, 2).iter().any(|&s| s != 0.0));
            assert_eq!(frame_of(sample(n, 0)), Some(n % WRAP));
        }
    }

    #[test]
    fn a_clean_round_trip_passes() {
        let mut c = Check::default();
        for p in 0..1000u64 {
            c.frame(p, &[0.0, 0.0]);
        }
        // A ramped-in first engine period, then the pattern.
        for p in 1000..1480u64 {
            let s: Vec<f32> = frame(p - 777, 2).iter().map(|x| x * 0.5).collect();
            c.frame(p, &s);
        }
        for p in 1480..100_000u64 {
            c.frame(p, &frame(p - 777, 2));
        }
        c.finish();
        assert_eq!(c.round_trip, Some(777));
        assert_eq!(c.leading_zeros, 1000);
        assert_eq!((c.wrong, c.gaps), (0, 0));
        assert!(c.zero_runs.is_empty() && c.round_trip_changes.is_empty());
        assert_eq!(c.before_settled, 1000 + 480 + SETTLE_FRAMES);
        assert_eq!(c.checked, 100_000 - c.before_settled);
    }

    #[test]
    fn owner_killed_is_a_zero_run_then_the_same_round_trip() {
        let mut c = Check::default();
        for p in 10..20_000u64 {
            let s = if (12_000..12_600).contains(&p) {
                vec![0.0; 2]
            } else {
                frame(p - 10, 2)
            };
            c.frame(p, &s);
        }
        c.finish();
        assert_eq!(c.wrong, 0);
        assert_eq!(
            c.zero_runs,
            vec![ZeroRun {
                position: 12_000,
                frames: 600
            }]
        );
        assert!(c.round_trip_changes.is_empty());
    }

    #[test]
    fn a_repeated_or_wrong_frame_is_caught() {
        let mut c = Check::default();
        let b = 10_000u64;
        for p in 0..b {
            c.frame(p, &frame(p, 2));
        }
        c.frame(b, &frame(b - 1, 2)); // repeated
        let mut bad = frame(b + 1, 2);
        bad[1] = 0.5;
        c.frame(b + 1, &bad);
        for p in b + 2..b + 200 {
            c.frame(p, &frame(p, 2));
        }
        // b re-locks at round trip 1 (a change), b+1 is wrong, and b+2
        // is wrong against round trip 1 and re-locks at 0 (a change).
        assert_eq!(c.wrong, 3);
        assert_eq!(c.first_wrong, vec![b, b + 1, b + 2]);
        assert_eq!(c.round_trip_changes, vec![(b, 1), (b + 2, 0)]);
        assert_eq!(c.round_trip, Some(0));
    }

    #[test]
    fn wrap_of_the_frame_number_is_found() {
        let mut c = Check::default();
        let rt = 4800u64;
        for p in (WRAP + 5_000)..(WRAP + 16_000) {
            c.frame(p, &frame(p - rt, 4));
        }
        assert_eq!(c.round_trip, Some(rt as i64));
        assert_eq!(c.wrong, 0);
    }

    #[test]
    fn gaps_are_counted() {
        let mut c = Check::default();
        c.frame(0, &frame(0, 2));
        c.frame(2, &frame(2, 2));
        assert_eq!(c.gaps, 1);
    }
}
