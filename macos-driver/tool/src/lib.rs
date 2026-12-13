//! Helpers for the bench tool: a test tone, a peak meter, and real-time
//! scheduling for its loop.

/// The card's sample rate.
const RATE: f64 = 48_000.0;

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
    let peak = samples
        .iter()
        .skip(channel)
        .step_by(channels)
        .fold(0.0f32, |p, s| p.max(s.abs()));
    20.0 * (peak as f64).log10()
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
    extern "C" {
        fn mach_timebase_info(info: *mut Timebase) -> i32;
        fn mach_thread_self() -> u32;
        fn mach_port_deallocate(task: u32, name: u32) -> i32;
        static mach_task_self_: u32;
        fn thread_policy_set(thread: u32, flavor: u32, info: *mut TimeConstraint, count: u32) -> i32;
    }
    const THREAD_TIME_CONSTRAINT_POLICY: u32 = 2;
    const THREAD_TIME_CONSTRAINT_POLICY_COUNT: u32 = 4;
    let mut tb = Timebase { numer: 0, denom: 0 };
    unsafe { mach_timebase_info(&mut tb) };
    let mut policy = TimeConstraint {
        period: ns_to_ticks(period_ns, tb.numer, tb.denom),
        computation: ns_to_ticks(computation_ns, tb.numer, tb.denom),
        constraint: ns_to_ticks(period_ns, tb.numer, tb.denom),
        preemptible: 1,
    };
    let st = unsafe {
        let thread = mach_thread_self();
        let st = thread_policy_set(
            thread,
            THREAD_TIME_CONSTRAINT_POLICY,
            &mut policy,
            THREAD_TIME_CONSTRAINT_POLICY_COUNT,
        );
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
        let r = std::thread::spawn(|| make_thread_real_time(1_000_000, 250_000)).join().unwrap();
        assert_eq!(r, Ok(()));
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
