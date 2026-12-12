//! Plays a received stream out of a sound card, locked to the media clock.
//!
//! The sound card asks for audio in blocks, at its own idea of the sample
//! rate. Each time it asks, the caller says which stream timestamp should
//! be coming out of the converter at the moment the block starts playing.
//! [`Playout`] reads the receiver at a fractional position that is steered
//! toward that target by adjusting the read rate a few parts per million,
//! so the card stays aligned with the network clock without ever skipping
//! or repeating a sample.
//!
//! The same loop runs the other way for capture (see [`crate::capture`]):
//! the source is then the sound card's audio and the output is the stream.

use crate::resample::{SincKernel, TAPS};

/// Audio that can be read by frame number: a received stream by RTP
/// timestamp, or captured audio by the sound card's frame count.
pub trait FrameSource {
    /// Copies the frames starting at `position` into `out` (interleaved),
    /// with silence for any that are not held.
    fn read_frames(&mut self, position: u32, out: &mut [f32]);
}

/// Loop natural frequency, rad/s. Slow enough that timing noise in the
/// callback does not turn into audible pitch movement.
const OMEGA: f64 = std::f64::consts::TAU * 0.1;
const KP: f64 = 2.0 * 0.707 * OMEGA;
const KI: f64 = OMEGA * OMEGA;
/// Time constant of the smoothing applied to the measured error, seconds.
const SMOOTHING_S: f64 = 0.25;
/// Largest rate correction: far beyond any real clock difference.
const MAX_CORRECTION: f64 = 1000e-6;
/// An error this large is a discontinuity, not drift: jump instead of slew.
const RESYNC_S: f64 = 0.05;

/// Source frames of working space set aside up front.
const RESERVED_FRAMES: usize = 16_384;

#[derive(Debug, Clone, Copy, Default)]
pub struct PlayoutStats {
    /// Times the read position was jumped to the target.
    pub resyncs: u64,
    /// Smoothed distance from the target, in stream frames.
    pub error_frames: f64,
    /// Read-rate correction in parts per million: how much faster the
    /// network's clock runs than the sound card's.
    pub correction_ppm: f64,
}

pub struct Playout {
    kernel: SincKernel,
    channels: usize,
    stream_rate: f64,
    device_rate: f64,
    /// Read position: the timestamp of a whole frame plus a fraction.
    position: Option<(u32, f64)>,
    integral: f64,
    smoothed_error_s: f64,
    block: Vec<f32>,
    stats: PlayoutStats,
}

impl Playout {
    /// `stream_rate` is the rate of the source being read and `device_rate`
    /// the rate of the output being produced.
    pub fn new(channels: usize, stream_rate: u32, device_rate: u32) -> Self {
        let cutoff = (device_rate as f64 / stream_rate as f64).min(1.0);
        Playout {
            kernel: SincKernel::new(cutoff),
            channels,
            stream_rate: stream_rate as f64,
            device_rate: device_rate as f64,
            position: None,
            integral: 0.0,
            smoothed_error_s: 0.0,
            // Room for any block a sound card is likely to ask for, so
            // that rendering does not have to ask for memory.
            block: Vec::with_capacity(RESERVED_FRAMES * channels),
            stats: PlayoutStats::default(),
        }
    }

    pub fn stats(&self) -> PlayoutStats {
        self.stats
    }

    /// The stream position of the next frame to be produced.
    pub fn position(&self) -> Option<(u32, f64)> {
        self.position
    }

    /// Fills `out` (interleaved, the stream's channel count) with the audio
    /// that belongs at `target`: the source position, as a whole frame and
    /// a fraction, that should be playing when this block's first frame is.
    pub fn render<S: FrameSource>(&mut self, source: &mut S, target: (u32, f64), out: &mut [f32]) {
        let channels = self.channels;
        let frames = out.len() / channels;
        if frames == 0 {
            return;
        }
        let block_s = frames as f64 / self.device_rate;

        // How far the read position is from where it should be.
        let error_s = self.position.map(|(whole, fraction)| {
            (target.0.wrapping_sub(whole) as i32 as f64 + (target.1 - fraction)) / self.stream_rate
        });
        let (whole, fraction) = match (self.position, error_s) {
            (Some(position), Some(error_s)) if error_s.abs() <= RESYNC_S => {
                let blend = 1.0 - (-block_s / SMOOTHING_S).exp();
                self.smoothed_error_s += (error_s - self.smoothed_error_s) * blend;
                position
            }
            _ => {
                // First block, or the clock or stream jumped. The rate
                // already learned is still right, so keep it.
                if self.position.is_some() {
                    self.stats.resyncs += 1;
                }
                self.smoothed_error_s = 0.0;
                target
            }
        };

        self.integral = (self.integral + KI * self.smoothed_error_s * block_s)
            .clamp(-MAX_CORRECTION, MAX_CORRECTION);
        let correction =
            (KP * self.smoothed_error_s + self.integral).clamp(-MAX_CORRECTION, MAX_CORRECTION);
        let step = self.stream_rate / self.device_rate * (1.0 + correction);

        // The source frames this block touches, with the kernel's reach on
        // either side.
        let end = fraction + frames as f64 * step;
        let source_frames = end.ceil() as usize + TAPS;
        self.block.resize(source_frames * channels, 0.0);
        let first = whole.wrapping_sub((TAPS / 2 - 1) as u32);
        source.read_frames(first, &mut self.block);

        for (index, frame) in out.chunks_exact_mut(channels).enumerate() {
            let at = fraction + index as f64 * step;
            let base = at.floor();
            let source = &self.block[base as usize * channels..];
            self.kernel.interpolate(source, channels, at - base, frame);
        }

        self.position = Some((whole.wrapping_add(end.floor() as u32), end - end.floor()));
        self.stats.error_frames = self.smoothed_error_s * self.stream_rate;
        self.stats.correction_ppm = correction * 1e6;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::receiver::{Receiver, ReceiverConfig};
    use crate::ring::RingReader;
    use crate::sender::Packetizer;
    use paradiso_proto::pcm::Encoding;

    const RATE: u32 = 48_000;
    const TONE_HZ: f64 = 1_000.0;
    const LINK_OFFSET: f64 = 480.0;

    /// A stream carrying a 1 kHz tone whose phase is zero at timestamp 0,
    /// delivered to a receiver just ahead of where playout reads.
    struct Stream {
        receiver: Receiver,
        reader: RingReader,
        packetizer: Packetizer,
        next: u32,
    }

    impl Stream {
        fn new() -> Self {
            let receiver = Receiver::new(ReceiverConfig {
                payload_type: 97,
                encoding: Encoding::L24,
                channels: 1,
                sample_rate: RATE,
                capacity_frames: 8192,
            });
            Stream {
                reader: receiver.reader(),
                receiver,
                packetizer: Packetizer::new(97, Encoding::L24, 1, 1, 0),
                next: 0,
            }
        }

        fn deliver_until(&mut self, timestamp: f64) {
            let mut packet = Vec::new();
            while (self.next as f64) < timestamp {
                let audio: Vec<f32> = (0..48)
                    .map(|i| {
                        let n = (self.next + i) as f64;
                        (0.5 * (std::f64::consts::TAU * TONE_HZ * n / RATE as f64).sin()) as f32
                    })
                    .collect();
                self.packetizer.packet(self.next, &audio, &mut packet);
                self.receiver.push(&packet, 0, None).unwrap();
                self.next += 48;
            }
        }
    }

    /// Runs a sound card whose true rate is `device_true_hz` (it believes
    /// `device_nominal`), asking for blocks of 512 frames, with the caller's
    /// idea of "now" wrong by up to `timing_noise_s` each time.
    /// Returns the output and the playout.
    fn run(
        device_nominal: u32,
        device_true_hz: f64,
        timing_noise_s: f64,
        seconds: f64,
    ) -> (Vec<f32>, Playout) {
        let mut stream = Stream::new();
        let mut playout = Playout::new(1, RATE, device_nominal);
        let mut out = Vec::new();
        let mut block = [0f32; 512];
        let mut seed = 0x2545_f491_4f6c_dd1du64;
        let mut played = 0u64;
        let start_s = 0.05;
        while (played as f64) < seconds * device_true_hz {
            let true_time = start_s + played as f64 / device_true_hz;
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            let noise = ((seed >> 11) as f64 / (1u64 << 53) as f64 - 0.5) * 2.0 * timing_noise_s;
            let media = (true_time + noise) * RATE as f64;
            stream.deliver_until(true_time * RATE as f64 + 96.0);
            let target = media - LINK_OFFSET;
            playout.render(
                &mut stream.reader,
                (target.floor() as u32, target - target.floor()),
                &mut block,
            );
            out.extend_from_slice(&block);
            played += 512;
        }
        (out, playout)
    }

    /// Where playout should be reading after `played` device frames.
    fn true_target(played: usize, device_true_hz: f64) -> f64 {
        (0.05 + played as f64 / device_true_hz) * RATE as f64 - LINK_OFFSET
    }

    fn position_error_frames(playout: &Playout, played: usize, device_true_hz: f64) -> f64 {
        let (whole, fraction) = playout.position().unwrap();
        whole as f64 + fraction - true_target(played, device_true_hz)
    }

    /// Largest jump between consecutive samples, against what a pure tone
    /// of this level and frequency can do at this rate.
    fn worst_step_ratio(audio: &[f32], rate: f64) -> f64 {
        let limit = 0.5 * std::f64::consts::TAU * TONE_HZ / rate;
        let worst = audio
            .windows(2)
            .map(|w| (w[1] - w[0]).abs() as f64)
            .fold(0.0, f64::max);
        worst / limit
    }

    #[test]
    fn a_matched_clock_plays_the_stream_sample_for_sample() {
        let (out, playout) = run(RATE, RATE as f64, 0.0, 2.0);
        assert_eq!(playout.stats().resyncs, 0);
        assert!(playout.stats().correction_ppm.abs() < 0.01);
        // Output frame k is stream frame (start + k) exactly.
        let start = true_target(0, RATE as f64);
        for (k, sample) in out.iter().enumerate().skip(1000) {
            let n = start + k as f64;
            let exact = 0.5 * (std::f64::consts::TAU * TONE_HZ * n / RATE as f64).sin();
            assert!((*sample as f64 - exact).abs() < 2e-6, "frame {k}");
        }
    }

    #[test]
    fn follows_a_sound_card_that_runs_fast() {
        // The card's crystal is 150 ppm fast, and the callback's sense of
        // time is off by up to 0.3 ms each block.
        let device_true = RATE as f64 * (1.0 + 150e-6);
        let (out, playout) = run(RATE, device_true, 300e-6, 60.0);
        let stats = playout.stats();
        assert_eq!(stats.resyncs, 0);
        // A fast card consumes more frames per second, so each one must
        // advance the stream by less.
        assert!(
            (stats.correction_ppm + 150.0).abs() < 25.0,
            "{} ppm",
            stats.correction_ppm
        );
        let error = position_error_frames(&playout, out.len(), device_true);
        assert!(error.abs() < 4.0, "position off by {error:.2} frames");
        // And the audio is one unbroken tone throughout, settling included.
        assert!(worst_step_ratio(&out, device_true) < 1.01);
    }

    #[test]
    fn converts_to_a_different_sample_rate() {
        let (out, playout) = run(44_100, 44_100.0, 0.0, 3.0);
        assert_eq!(playout.stats().resyncs, 0);
        let error = position_error_frames(&playout, out.len(), 44_100.0);
        assert!(error.abs() < 0.01, "position off by {error:.4} frames");
        // The tone is still 1 kHz: count cycles over the last second.
        let tail = &out[out.len() - 44_100..];
        let cycles = tail
            .windows(2)
            .filter(|w| w[0] < 0.0 && w[1] >= 0.0)
            .count();
        assert!((999..=1001).contains(&cycles), "{cycles} cycles");
        assert!(worst_step_ratio(&out[2000..], 44_100.0) < 1.01);
    }

    #[test]
    fn jumps_when_the_target_does() {
        let mut stream = Stream::new();
        stream.deliver_until(60_000.0);
        let mut playout = Playout::new(1, RATE, RATE);
        let mut block = [0f32; 512];
        playout.render(&mut stream.reader, (10_000, 0.0), &mut block);
        playout.render(&mut stream.reader, (10_512, 0.0), &mut block);
        assert_eq!(playout.stats().resyncs, 0);
        // The clock steps by half a second.
        playout.render(&mut stream.reader, (35_024, 0.25), &mut block);
        assert_eq!(playout.stats().resyncs, 1);
        assert_eq!(playout.position(), Some((35_536, 0.25)));
    }
}
