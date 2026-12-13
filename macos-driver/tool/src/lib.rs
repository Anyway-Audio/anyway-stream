//! Signal helpers for the bench tool: a test tone and a peak meter.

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

#[cfg(test)]
mod tests {
    use super::*;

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
