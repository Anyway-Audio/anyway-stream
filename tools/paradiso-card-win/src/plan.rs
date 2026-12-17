// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! Platform-free parts: the steering schedule, the loop's copy plan and the
//! fuzzer's random numbers.

use paradiso_card_layout::MAX_PPM;

/// Nominal for `settle` s, each ratio for `hold` s, then nominal again.
#[derive(Clone, Debug, PartialEq)]
pub struct Schedule {
    steps: Vec<(f64, f64)>, // (start second, ppm)
    end: f64,
}

impl Schedule {
    pub fn new(ppm: &[f64], hold: u64, settle: u64) -> Result<Schedule, String> {
        if let Some(p) = ppm.iter().find(|p| !p.is_finite() || p.abs() > MAX_PPM) {
            return Err(format!("ratio {p} ppm is outside ±{MAX_PPM}"));
        }
        let mut steps = vec![(0.0, 0.0)];
        let mut t = settle as f64;
        for &p in ppm {
            steps.push((t, p));
            t += hold as f64;
        }
        steps.push((t, 0.0));
        Ok(Schedule {
            steps,
            end: t + settle as f64,
        })
    }

    /// The ppm in force `seconds` after the start, or None after the end.
    pub fn ppm_at(&self, seconds: f64) -> Option<f64> {
        if seconds >= self.end {
            return None;
        }
        self.steps
            .iter()
            .rev()
            .find(|(start, _)| seconds >= *start)
            .map(|(_, p)| *p)
    }

    pub fn seconds(&self) -> f64 {
        self.end
    }
}

/// Where the loop copies from next: `next` unless it fell out of the ring
/// (or was never set), in which case from as far back as the ring still
/// holds, but not before the frame the card reached when the owner attached.
pub fn copy_from(next: Option<u64>, head: u64, ring_frames: u64) -> u64 {
    let oldest = head.saturating_sub(ring_frames / 2);
    match next {
        Some(n) if n >= oldest => n,
        _ => oldest,
    }
}

/// xorshift64*: deterministic for a seed, good enough to fuzz with.
pub struct Rng(u64);

impl Rng {
    pub fn new(seed: u64) -> Rng {
        Rng(seed | 1)
    }

    pub fn next(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        self.0 = x;
        x.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }

    /// Uniform enough in 0..n (n > 0).
    pub fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn schedule_steps_through_the_ratios() {
        let s = Schedule::new(&[100.0, -100.0], 10, 5).unwrap();
        assert_eq!(s.ppm_at(0.0), Some(0.0));
        assert_eq!(s.ppm_at(4.9), Some(0.0));
        assert_eq!(s.ppm_at(5.0), Some(100.0));
        assert_eq!(s.ppm_at(15.0), Some(-100.0));
        assert_eq!(s.ppm_at(25.0), Some(0.0));
        assert_eq!(s.ppm_at(30.0), None);
        assert_eq!(s.seconds(), 30.0);
    }

    #[test]
    fn schedule_refuses_out_of_range() {
        assert!(Schedule::new(&[1000.1], 1, 1).is_err());
        assert!(Schedule::new(&[f64::NAN], 1, 1).is_err());
        assert!(Schedule::new(&[-1000.0], 1, 1).is_ok());
    }

    #[test]
    fn copy_from_stays_in_the_ring() {
        assert_eq!(copy_from(None, 10_000, 8192), 10_000 - 4096);
        assert_eq!(copy_from(None, 100, 8192), 0);
        assert_eq!(copy_from(Some(9_000), 10_000, 8192), 9_000);
        assert_eq!(copy_from(Some(1_000), 10_000, 8192), 10_000 - 4096);
    }
}
