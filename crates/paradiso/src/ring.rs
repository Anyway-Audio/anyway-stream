// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! Audio and small values shared between threads without locks.
//!
//! A sound card's callback runs on a real-time thread that must never
//! wait: not for a lock another thread holds, and not for memory. The two
//! types here let it share data with ordinary threads anyway.
//!
//! [`ring`] makes a ring of audio addressed by frame number, with one
//! writer and any number of readers. [`Snapshot`] publishes a few words
//! that are always read together.
//!
//! Neither uses `unsafe`: every shared word is an atomic.

use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::Arc;

use crate::playout::FrameSource;

// Every access is sequentially consistent. That costs little at audio
// rates, and it is what makes the reader's check sound: if a reader saw a
// slot the writer had reused, the writer raised the floor before that, so
// the reader's later look at the floor sees it raised.
const ORDER: Ordering = Ordering::SeqCst;

const NO_HEAD: u64 = u64::MAX;

struct Shared {
    samples: Box<[AtomicU32]>,
    /// For each frame slot, whether audio was put there: silence that
    /// was sent is audio, silence left where a packet never came is not.
    written: Box<[AtomicBool]>,
    mask: usize,
    channels: usize,
    /// One past the newest frame held, or `NO_HEAD`.
    head: AtomicU64,
    /// The oldest frame held. Raised before a slot is reused.
    floor: AtomicU32,
}

impl Shared {
    fn capacity(&self) -> usize {
        self.mask + 1
    }
}

/// Makes a ring holding `capacity_frames` frames (rounded up to a power of
/// two, at least 64) of `channels` channels.
pub fn ring(channels: usize, capacity_frames: usize) -> (RingWriter, RingReader) {
    let capacity = capacity_frames.max(64).next_power_of_two();
    let shared = Arc::new(Shared {
        samples: (0..capacity * channels)
            .map(|_| AtomicU32::new(0))
            .collect(),
        written: (0..capacity).map(|_| AtomicBool::new(false)).collect(),
        mask: capacity - 1,
        channels,
        head: AtomicU64::new(NO_HEAD),
        floor: AtomicU32::new(0),
    });
    (
        RingWriter {
            shared: shared.clone(),
            head: None,
            floor: 0,
        },
        RingReader {
            shared,
            underrun_frames: 0,
        },
    )
}

/// The writing side of a ring. There is only ever one.
pub struct RingWriter {
    shared: Arc<Shared>,
    head: Option<u32>,
    floor: u32,
}

impl RingWriter {
    pub fn capacity_frames(&self) -> usize {
        self.shared.capacity()
    }

    /// One past the newest frame written.
    pub fn head(&self) -> Option<u32> {
        self.head
    }

    /// A new reader of this ring.
    pub fn reader(&self) -> RingReader {
        RingReader {
            shared: self.shared.clone(),
            underrun_frames: 0,
        }
    }

    /// Forgets everything held. The next [`RingWriter::put`] starts afresh
    /// at whatever position it names.
    pub fn reset(&mut self) {
        self.head = None;
        self.shared.head.store(NO_HEAD, ORDER);
    }

    /// Stores `samples` (interleaved) with its first frame at `position`.
    ///
    /// Writing past the head moves the head and leaves silence in any
    /// frames skipped. Writing behind the head fills in frames that were
    /// missing; `position` must then be within the ring's capacity of the
    /// head, which the caller checks.
    pub fn put(&mut self, position: u32, samples: &[f32]) {
        let channels = self.shared.channels;
        let capacity = self.shared.capacity();
        // More than the ring holds: only the end of it can be kept.
        let surplus = (samples.len() / channels).saturating_sub(capacity);
        let position = position.wrapping_add(surplus as u32);
        let samples = &samples[surplus * channels..];
        let frames = samples.len() / channels;
        let end = position.wrapping_add(frames as u32);

        let Some(head) = self.head else {
            self.set_floor(position);
            self.store(position, samples);
            self.set_head(end);
            return;
        };

        let new_head = if end.wrapping_sub(head) as i32 > 0 {
            end
        } else {
            head
        };
        // Tell readers which frames are about to be overwritten.
        let lowest = new_head.wrapping_sub(capacity as u32);
        if lowest.wrapping_sub(self.floor) as i32 > 0 {
            self.set_floor(lowest);
        }

        let ahead = position.wrapping_sub(head) as i32;
        if ahead > 0 {
            // Silence whatever was skipped so stale audio never replays.
            let skipped = (ahead as usize).min(capacity);
            self.clear(position.wrapping_sub(skipped as u32), skipped);
        }
        let before_floor = self.floor.wrapping_sub(position) as i32 > 0;
        if before_floor {
            // Older than anything held: the frames between this and the
            // floor were never written.
            let gap = self.floor.wrapping_sub(end) as i32;
            if gap > 0 {
                self.clear(end, gap as usize);
            }
        }
        self.store(position, samples);
        if before_floor {
            self.set_floor(position);
        }
        if new_head != head {
            self.set_head(new_head);
        }
    }

    fn set_floor(&mut self, floor: u32) {
        self.floor = floor;
        self.shared.floor.store(floor, ORDER);
    }

    fn set_head(&mut self, head: u32) {
        self.head = Some(head);
        self.shared.head.store(head as u64, ORDER);
    }

    fn store(&self, position: u32, samples: &[f32]) {
        let shared = &*self.shared;
        for (index, frame) in samples.chunks_exact(shared.channels).enumerate() {
            let frame_slot = position.wrapping_add(index as u32) as usize & shared.mask;
            shared.written[frame_slot].store(true, ORDER);
            let slot = frame_slot * shared.channels;
            for (cell, sample) in shared.samples[slot..slot + shared.channels]
                .iter()
                .zip(frame)
            {
                cell.store(sample.to_bits(), ORDER);
            }
        }
    }

    fn clear(&self, from: u32, frames: usize) {
        let shared = &*self.shared;
        for index in 0..frames {
            let frame_slot = from.wrapping_add(index as u32) as usize & shared.mask;
            shared.written[frame_slot].store(false, ORDER);
            let slot = frame_slot * shared.channels;
            for cell in &shared.samples[slot..slot + shared.channels] {
                cell.store(0, ORDER);
            }
        }
    }
}

/// A reading side of a ring. Reading never waits for the writer.
pub struct RingReader {
    shared: Arc<Shared>,
    underrun_frames: u64,
}

impl Clone for RingReader {
    /// The new reader counts its own underruns, from zero.
    fn clone(&self) -> Self {
        RingReader {
            shared: self.shared.clone(),
            underrun_frames: 0,
        }
    }
}

impl RingReader {
    /// The channels of each frame held.
    pub(crate) fn channels(&self) -> usize {
        self.shared.channels
    }

    /// One past the newest frame written.
    pub fn head(&self) -> Option<u32> {
        let head = self.shared.head.load(ORDER);
        (head != NO_HEAD).then_some(head as u32)
    }

    /// Frames this reader asked for that had not been written yet.
    pub fn underrun_frames(&self) -> u64 {
        self.underrun_frames
    }

    /// Copies the frames starting at `position` into `out` (interleaved,
    /// `out.len()` a multiple of the channel count). Frames that have not
    /// been written, or that the ring no longer holds, come out as silence.
    pub fn read(&mut self, position: u32, out: &mut [f32]) {
        let shared = &*self.shared;
        let channels = shared.channels;
        let frames = out.len() / channels;
        let Some(head) = self.head() else {
            out.fill(0.0);
            self.underrun_frames += frames as u64;
            return;
        };
        for (index, frame) in out.chunks_exact_mut(channels).enumerate() {
            let at = position.wrapping_add(index as u32);
            let age = head.wrapping_sub(at) as i32;
            if age > 0 && age as usize <= shared.capacity() {
                let slot = (at as usize & shared.mask) * channels;
                for (sample, cell) in frame.iter_mut().zip(&shared.samples[slot..slot + channels]) {
                    *sample = f32::from_bits(cell.load(ORDER));
                }
            } else {
                frame.fill(0.0);
                if age <= 0 {
                    self.underrun_frames += 1;
                }
            }
        }
        // The writer may have reused slots while they were being copied.
        // It raises the floor first, so looking at the floor afterwards
        // finds every frame that could have been affected.
        let floor = shared.floor.load(ORDER);
        let stale = floor.wrapping_sub(position) as i32;
        if stale > 0 {
            let stale = (stale as usize).min(frames);
            out[..stale * channels].fill(0.0);
        }
    }
}

impl RingReader {
    /// Marks, for the frames starting at `position`, audio that was lost:
    /// frames the ring holds, behind the newest, that were never written.
    /// Frames that have not come yet are not lost, nor are frames from
    /// before the ring's oldest. Counts no underruns.
    pub fn lost_frames(&self, position: u32, lost: &mut [bool]) {
        let shared = &*self.shared;
        let Some(head) = self.head() else {
            lost.fill(false);
            return;
        };
        for (index, lost) in lost.iter_mut().enumerate() {
            let at = position.wrapping_add(index as u32);
            let age = head.wrapping_sub(at) as i32;
            *lost = age > 0
                && age as usize <= shared.capacity()
                && !shared.written[at as usize & shared.mask].load(ORDER);
        }
        // As in `read`: anything now below the floor is not held.
        let floor = shared.floor.load(ORDER);
        let stale = floor.wrapping_sub(position) as i32;
        if stale > 0 {
            let stale = (stale as usize).min(lost.len());
            lost[..stale].fill(false);
        }
    }
}

impl FrameSource for RingReader {
    fn read_frames(&mut self, position: u32, out: &mut [f32]) {
        self.read(position, out);
    }

    fn lost_frames(&mut self, position: u32, lost: &mut [bool]) {
        RingReader::lost_frames(self, position, lost);
    }
}

/// A few words published by one thread and read, always as a set, by
/// others.
///
/// Writes must not overlap: have one writer, or make writers take turns.
pub struct Snapshot<const N: usize> {
    /// Odd while a write is under way.
    sequence: AtomicU64,
    words: [AtomicU64; N],
}

impl<const N: usize> Snapshot<N> {
    pub fn new(words: [u64; N]) -> Self {
        Snapshot {
            sequence: AtomicU64::new(0),
            words: words.map(AtomicU64::new),
        }
    }

    pub fn write(&self, words: [u64; N]) {
        self.sequence.fetch_add(1, ORDER);
        for (cell, word) in self.words.iter().zip(words) {
            cell.store(word, ORDER);
        }
        self.sequence.fetch_add(1, ORDER);
    }

    /// The words as last written, or `None` if a write was under way.
    /// Never waits, so it is safe on a real-time thread.
    pub fn try_read(&self) -> Option<[u64; N]> {
        let before = self.sequence.load(ORDER);
        if before % 2 == 1 {
            return None;
        }
        let words = std::array::from_fn(|index| self.words[index].load(ORDER));
        (self.sequence.load(ORDER) == before).then_some(words)
    }

    /// The words as last written, waiting out any write under way.
    pub fn read(&self) -> [u64; N] {
        loop {
            if let Some(words) = self.try_read() {
                return words;
            }
            std::thread::yield_now();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicBool;

    /// Every frame carries a value that names its position, never zero.
    fn value(position: u32) -> f32 {
        (position % 1_000_003 + 1) as f32
    }

    fn block(position: u32, frames: usize) -> Vec<f32> {
        (0..frames as u32)
            .flat_map(|i| {
                let v = value(position.wrapping_add(i));
                [v, -v]
            })
            .collect()
    }

    fn read(reader: &mut RingReader, position: u32, frames: usize) -> Vec<f32> {
        let mut out = vec![9.0; frames * 2];
        reader.read(position, &mut out);
        out.iter().step_by(2).copied().collect()
    }

    #[test]
    fn holds_what_was_written_and_silence_elsewhere() {
        let (mut writer, mut reader) = ring(2, 64);
        assert_eq!(reader.head(), None);
        assert_eq!(read(&mut reader, 100, 4), [0.0; 4]);
        assert_eq!(reader.underrun_frames(), 4);

        let start = u32::MAX - 5; // across the wrap
        writer.put(start, &block(start, 10));
        assert_eq!(reader.head(), Some(4));
        let got = read(&mut reader, start.wrapping_sub(2), 14);
        assert_eq!(&got[..2], [0.0, 0.0], "before the first frame");
        for i in 0..10u32 {
            assert_eq!(got[2 + i as usize], value(start.wrapping_add(i)));
        }
        assert_eq!(&got[12..], [0.0, 0.0], "not written yet");
        assert_eq!(reader.underrun_frames(), 6);
    }

    #[test]
    fn a_gap_is_silent_until_it_is_filled() {
        let (mut writer, mut reader) = ring(2, 64);
        writer.put(0, &block(0, 8));
        writer.put(16, &block(16, 8));
        let got = read(&mut reader, 0, 24);
        assert!(got[8..16].iter().all(|&s| s == 0.0));
        writer.put(8, &block(8, 8));
        let got = read(&mut reader, 0, 24);
        assert!((0..24).all(|i| got[i] == value(i as u32)));
        assert_eq!(writer.head(), Some(24));
    }

    #[test]
    fn a_frame_older_than_the_first_can_still_arrive() {
        let (mut writer, mut reader) = ring(2, 64);
        writer.put(1000, &block(1000, 8));
        writer.reset();
        // The ring now holds stale audio in every slot it used.
        writer.put(40, &block(40, 8));
        writer.put(16, &block(16, 8));
        let got = read(&mut reader, 8, 40);
        for (i, sample) in got.iter().enumerate() {
            let at = 8 + i as u32;
            let held = (16..24).contains(&at) || (40..48).contains(&at);
            assert_eq!(*sample, if held { value(at) } else { 0.0 }, "frame {at}");
        }
    }

    #[test]
    fn old_frames_fall_out_as_the_ring_fills() {
        let (mut writer, mut reader) = ring(2, 64);
        for packet in 0..10 {
            writer.put(packet * 16, &block(packet * 16, 16));
        }
        let got = read(&mut reader, 80, 80);
        assert!((0..16).all(|i| got[i] == 0.0), "overwritten");
        assert!((16..80).all(|i| got[i] == value(80 + i as u32)));
        // A block larger than the ring keeps its end.
        writer.put(160, &block(160, 100));
        let got = read(&mut reader, 160, 100);
        assert!((0..36).all(|i| got[i] == 0.0));
        assert!((36..100).all(|i| got[i] == value(160 + i as u32)));
    }

    #[test]
    fn the_reader_marks_lost_frames_but_not_future_ones() {
        let (mut writer, reader) = ring(1, 64);
        // Real silence is audio like any other.
        writer.put(0, &[0.0; 8]);
        writer.put(16, &[0.5; 8]);
        let mut lost = [true; 32];
        reader.lost_frames(0, &mut lost);
        for (frame, lost) in lost.iter().enumerate() {
            assert_eq!(*lost, (8..16).contains(&frame), "frame {frame}");
        }
        assert_eq!(reader.underrun_frames(), 0);
        // A late packet fills the hole.
        writer.put(8, &[0.5; 8]);
        reader.lost_frames(0, &mut lost);
        assert_eq!(lost, [false; 32]);
        // Before the first frame ever written, nothing was lost.
        let (mut writer, reader) = ring(1, 64);
        writer.put(100, &[0.5; 8]);
        reader.lost_frames(90, &mut lost);
        assert_eq!(lost, [false; 32]);
    }

    #[test]
    fn each_reader_counts_its_own_underruns() {
        let (mut writer, mut first) = ring(2, 64);
        writer.put(0, &block(0, 8));
        let mut second = first.clone();
        read(&mut first, 4, 8);
        assert_eq!(first.underrun_frames(), 4);
        assert_eq!(second.underrun_frames(), 0);
        read(&mut second, 0, 8);
        assert_eq!(second.underrun_frames(), 0);
        assert_eq!(writer.reader().underrun_frames(), 0);
    }

    /// A reader running flat out beside the writer only ever sees a frame
    /// as it was written or as silence: never audio from another position.
    #[test]
    fn a_reader_racing_the_writer_never_sees_the_wrong_frame() {
        let (mut writer, reader) = ring(2, 256);
        let done = Arc::new(AtomicBool::new(false));
        let heard: Arc<[AtomicU64; 2]> = Arc::default();
        let readers: Vec<_> = (0..2)
            .map(|which| {
                let mut reader = reader.clone();
                let (done, heard) = (done.clone(), heard.clone());
                std::thread::spawn(move || {
                    let mut out = vec![0f32; 96 * 2];
                    let mut seed = 0x9e37_79b9u32 + which;
                    while !done.load(Ordering::Relaxed) {
                        let Some(head) = reader.head() else { continue };
                        // Anywhere from just ahead of the newest frame to
                        // well past the oldest.
                        seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                        let position = head.wrapping_sub(seed >> 16 & 0x1ff).wrapping_add(48);
                        reader.read(position, &mut out);
                        for (index, frame) in out.as_chunks::<2>().0.iter().enumerate() {
                            let at = position.wrapping_add(index as u32);
                            let expect = value(at);
                            let ok = |sample: f32, want: f32| sample == want || sample == 0.0;
                            assert!(
                                ok(frame[0], expect) && ok(frame[1], -expect),
                                "frame {at} read as {frame:?}"
                            );
                            if frame[0] != 0.0 {
                                heard[which as usize].fetch_add(1, Ordering::Relaxed);
                            }
                        }
                    }
                })
            })
            .collect();

        let mut position = u32::MAX - 100_000;
        // Long enough to wrap the positions, and until both readers have
        // had a good run beside the writer.
        let enough =
            |heard: &[AtomicU64; 2]| heard.iter().all(|h| h.load(Ordering::Relaxed) > 100_000);
        let mut packet = 0u32;
        while packet < 400_000 || !enough(&heard) {
            packet += 1;
            // Now and then a packet is lost, or arrives after the next.
            if packet.is_multiple_of(97) {
                position = position.wrapping_add(48);
                continue;
            }
            if packet.is_multiple_of(31) {
                let next = position.wrapping_add(48);
                writer.put(next, &block(next, 48));
                writer.put(position, &block(position, 48));
                position = position.wrapping_add(96);
                continue;
            }
            writer.put(position, &block(position, 48));
            position = position.wrapping_add(48);
        }
        done.store(true, Ordering::Relaxed);
        for reader in readers {
            reader.join().unwrap();
        }
    }

    #[test]
    fn a_snapshot_is_never_read_half_written() {
        let snapshot = Arc::new(Snapshot::new([0u64; 3]));
        assert_eq!(snapshot.try_read(), Some([0, 0, 0]));
        let done = Arc::new(AtomicBool::new(false));
        let reads = Arc::new(AtomicU64::new(0));
        let reader = {
            let (snapshot, done, reads) = (snapshot.clone(), done.clone(), reads.clone());
            std::thread::spawn(move || {
                while !done.load(Ordering::Relaxed) {
                    let [a, b, c] = snapshot.read();
                    assert!(b == a * 2 && c == a * 3, "{a} {b} {c}");
                    if let Some([a, b, c]) = snapshot.try_read() {
                        assert!(b == a * 2 && c == a * 3, "{a} {b} {c}");
                    }
                    reads.fetch_add(1, Ordering::Relaxed);
                }
            })
        };
        // Until the reader has had a good run beside the writer.
        let mut n = 0u64;
        while n < 500_000 || reads.load(Ordering::Relaxed) < 100_000 {
            n += 1;
            snapshot.write([n, n * 2, n * 3]);
        }
        done.store(true, Ordering::Relaxed);
        reader.join().unwrap();
        assert_eq!(snapshot.read(), [n, n * 2, n * 3]);
    }
}
