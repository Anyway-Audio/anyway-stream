// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! Helpers for the bench tool: a test tone, a peak meter, and real-time
//! scheduling for its loop.

use std::ffi::c_void;
use std::sync::atomic::{AtomicU32, Ordering};

/// The card's sample rate.
const RATE: f64 = 48_000.0;

/// Guards a block on its way back to the card's inputs, in place, as
/// `paradiso::output_guard` does for a float card (this crate does not
/// depend on `paradiso`): a sample that is not a number becomes 0.0, one
/// beyond -1.0..=1.0 is clamped to it, a subnormal becomes 0.0. Gives
/// (clamped, not numbers). Asks for no memory and takes no lock.
pub fn guard_block(samples: &mut [f32]) -> (u64, u64) {
    let (mut clamped, mut non_finite) = (0, 0);
    for sample in samples {
        let mut value = *sample;
        if !value.is_finite() {
            non_finite += 1;
            *sample = 0.0;
            continue;
        }
        if value > 1.0 {
            value = 1.0;
            clamped += 1;
        } else if value < -1.0 {
            value = -1.0;
            clamped += 1;
        }
        if value.abs() < f32::MIN_POSITIVE {
            value = 0.0;
        }
        *sample = value;
    }
    (clamped, non_finite)
}

/// Fills `out` (`frames` interleaved frames of `channels`) with a sine of
/// `hz` at `level_db` dBFS peak, as it sounds from card frame
/// `first_frame` on, so consecutive blocks join without a phase jump.
/// `only` (0-based) puts the tone on that channel alone and leaves the
/// others exactly 0.0.
pub fn tone_block(
    first_frame: u64,
    frames: usize,
    channels: usize,
    only: Option<usize>,
    hz: f64,
    level_db: f64,
    out: &mut [f32],
) {
    let amp = 10f64.powf(level_db / 20.0);
    for i in 0..frames {
        let cycles = ((first_frame + i as u64) as f64 * hz / RATE).fract();
        let s = (amp * (cycles * std::f64::consts::TAU).sin()) as f32;
        for c in 0..channels {
            out[i * channels + c] = if only.is_none_or(|n| n == c) { s } else { 0.0 };
        }
    }
}

/// The highest absolute sample of `channel` in interleaved `samples`, in
/// dBFS; negative infinity for silence.
pub fn peak_db(samples: &[f32], channels: usize, channel: usize) -> f64 {
    db(peak(samples, channels, channel))
}

/// The highest absolute sample of `channel` in interleaved `samples`.
pub fn peak(samples: &[f32], channels: usize, channel: usize) -> f32 {
    samples
        .iter()
        .skip(channel)
        .step_by(channels)
        .fold(0.0f32, |p, s| p.max(s.abs()))
}

/// A peak (0 or more) in dBFS; negative infinity for 0.
pub fn db(peak: f32) -> f64 {
    20.0 * (peak as f64).log10()
}

/// The card's most channels each way.
pub const MAX_CHANNELS: usize = 256;

/// Peaks per channel, raised by one thread and taken by another without
/// locking or allocating: the real-time loop notes, the printing thread takes.
pub struct Peaks([AtomicU32; MAX_CHANNELS]);

impl Default for Peaks {
    fn default() -> Peaks {
        Peaks([const { AtomicU32::new(0) }; MAX_CHANNELS])
    }
}

impl Peaks {
    /// Raises `channel`'s peak to `peak` (0 or more) if it is higher.
    /// Channels from MAX_CHANNELS on are ignored.
    pub fn note(&self, channel: usize, peak: f32) {
        if let Some(p) = self.0.get(channel) {
            // For floats of 0 or more, the order of the bits is the order of the values.
            p.fetch_max(peak.abs().to_bits(), Ordering::Relaxed);
        }
    }

    /// `channel`'s peak since the last take, which starts it again at 0.
    pub fn take(&self, channel: usize) -> f32 {
        self.0
            .get(channel)
            .map_or(0.0, |p| f32::from_bits(p.swap(0, Ordering::Relaxed)))
    }
}

/// Mach absolute-time ticks in `ns` nanoseconds, for a timebase of
/// `numer`/`denom` nanoseconds per tick.
fn ns_to_ticks(ns: u64, numer: u32, denom: u32) -> u32 {
    (ns as u128 * denom as u128 / numer.max(1) as u128).min(u32::MAX as u128) as u32
}

/// Asks macOS to run the calling thread as real-time (the Mach time
/// constraint policy): every `period_ns` it needs up to `computation_ns` of
/// CPU, finished within the period. On a loaded Mac an ordinary thread was
/// measured falling more than 3 ms behind, past the card's input lead, so
/// the frames it wrote late were never heard. `Err` holds the kern_return_t.
pub fn make_thread_real_time(period_ns: u64, computation_ns: u64) -> Result<(), i32> {
    let mut tb = Timebase { numer: 0, denom: 0 };
    unsafe { mach_timebase_info(&mut tb) };
    let mut policy = TimeConstraint {
        period: ns_to_ticks(period_ns, tb.numer, tb.denom),
        computation: ns_to_ticks(computation_ns, tb.numer, tb.denom),
        constraint: ns_to_ticks(period_ns, tb.numer, tb.denom),
        preemptible: 1,
    };
    set_policy(
        THREAD_TIME_CONSTRAINT_POLICY,
        &mut policy as *mut TimeConstraint as *mut c_void,
        THREAD_TIME_CONSTRAINT_POLICY_COUNT,
    )
}

/// Puts the calling thread back on the ordinary policy, for work that may
/// block or allocate (re-attaching after a channel change). `Err` holds the
/// kern_return_t.
pub fn make_thread_standard() -> Result<(), i32> {
    const THREAD_STANDARD_POLICY: u32 = 1;
    let mut none = 0u32;
    set_policy(
        THREAD_STANDARD_POLICY,
        &mut none as *mut u32 as *mut c_void,
        0,
    )
}

#[repr(C)]
struct Timebase {
    numer: u32,
    denom: u32,
}
#[repr(C)]
struct TimeConstraint {
    period: u32,
    computation: u32,
    constraint: u32,
    preemptible: i32,
}
const THREAD_TIME_CONSTRAINT_POLICY: u32 = 2;
const THREAD_TIME_CONSTRAINT_POLICY_COUNT: u32 = 4;
extern "C" {
    fn mach_timebase_info(info: *mut Timebase) -> i32;
    fn mach_thread_self() -> u32;
    fn mach_port_deallocate(task: u32, name: u32) -> i32;
    static mach_task_self_: u32;
    fn thread_policy_set(thread: u32, flavor: u32, info: *mut c_void, count: u32) -> i32;
}

fn set_policy(flavor: u32, info: *mut c_void, count: u32) -> Result<(), i32> {
    let st = unsafe {
        let thread = mach_thread_self();
        let st = thread_policy_set(thread, flavor, info, count);
        mach_port_deallocate(mach_task_self_, thread);
        st
    };
    if st == 0 {
        Ok(())
    } else {
        Err(st)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_looped_block_is_guarded_to_full_scale() {
        let mut block = [
            0.5,
            1.0,
            -1.0,
            1.5,
            -2.0,
            f32::MAX,
            f32::NAN,
            f32::INFINITY,
            f32::NEG_INFINITY,
            f32::MIN_POSITIVE / 4.0,
        ];
        assert_eq!(guard_block(&mut block), (3, 3));
        assert_eq!(block, [0.5, 1.0, -1.0, 1.0, -1.0, 1.0, 0.0, 0.0, 0.0, 0.0]);
    }

    #[test]
    fn ticks_from_nanoseconds() {
        // Apple silicon: 125/3 ns a tick, 24 MHz.
        assert_eq!(ns_to_ticks(1_000_000, 125, 3), 24_000);
        assert_eq!(ns_to_ticks(250_000, 125, 3), 6_000);
        // Intel: 1 ns a tick.
        assert_eq!(ns_to_ticks(1_000_000, 1, 1), 1_000_000);
        assert_eq!(ns_to_ticks(u64::MAX, 1, 1), u32::MAX);
    }

    #[test]
    fn a_thread_can_be_made_real_time() {
        let r = std::thread::spawn(|| make_thread_real_time(1_000_000, 250_000))
            .join()
            .unwrap();
        assert_eq!(r, Ok(()));
    }

    #[test]
    fn a_real_time_thread_can_go_back_to_standard() {
        let r = std::thread::spawn(|| {
            make_thread_real_time(1_000_000, 250_000)?;
            make_thread_standard()?;
            make_thread_real_time(1_000_000, 250_000)
        })
        .join()
        .unwrap();
        assert_eq!(r, Ok(()));
    }

    #[test]
    fn peaks_keep_the_highest_until_taken() {
        let p = Peaks::default();
        p.note(3, 0.25);
        p.note(3, 0.5);
        p.note(3, 0.125);
        p.note(MAX_CHANNELS, 1.0);
        assert_eq!(p.take(3), 0.5);
        assert_eq!(p.take(3), 0.0);
        assert_eq!(p.take(0), 0.0);
        assert_eq!(p.take(MAX_CHANNELS), 0.0);
        assert_eq!(db(p.take(1)), f64::NEG_INFINITY);
    }

    #[test]
    fn tone_is_phase_continuous_across_blocks() {
        let mut a = vec![0.0f32; 48 * 2];
        let mut b = vec![0.0f32; 48 * 2];
        let mut whole = vec![0.0f32; 96 * 2];
        tone_block(0, 48, 2, None, 1000.0, -20.0, &mut a);
        tone_block(48, 48, 2, None, 1000.0, -20.0, &mut b);
        tone_block(0, 96, 2, None, 1000.0, -20.0, &mut whole);
        let joined: Vec<f32> = a.into_iter().chain(b).collect();
        assert_eq!(joined, whole);
    }

    #[test]
    fn tone_level() {
        let mut out = vec![0.0f32; 48_000 * 2];
        tone_block(0, 48_000, 2, None, 1000.0, -20.0, &mut out);
        let db = peak_db(&out, 2, 0);
        assert!((db + 20.0).abs() < 0.01, "{db}");
        assert!((peak_db(&out, 2, 1) + 20.0).abs() < 0.01);
    }

    #[test]
    fn tone_single_channel() {
        let mut out = vec![1.0f32; 480 * 4];
        tone_block(5, 480, 4, Some(2), 1000.0, -20.0, &mut out);
        for frame in out.chunks(4) {
            assert_eq!(frame[0], 0.0);
            assert_eq!(frame[1], 0.0);
            assert_eq!(frame[3], 0.0);
        }
        assert!(peak_db(&out, 4, 2) > -21.0);
    }

    #[test]
    fn peak_of_silence() {
        let out = vec![0.0f32; 64];
        assert_eq!(peak_db(&out, 2, 0), f64::NEG_INFINITY);
        assert_eq!(peak_db(&[], 2, 1), f64::NEG_INFINITY);
    }

    #[test]
    fn peak_picks_the_channel() {
        let s = [0.5f32, 0.0, -0.1, 0.0];
        assert!((peak_db(&s, 2, 0) + 6.0206).abs() < 1e-3);
        assert_eq!(peak_db(&s, 2, 1), f64::NEG_INFINITY);
    }
}
