//! Audio captured from a sound card, held so that a sender can read it at
//! the network's rate.
//!
//! The card delivers blocks at its own rate, each stamped with when its
//! first frame was captured. [`CaptureBuffer`] keeps the audio addressed by
//! the card's running frame count and remembers that stamp, so it can say
//! which frame was being captured at any moment. A sender asks for the
//! position at the instant a packet's first sample represents and reads
//! from there with [`crate::playout::Playout`], which absorbs the difference
//! between the two clocks.

use crate::playout::FrameSource;

pub struct CaptureBuffer {
    ring: Vec<f32>,
    mask: usize,
    channels: usize,
    device_rate: f64,
    /// The card's frame count: one past the newest frame held.
    head: u32,
    /// A frame number and the local time it was captured.
    anchor: Option<(u32, i64)>,
}

impl CaptureBuffer {
    /// `capacity_frames` is rounded up to a power of two.
    pub fn new(channels: usize, device_rate: u32, capacity_frames: usize) -> Self {
        let capacity = capacity_frames.max(64).next_power_of_two();
        CaptureBuffer {
            ring: vec![0.0; capacity * channels],
            mask: capacity - 1,
            channels,
            device_rate: device_rate as f64,
            head: 0,
            anchor: None,
        }
    }

    /// Appends a block (interleaved) whose first frame was captured at
    /// `first_frame_local_ns`.
    pub fn write(&mut self, samples: &[f32], first_frame_local_ns: i64) {
        self.anchor = Some((self.head, first_frame_local_ns));
        for frame in samples.chunks_exact(self.channels) {
            let slot = (self.head as usize & self.mask) * self.channels;
            self.ring[slot..slot + self.channels].copy_from_slice(frame);
            self.head = self.head.wrapping_add(1);
        }
    }

    /// One past the newest frame held.
    pub fn head(&self) -> u32 {
        self.head
    }

    /// The frame, whole and fraction, that was (or will be) captured at
    /// `local_ns`, judged from the latest block's timestamp. `None` until a
    /// block has arrived.
    pub fn position_at(&self, local_ns: i64) -> Option<(u32, f64)> {
        let (frame, at_ns) = self.anchor?;
        let offset = (local_ns - at_ns) as f64 * self.device_rate / 1e9;
        let whole = offset.floor();
        Some((frame.wrapping_add(whole as i64 as u32), offset - whole))
    }
}

impl FrameSource for CaptureBuffer {
    fn read_frames(&mut self, position: u32, out: &mut [f32]) {
        let capacity = self.mask + 1;
        for (index, frame) in out.chunks_exact_mut(self.channels).enumerate() {
            let at = position.wrapping_add(index as u32);
            let age = self.head.wrapping_sub(at) as i32;
            if age > 0 && age as usize <= capacity {
                let slot = (at as usize & self.mask) * self.channels;
                frame.copy_from_slice(&self.ring[slot..slot + self.channels]);
            } else {
                frame.fill(0.0);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::playout::Playout;

    #[test]
    fn holds_audio_by_frame_count_and_knows_when_each_was_captured() {
        let mut buffer = CaptureBuffer::new(2, 48_000, 256);
        assert_eq!(buffer.position_at(0), None);
        let block: Vec<f32> = (0..100).flat_map(|n| [n as f32, -(n as f32)]).collect();
        buffer.write(&block, 1_000_000_000);
        buffer.write(&block, 1_000_000_000 + 100 * 20_833);
        assert_eq!(buffer.head(), 200);

        let mut out = [9f32; 8];
        buffer.read_frames(98, &mut out);
        assert_eq!(out, [98.0, -98.0, 99.0, -99.0, 0.0, 0.0, 1.0, -1.0]);
        // Not captured yet: silence.
        buffer.read_frames(199, &mut out);
        assert_eq!(out, [99.0, -99.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0]);

        // 1 ms after the second block began is 48 frames into it.
        let (frame, fraction) = buffer
            .position_at(1_000_000_000 + 100 * 20_833 + 1_000_000)
            .unwrap();
        assert_eq!(frame, 148);
        assert!(fraction < 1e-6);
        // And times before the block count backwards.
        let (frame, _) = buffer
            .position_at(1_000_000_000 + 100 * 20_833 - 500_000)
            .unwrap();
        assert_eq!(frame, 76);
    }

    /// A 44.1 kHz card running 80 ppm slow captures a 1 kHz tone; a sender
    /// reads it into 48 kHz packets timed by the network clock.
    #[test]
    fn a_sender_reads_a_card_at_another_rate_and_drifting() {
        const MEDIA_RATE: f64 = 48_000.0;
        const DELAY_S: f64 = 0.025;
        let device_true = 44_100.0 * (1.0 - 80e-6);
        let tone = |seconds: f64| 0.5 * (std::f64::consts::TAU * 1_000.0 * seconds).sin();

        let mut buffer = CaptureBuffer::new(1, 44_100, 8192);
        let mut reader = Playout::new(1, 44_100, 48_000);
        let mut captured = 0u64; // device frames delivered
        let mut seed = 0x9e37_79b9_7f4a_7c15u64;
        let mut out = Vec::new();
        let mut packet = [0f32; 48];
        let packets = 40_000; // 40 s

        for p in 0..packets {
            // This packet's first sample represents this instant...
            let audio_time = 0.1 + p as f64 * 48.0 / MEDIA_RATE;
            // ...and it is assembled a little later, once the card has
            // delivered the audio.
            let wall_time = audio_time + DELAY_S;
            while (captured + 512) as f64 / device_true <= wall_time {
                let block: Vec<f32> = (0..512)
                    .map(|i| tone((captured + i) as f64 / device_true) as f32)
                    .collect();
                seed = seed.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1);
                let noise_ns = ((seed >> 33) % 400_000) as i64 - 200_000; // ±0.2 ms
                let stamp = (captured as f64 / device_true * 1e9) as i64 + noise_ns;
                buffer.write(&block, stamp);
                captured += 512;
            }
            let target = buffer.position_at((audio_time * 1e9) as i64).unwrap();
            reader.render(&mut buffer, target, &mut packet);
            out.extend_from_slice(&packet);
        }

        let stats = reader.stats();
        assert_eq!(stats.resyncs, 0);
        // The card is slow, so each stream frame advances it by less. The
        // figure moves a little with the noise on the block timestamps.
        assert!(
            (stats.correction_ppm + 80.0).abs() < 40.0,
            "{} ppm",
            stats.correction_ppm
        );

        // The read position matches the instant the next packet represents.
        let (whole, fraction) = reader.position().unwrap();
        let next_audio_time = 0.1 + packets as f64 * 48.0 / MEDIA_RATE;
        let error = whole as f64 + fraction - next_audio_time * device_true;
        assert!(error.abs() < 4.0, "position off by {error:.2} frames");

        // The stream carries an unbroken 1 kHz tone at its own rate.
        let limit = 0.5 * std::f64::consts::TAU * 1_000.0 / MEDIA_RATE;
        let settled = &out[48_000..];
        let worst = settled
            .windows(2)
            .map(|w| (w[1] - w[0]).abs() as f64)
            .fold(0.0, f64::max);
        assert!(worst < limit * 1.01, "step {worst} against {limit}");
        let tail = &out[out.len() - 48_000..];
        let cycles = tail
            .windows(2)
            .filter(|w| w[0] < 0.0 && w[1] >= 0.0)
            .count();
        assert!((999..=1001).contains(&cycles), "{cycles} cycles");
    }
}
