// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! Audio captured from a sound card, held so that a sender can read it at
//! the network's rate.
//!
//! The card delivers blocks at its own rate, each stamped with when its
//! first frame was captured. The buffer keeps the audio addressed by the
//! card's running frame count and remembers that stamp, so it can say
//! which frame was being captured at any moment. A sender asks for the
//! position at the instant a packet's first sample represents and reads
//! from there with [`crate::playout::Playout`], which absorbs the difference
//! between the two clocks.
//!
//! The buffer comes as two halves. The [`CaptureWriter`] goes to the sound
//! card's callback and the [`CaptureReader`] to the sender; they share the
//! audio without a lock (see [`crate::ring`]), so the callback never waits.

use std::sync::Arc;

use crate::playout::FrameSource;
use crate::ring::{self, RingReader, RingWriter, Snapshot};

/// Makes a capture buffer of `capacity_frames` frames (rounded up to a
/// power of two) for a card running at `device_rate`.
pub fn buffer(
    channels: usize,
    device_rate: u32,
    capacity_frames: usize,
) -> (CaptureWriter, CaptureReader) {
    let (ring, reader) = ring::ring(channels, capacity_frames);
    let anchor = Arc::new(Snapshot::new([0; 3]));
    (
        CaptureWriter {
            ring,
            anchor: anchor.clone(),
            head: 0,
        },
        CaptureReader {
            ring: reader,
            anchor,
            device_rate: device_rate as f64,
        },
    )
}

/// The sound card's side of a capture buffer.
pub struct CaptureWriter {
    ring: RingWriter,
    /// Whether a block has arrived, then a frame number and the local time
    /// it was captured.
    anchor: Arc<Snapshot<3>>,
    /// The card's frame count: one past the newest frame held.
    head: u32,
}

impl CaptureWriter {
    /// Appends a block (interleaved) whose first frame was captured at
    /// `first_frame_local_ns`. Never waits and never asks for memory.
    pub fn write(&mut self, samples: &[f32], first_frame_local_ns: i64) {
        self.anchor
            .write([1, self.head as u64, first_frame_local_ns as u64]);
        self.ring.put(self.head, samples);
        self.head = self.ring.head().unwrap_or(self.head);
    }
}

/// The sender's side of a capture buffer.
pub struct CaptureReader {
    ring: RingReader,
    anchor: Arc<Snapshot<3>>,
    device_rate: f64,
}

impl CaptureReader {
    /// One past the newest frame held.
    pub fn head(&self) -> u32 {
        self.ring.head().unwrap_or(0)
    }

    /// The frame, whole and fraction, that was (or will be) captured at
    /// `local_ns`, judged from the latest block's timestamp. `None` until a
    /// block has arrived.
    pub fn position_at(&self, local_ns: i64) -> Option<(u32, f64)> {
        let [present, frame, at_ns] = self.anchor.read();
        if present == 0 {
            return None;
        }
        let offset = (local_ns - at_ns as i64) as f64 * self.device_rate / 1e9;
        let whole = offset.floor();
        Some((
            (frame as u32).wrapping_add(whole as i64 as u32),
            offset - whole,
        ))
    }
}

impl FrameSource for CaptureReader {
    fn read_frames(&mut self, position: u32, out: &mut [f32]) {
        self.ring.read(position, out);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::playout::Playout;

    #[test]
    fn holds_audio_by_frame_count_and_knows_when_each_was_captured() {
        let (mut writer, mut buffer) = buffer(2, 48_000, 256);
        assert_eq!(buffer.position_at(0), None);
        assert_eq!(buffer.head(), 0);
        let block: Vec<f32> = (0..100).flat_map(|n| [n as f32, -(n as f32)]).collect();
        writer.write(&block, 1_000_000_000);
        writer.write(&block, 1_000_000_000 + 100 * 20_833);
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

        let (mut writer, mut buffer) = buffer(1, 44_100, 8192);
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
                writer.write(&block, stamp);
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
