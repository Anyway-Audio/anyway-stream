// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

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
//!
//! A [`CaptureSource`] is the sender's whole side: it reads a buffer of
//! every channel the card has, at the network's rate, and sends the
//! channels picked, in the order picked.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use crate::clock::{ClockModel, MediaClock};
use crate::playout::{FrameSource, Playout};
use crate::proto::pcm::Encoding;
use crate::ring::{self, RingReader, RingWriter, Snapshot};
use crate::send_session::{
    check_channels, check_format, PacketSource, SendError, FRAMES_PER_PACKET, SAMPLE_RATE,
};
use crate::stamp_line::StampLine;

/// How long after capture a sample is sent, by default: it must cover the
/// sound card's block (10 ms is asked for on Linux) and the time the card
/// takes to deliver it. A Linux card that keeps running over its buffer at
/// that is opened again at larger blocks, which `anyway-stream-audio`'s
/// `Input::block_frames` tells: 768 frames at 48 kHz still fits (a block
/// was at most 24.0 ms old when given, on a Raspberry Pi 5), larger ones
/// need a longer delay.
pub const DEFAULT_CAPTURE_DELAY_MS: f64 = 25.0;

/// Which time a packet of captured audio is stamped with.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub enum CaptureStamp {
    /// When its first sample was captured (AES67's meaning). The packet
    /// arrives the capture delay and a packet time after its timestamp:
    /// 26 ms by default, which a receiver with a shorter fixed delay
    /// cannot play.
    #[default]
    Captured,
    /// The packet's own place in the stream, as for a tone: the audio is
    /// then said to be younger than it is by the capture delay, and a
    /// receiver with a short fixed delay (Dante's in AES67 mode has 2 ms)
    /// has the packet in time. Sources with the same delay stay in step
    /// with each other, and are that delay out of step with one stamped as
    /// captured.
    Sent,
}

/// Makes a capture buffer of `capacity_frames` frames (rounded up to a
/// power of two) for a card running at `device_rate`.
pub fn buffer(
    channels: usize,
    device_rate: u32,
    capacity_frames: usize,
) -> (CaptureWriter, CaptureReader) {
    let (ring, reader) = ring::ring(channels, capacity_frames);
    let anchor = Arc::new(Snapshot::new([0; 3]));
    let counts = Arc::new(Counted::default());
    (
        CaptureWriter {
            ring,
            anchor: anchor.clone(),
            head: 0,
            channels: channels.max(1),
            line: StampLine::new(device_rate),
            counts: counts.clone(),
        },
        CaptureReader {
            ring: reader,
            anchor,
            counts,
            rate: device_rate,
            device_rate: device_rate as f64,
        },
    )
}

/// What became of the blocks' stamps since a capture buffer was made (see
/// [`CaptureReader::stamp_counts`]).
#[non_exhaustive]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct StampCounts {
    /// Blocks whose stamp was over 1 ms off and not believed, since a block
    /// after them was where the card's frames say: the thread that takes
    /// the card's audio was held off, and nothing of it is heard.
    pub late: u64,
    /// Times the stamps stayed off and were believed: the card lost frames
    /// (its buffer ran over) or gave more, or the clock jumped. Each is a
    /// break in what is sent.
    pub steps: u64,
}

/// [`StampCounts`], as the writer shares them.
#[derive(Default)]
struct Counted {
    late: AtomicU64,
    steps: AtomicU64,
}

/// The sound card's side of a capture buffer.
pub struct CaptureWriter {
    ring: RingWriter,
    /// Whether a block has arrived, then a frame number and the local time
    /// it was captured.
    anchor: Arc<Snapshot<3>>,
    /// The card's frame count: one past the newest frame held.
    head: u32,
    channels: usize,
    /// When its blocks were captured, by their stamps and their frames.
    line: StampLine,
    counts: Arc<Counted>,
}

impl CaptureWriter {
    /// With the stamp as it is, to compare with.
    #[cfg(test)]
    pub(crate) fn write_raw(&mut self, samples: &[f32], at_ns: i64) {
        self.anchor.write([1, self.head as u64, at_ns as u64]);
        self.ring.put(self.head, samples);
        self.head = self.ring.head().unwrap_or(self.head);
    }

    /// Appends a block (interleaved) whose first frame was captured at
    /// `first_frame_local_ns`. Never waits and never asks for memory.
    ///
    /// The stamp may be late, as when the thread that takes the block is
    /// held off before it reads the clock. One over 1 ms from where the
    /// block before and its frames put it is not believed until the next
    /// blocks agree with it, for 30 ms and four blocks (two blocks for one
    /// over 8 ms late after a quiet time; 250 ms where they do not agree
    /// with each other); until then the block follows the one before. See [`CaptureReader::stamp_counts`].
    pub fn write(&mut self, samples: &[f32], first_frame_local_ns: i64) {
        let frames = (samples.len() / self.channels) as u32;
        let captured_ns = self.line.block(first_frame_local_ns, frames);
        let counts = self.line.counts;
        self.counts.late.store(counts.late, Ordering::Relaxed);
        self.counts.steps.store(counts.steps, Ordering::Relaxed);
        self.anchor.write([1, self.head as u64, captured_ns as u64]);
        self.ring.put(self.head, samples);
        self.head = self.ring.head().unwrap_or(self.head);
    }
}

/// The sender's side of a capture buffer. A clone reads the same audio
/// from its own position, and counts its own underruns from zero.
///
/// As a [`FrameSource`] it gives only `read_frames`, `newest` and
/// `generation`, and
/// keeps the trait's other defaults: a [`crate::playout::Playout`] over it counts every
/// frame as audio, so its delivery log (see [`crate::delivery`]) says
/// nothing about frames read before they were captured, which come out
/// as silence.
#[derive(Clone)]
pub struct CaptureReader {
    ring: RingReader,
    anchor: Arc<Snapshot<3>>,
    counts: Arc<Counted>,
    rate: u32,
    device_rate: f64,
}

impl CaptureReader {
    /// One past the newest frame held.
    pub fn head(&self) -> u32 {
        self.ring.head().unwrap_or(0)
    }

    /// What became of the stamps of the card's blocks (see
    /// [`CaptureWriter::write`]), since the buffer was made. The same for
    /// every reader of it.
    pub fn stamp_counts(&self) -> StampCounts {
        StampCounts {
            late: self.counts.late.load(Ordering::Relaxed),
            steps: self.counts.steps.load(Ordering::Relaxed),
        }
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

    // The card's audio is written in order with no gaps, so every frame
    // before the head is audio for good.
    fn newest(&mut self) -> Option<u32> {
        self.ring.head()
    }

    fn generation(&mut self) -> Option<u64> {
        Some(self.ring.generation())
    }
}

/// A sound card's input as a stream's audio: the card's channels picked
/// (numbered from 0, in the order given, a channel more than once if
/// asked), read at the network's rate a fixed delay after capture.
///
/// Every device channel is brought to the network's rate and the pick is
/// taken from those. Once made, filling a packet asks for no memory,
/// whatever it is asked to fill.
///
/// It feeds streams of one rate and packet: 48 kHz in 1 ms packets (the
/// defaults of [`crate::send_session::SendConfig`]) when made with
/// [`CaptureSource::new`], or those given to
/// [`CaptureSource::for_stream`]. A packet asked for at another rate is
/// sent as silence and counted in [`CaptureSource::mismatched_packets`].
///
/// The card is read at the stream's rate whatever its own: from a card at
/// another rate the audio is converted, and from one at the stream's rate
/// only the difference between the two clocks is steered out (a card's
/// crystal is not the network's clock), so the samples sent are never the
/// card's own, bit for bit.
///
/// The stream it feeds must have as many channels as the pick: each call
/// of [`PacketSource::fill`] must ask for one packet (its packet's frames)
/// of `pick.len()` channels, which is what a
/// [`crate::send_session::SendSession`] whose `SendConfig::channels` is
/// `pick.len()`, at the same rate and packet, asks for. Any other length is
/// a bug in the caller: a debug build panics, and a release build sends the
/// packet as silence and counts it in
/// [`CaptureSource::mismatched_packets`].
pub struct CaptureSource {
    reader: CaptureReader,
    playout: Playout,
    device_channels: usize,
    device_rate: u32,
    /// The stream's rate and its packet's frames.
    stream_rate: u32,
    packet_frames: u32,
    pick: Vec<u16>,
    /// One packet of every device channel, at the network's rate.
    block: Vec<f32>,
    delay_frames: i64,
    stamp: CaptureStamp,
    peak: f32,
    /// The smallest gap, in device frames, between the newest frame held
    /// and the last one a packet needed; `i32::MAX` when none was measured.
    margin_frames: i32,
    /// Packets asked for at another length than one of the pick's.
    mismatched: u64,
}

/// The fastest card a capture source takes. A packet's audio (4 ms at
/// most, from a card up to 768 kHz feeding a 44.1 kHz stream: about 3,400
/// frames), with the resampler's reach, is what its [`Playout`] sets aside
/// (see [`Playout::with_max_block`]), so that rendering never asks for
/// memory.
const MAX_DEVICE_RATE: u32 = 768_000;

impl CaptureSource {
    /// A source reading `reader`, a buffer of all `device_channels` of a
    /// card running at `device_rate`, and sending the channels in `pick`,
    /// each sample `delay_ms` after it was captured (see
    /// [`DEFAULT_CAPTURE_DELAY_MS`]).
    ///
    /// `device_channels` and `device_rate` must be the reader's own (the
    /// ones its [`buffer`] was made with), and the rate 1 to 768 kHz:
    /// otherwise [`SendError::Capture`]. Refused with
    /// [`SendError::Channels`] for a pick that is empty, longer than 8, or
    /// names a channel the device does not have. The stream sent must have
    /// `pick.len()` channels (see [`CaptureSource`]).
    pub fn new(
        reader: CaptureReader,
        device_channels: usize,
        device_rate: u32,
        pick: &[u16],
        delay_ms: f64,
    ) -> Result<CaptureSource, SendError> {
        CaptureSource::for_stream(
            reader,
            device_channels,
            device_rate,
            pick,
            delay_ms,
            SAMPLE_RATE,
            FRAMES_PER_PACKET,
        )
    }

    /// [`CaptureSource::new`] for a stream at `stream_rate` in packets of
    /// `packet_frames`: one of the forms a stream is sent in
    /// ([`crate::send_session::check_format`], for one channel), or
    /// [`SendError::Format`]. The delay is counted at the stream's rate.
    /// From a card at `stream_rate` nothing is converted, only steered
    /// (see [`CaptureSource`]).
    pub fn for_stream(
        reader: CaptureReader,
        device_channels: usize,
        device_rate: u32,
        pick: &[u16],
        delay_ms: f64,
        stream_rate: u32,
        packet_frames: u32,
    ) -> Result<CaptureSource, SendError> {
        check_format(stream_rate, Encoding::L16, 1, packet_frames)?;
        let held = (reader.ring.channels(), reader.rate);
        if held != (device_channels, device_rate) {
            return Err(SendError::Capture(format!(
                "the capture buffer holds {} channels at {} Hz, not the {device_channels} channels at {device_rate} Hz given",
                held.0, held.1
            )));
        }
        if device_rate == 0 || device_rate > MAX_DEVICE_RATE {
            return Err(SendError::Capture(format!(
                "a capture device at {device_rate} Hz is not taken: 1 to {MAX_DEVICE_RATE} Hz"
            )));
        }
        check_channels(u16::try_from(pick.len()).unwrap_or(u16::MAX))?;
        if pick
            .iter()
            .any(|&channel| channel as usize >= device_channels)
        {
            return Err(SendError::Channels);
        }
        Ok(CaptureSource {
            reader,
            // A packet at a time: no more need be set aside.
            playout: Playout::with_max_block(
                device_channels,
                device_rate,
                stream_rate,
                packet_frames as usize,
            ),
            device_channels,
            device_rate,
            stream_rate,
            packet_frames,
            pick: pick.to_vec(),
            block: vec![0.0; packet_frames as usize * device_channels],
            delay_frames: delay_frames(delay_ms, stream_rate),
            stamp: CaptureStamp::default(),
            peak: 0.0,
            margin_frames: i32::MAX,
            mismatched: 0,
        })
    }

    /// The same source, its packets stamped with the time `stamp` says
    /// ([`CaptureStamp::Captured`] unless this is called). The audio in
    /// each packet is the same either way.
    pub fn stamped(mut self, stamp: CaptureStamp) -> CaptureSource {
        self.stamp = stamp;
        self
    }

    /// Packets sent as silence because they were asked for at another
    /// length than one packet of the pick's channels (in a release build;
    /// a debug build panics instead). Nonzero means the stream's channel
    /// count is not the pick's length.
    pub fn mismatched_packets(&self) -> u64 {
        self.mismatched
    }

    /// The loudest sample sent since this was last called, as a fraction
    /// of full scale; 0 for silence.
    pub fn take_peak(&mut self) -> f32 {
        std::mem::take(&mut self.peak)
    }

    /// How much faster the network's clock runs than the card's, in parts
    /// per million, as the read rate is steered now.
    pub fn correction_ppm(&self) -> f64 {
        self.playout.stats().correction_ppm
    }

    /// The tightest margin, in ms, since this was last called: how long
    /// before a packet needed it the newest audio had been captured.
    /// Negative means a packet needed audio not yet captured (the delay is
    /// too short). `None` when nothing was read since.
    pub fn take_margin_ms(&mut self) -> Option<f64> {
        let margin = std::mem::replace(&mut self.margin_frames, i32::MAX);
        (margin != i32::MAX).then_some(margin as f64 * 1000.0 / self.device_rate as f64)
    }
}

/// How many frames of the stream a [`CaptureSource`] made with a capture
/// delay of `delay_ms` keeps between capture and send: each packet's
/// timestamp is its first frame's capture instant (unless it is stamped
/// as sent, [`CaptureStamp::Sent`]), and it is sent this
/// many frames after that (plus the packet time, as a packet leaves when
/// its last frame is due).
pub fn delay_frames(delay_ms: f64, stream_rate: u32) -> i64 {
    (delay_ms * stream_rate as f64 / 1000.0).round() as i64
}

impl PacketSource for CaptureSource {
    fn fill(
        &mut self,
        frame: i64,
        model: &ClockModel,
        media: &MediaClock,
        samples: &mut [f32],
    ) -> i64 {
        // The audio read is that captured the delay ago, whatever the
        // packet is stamped with.
        let first_frame = frame - self.delay_frames;
        let stamp = match self.stamp {
            CaptureStamp::Captured => first_frame,
            CaptureStamp::Sent => frame,
        };
        let channels = self.pick.len();
        let expected = self.packet_frames as usize * channels;
        debug_assert!(
            samples.len() == expected,
            "asked for {} samples, not one packet of the pick's {channels} channels ({expected}): \
             the stream's channel count must be the pick's length",
            samples.len()
        );
        // Read at the stream's rate it was made for only: a stream at
        // another rate would carry its audio at the wrong pitch, so it is
        // sent silent and counted.
        if samples.len() != expected || media.sample_rate != self.stream_rate {
            samples.fill(0.0);
            self.mismatched += 1;
            return stamp;
        }
        let taken_at = model.local_ns(media.ptp_ns(first_frame));
        let block = &mut self.block[..];
        match self.reader.position_at(taken_at) {
            Some(target) => {
                self.playout.render(&mut self.reader, target, block);
                if let Some((next, _)) = self.playout.position() {
                    let needed = next.wrapping_add(self.playout.reach_ahead());
                    let margin = self.reader.head().wrapping_sub(needed) as i32;
                    self.margin_frames = self.margin_frames.min(margin);
                }
            }
            None => block.fill(0.0),
        }
        for (out, all) in samples
            .chunks_exact_mut(channels)
            .zip(block.chunks_exact(self.device_channels))
        {
            for (sample, &channel) in out.iter_mut().zip(&self.pick) {
                *sample = all[channel as usize];
            }
        }
        self.peak = samples.iter().fold(self.peak, |p, s| p.max(s.abs()));
        stamp
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::clock::{ClockModel, MediaClock};
    use crate::playout::Playout;
    use crate::send_session::{PacketSource, SendError};

    const MEDIA: MediaClock = MediaClock {
        sample_rate: 48_000,
        offset: 0,
    };

    /// A second of a 4-channel card at 48 kHz, each channel holding its
    /// own level (0.1, 0.2, 0.3, 0.4), captured from local time 0.
    fn four_level_card() -> CaptureReader {
        let (mut writer, reader) = buffer(4, 48_000, 65_536);
        let block: Vec<f32> = (0..480).flat_map(|_| [0.1f32, 0.2, 0.3, 0.4]).collect();
        for n in 0..100 {
            writer.write(&block, n * 10_000_000);
        }
        reader
    }

    /// A quarter of a second of a 4-channel card whose every sample is its
    /// own number, so that audio read from another place shows.
    fn numbered_card() -> CaptureReader {
        let (mut writer, reader) = buffer(4, 48_000, 65_536);
        for block in 0..100i64 {
            let samples: Vec<f32> = (0..480 * 4)
                .map(|n| ((block * 480 * 4 + n) % 9_973) as f32 / 9_973.0 - 0.5)
                .collect();
            writer.write(&samples, block * 10_000_000);
        }
        reader
    }

    #[test]
    fn a_source_stamped_as_sent_returns_the_frame_it_was_asked_for() {
        let reader = numbered_card();
        let model = ClockModel::fixed(0, 0);
        let new = || CaptureSource::new(reader.clone(), 4, 48_000, &[2, 0], 25.0).unwrap();
        let mut captured = new();
        let mut sent = new().stamped(CaptureStamp::Sent);
        let mut loudest = 0f32;
        for packet in 0..400 {
            let frame = 24_000 + packet * 48;
            let (mut a, mut b) = ([0f32; 96], [0f32; 96]);
            assert_eq!(captured.fill(frame, &model, &MEDIA, &mut a), frame - 1_200);
            assert_eq!(sent.fill(frame, &model, &MEDIA, &mut b), frame);
            assert_eq!(a.map(f32::to_bits), b.map(f32::to_bits), "packet {packet}");
            loudest = b.iter().fold(loudest, |p, s| p.max(s.abs()));
        }
        assert!(loudest > 0.4, "{loudest}");
        assert_eq!(captured.take_margin_ms(), sent.take_margin_ms());
        // A stream at another rate than the source's is silent, and stamped
        // the same way.
        let other = MediaClock {
            sample_rate: 44_100,
            offset: 0,
        };
        let mut samples = [1f32; 96];
        assert_eq!(sent.fill(50_000, &model, &other, &mut samples), 50_000);
        assert_eq!((samples, sent.mismatched_packets()), ([0.0; 96], 1));
    }

    #[test]
    fn the_default_is_still_the_capture_time() {
        assert_eq!(CaptureStamp::default(), CaptureStamp::Captured);
        let model = ClockModel::fixed(0, 0);
        let mut samples = [0f32; 48];
        let new = || CaptureSource::new(four_level_card(), 4, 48_000, &[0], 25.0).unwrap();
        for mut source in [new(), new().stamped(CaptureStamp::Captured)] {
            let frame = source.fill(24_000, &model, &MEDIA, &mut samples);
            assert_eq!(frame, 24_000 - 1_200);
        }
    }

    #[test]
    fn a_pick_takes_device_channels_in_its_order() {
        let reader = four_level_card();
        let mut source = CaptureSource::new(reader.clone(), 4, 48_000, &[2, 0, 3], 25.0)
            .expect("the pick is taken");
        // Local time is PTP time.
        let model = ClockModel::fixed(0, 0);
        let mut samples = [0f32; 48 * 3];
        let mut taken = 0;
        for packet in 0..20 {
            let frame = 24_000 + packet * 48;
            taken = source.fill(frame, &model, &MEDIA, &mut samples);
            assert_eq!(taken, frame - 1_200, "taken 25 ms before");
        }
        assert_eq!(taken, 24_000 + 19 * 48 - 1_200);
        for frame in samples.as_chunks::<3>().0 {
            for (got, want) in frame.iter().zip([0.3f32, 0.1, 0.4]) {
                assert!((got - want).abs() < 1e-3, "{frame:?}");
            }
        }
        assert!((source.take_peak() - 0.4).abs() < 1e-3);
        assert_eq!(source.take_peak(), 0.0, "the peak starts again");
        assert!(source.correction_ppm().abs() < 1.0);
        // The newest frame held is a second in; the packets read 0.5 s in.
        let margin = source.take_margin_ms().expect("a margin was measured");
        assert!(margin > 490.0 && margin < 530.0, "{margin} ms");
        assert_eq!(source.take_margin_ms(), None);

        // A pick may repeat a channel, and need not start at the first.
        let mut source = CaptureSource::new(reader, 4, 48_000, &[1, 1], 25.0).unwrap();
        let mut samples = [0f32; 48 * 2];
        for packet in 0..20 {
            source.fill(24_000 + packet * 48, &model, &MEDIA, &mut samples);
        }
        assert!(samples.iter().all(|s| (s - 0.2).abs() < 1e-3));
    }

    #[test]
    fn a_pick_beyond_the_device_or_of_nine_is_refused() {
        let refused = |device_channels: usize, pick: &[u16]| {
            let (_, reader) = buffer(device_channels, 48_000, 1024);
            matches!(
                CaptureSource::new(reader, device_channels, 48_000, pick, 25.0),
                Err(SendError::Channels)
            )
        };
        assert!(refused(4, &[]));
        assert!(refused(4, &[4]));
        assert!(refused(4, &[0, 1, 7]));
        assert!(refused(16, &[0; 9]));
        assert!(refused(16, &[0, 1, 2, 3, 4, 5, 6, 7, 8]));
        assert!(!refused(8, &[0, 1, 2, 3, 4, 5, 6, 7]));
        assert!(!refused(16, &[15]));
        assert!(!refused(1, &[0, 0]));
    }

    #[test]
    fn a_reader_of_other_channels_or_rate_is_refused() {
        let text = |result: Result<CaptureSource, SendError>| match result {
            Ok(_) => panic!("accepted"),
            Err(error) => error.to_string(),
        };
        let (_, reader) = buffer(4, 48_000, 1024);
        assert_eq!(
            text(CaptureSource::new(reader.clone(), 2, 48_000, &[0], 25.0)),
            "the capture buffer holds 4 channels at 48000 Hz, not the 2 channels at 48000 Hz given"
        );
        assert!(matches!(
            CaptureSource::new(reader.clone(), 4, 44_100, &[0], 25.0),
            Err(SendError::Capture(_))
        ));
        assert!(CaptureSource::new(reader, 4, 48_000, &[0], 25.0).is_ok());
        for rate in [0, 768_001] {
            let (_, reader) = buffer(1, rate, 1024);
            assert_eq!(
                text(CaptureSource::new(reader, 1, rate, &[0], 25.0)),
                format!("a capture device at {rate} Hz is not taken: 1 to 768000 Hz")
            );
        }
        let (_, reader) = buffer(1, 768_000, 1024);
        assert!(CaptureSource::new(reader, 1, 768_000, &[0], 25.0).is_ok());
    }

    /// A packet whose length is not one packet of the pick's channels:
    /// the stream's channel count differs from the pick's length.
    fn fill_of_the_wrong_length() -> CaptureSource {
        let reader = four_level_card();
        let mut source = CaptureSource::new(reader, 4, 48_000, &[0, 1], 25.0).unwrap();
        let mut samples = [1f32; 48 * 3];
        source.fill(24_000, &ClockModel::fixed(0, 0), &MEDIA, &mut samples);
        assert!(samples.iter().all(|s| *s == 0.0), "silence, not misread");
        source
    }

    #[test]
    #[cfg(debug_assertions)]
    #[should_panic(expected = "one packet of the pick's 2 channels")]
    fn a_packet_of_another_length_is_a_bug() {
        fill_of_the_wrong_length();
    }

    #[test]
    #[cfg(not(debug_assertions))]
    fn a_packet_of_another_length_is_silent_and_counted() {
        let mut source = fill_of_the_wrong_length();
        assert_eq!(source.mismatched_packets(), 1);
        let mut samples = [0f32; 48 * 2];
        source.fill(24_048, &ClockModel::fixed(0, 0), &MEDIA, &mut samples);
        assert_eq!(source.mismatched_packets(), 1);
        assert!(samples.iter().any(|s| *s != 0.0));
    }

    #[test]
    fn a_capture_source_is_silent_until_audio_arrives() {
        let (_writer, reader) = buffer(2, 48_000, 1024);
        let mut source = CaptureSource::new(reader, 2, 48_000, &[0, 1], 25.0).unwrap();
        let mut samples = [1f32; 96];
        source.fill(48_000, &ClockModel::fixed(0, 0), &MEDIA, &mut samples);
        assert!(samples.iter().all(|s| *s == 0.0));
        assert_eq!(source.take_peak(), 0.0);
        assert_eq!(source.take_margin_ms(), None);
    }

    /// A 44.1 kHz stream's "1 ms" packet is 48 frames, as at 48 kHz: the
    /// length fits, but the audio, brought to 48 kHz, would play at the
    /// wrong pitch. Sent silent and counted instead.
    #[test]
    fn a_capture_source_sends_nothing_into_a_stream_at_another_rate() {
        let (mut writer, reader) = buffer(1, 48_000, 65_536);
        writer.write(&[0.5f32; 48_000], 1_000_000_000);
        let mut source = CaptureSource::new(reader, 1, 48_000, &[0], 25.0).unwrap();
        let mut samples = [1f32; 48];
        let media = MediaClock {
            sample_rate: 44_100,
            offset: 0,
        };
        source.fill(
            44_100 + 44_100 / 2,
            &ClockModel::fixed(0, 0),
            &media,
            &mut samples,
        );
        assert!(samples.iter().all(|s| *s == 0.0));
        assert_eq!(source.mismatched_packets(), 1);
    }

    /// A second of a 2-channel card at `rate`, levels 0.25 and -0.5,
    /// captured from local time 0.
    fn level_card(rate: u32) -> CaptureReader {
        let (mut writer, reader) = buffer(2, rate, 4 * rate as usize);
        let block: Vec<f32> = (0..rate / 100).flat_map(|_| [0.25f32, -0.5]).collect();
        for n in 0..100 {
            writer.write(&block, n * 10_000_000);
        }
        reader
    }

    #[test]
    fn a_source_for_a_stream_reads_the_card_at_the_streams_rate_and_packet() {
        let model = ClockModel::fixed(0, 0);
        // (card rate, stream rate, packet frames): the card at the stream's
        // rate, and cards at other rates converted to it.
        for (card, stream, packet) in [
            (96_000, 96_000, 96),
            (48_000, 96_000, 24),
            (44_100, 44_100, 48),
            (48_000, 192_000, 192),
            (192_000, 44_100, 6),
        ] {
            let media = MediaClock {
                sample_rate: stream,
                offset: 0,
            };
            let mut source =
                CaptureSource::for_stream(level_card(card), 2, card, &[1, 0], 25.0, stream, packet)
                    .unwrap();
            let mut samples = vec![0f32; packet as usize * 2];
            let delay = (0.025 * stream as f64).round() as i64;
            for n in 0..40 {
                let frame = stream as i64 / 2 + n * packet as i64;
                let taken = source.fill(frame, &model, &media, &mut samples);
                assert_eq!(taken, frame - delay, "{card} -> {stream}");
            }
            for pair in samples.as_chunks::<2>().0 {
                assert!((pair[0] + 0.5).abs() < 1e-3, "{card} -> {stream}: {pair:?}");
                assert!(
                    (pair[1] - 0.25).abs() < 1e-3,
                    "{card} -> {stream}: {pair:?}"
                );
            }
            assert_eq!(source.mismatched_packets(), 0);
            // A packet asked at another rate than the source's: silent.
            let other = MediaClock {
                sample_rate: if stream == 48_000 { 96_000 } else { 48_000 },
                offset: 0,
            };
            source.fill(stream as i64, &model, &other, &mut samples);
            assert!(samples.iter().all(|s| *s == 0.0));
            assert_eq!(source.mismatched_packets(), 1);
        }
    }

    #[test]
    fn a_source_for_a_stream_not_sent_in_that_form_is_refused() {
        for (rate, packet) in [(32_000, 32), (96_000, 6), (48_000, 0), (44_100, 193)] {
            let (_, reader) = buffer(1, 48_000, 1024);
            assert!(
                matches!(
                    CaptureSource::for_stream(reader, 1, 48_000, &[0], 25.0, rate, packet),
                    Err(SendError::Format(_))
                ),
                "{rate} Hz, {packet} frames"
            );
        }
    }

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
