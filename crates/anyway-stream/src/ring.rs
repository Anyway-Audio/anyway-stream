// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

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

use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::sync::Arc;

use crate::delivery::FrameState;
use crate::playout::FrameSource;

// Every access is sequentially consistent. That costs little at audio
// rates, and it is what makes the reader's check sound: if a reader saw a
// slot the writer had reused, the writer raised the floor before that, so
// the reader's later look at the floor sees it raised.
const ORDER: Ordering = Ordering::SeqCst;

const NO_HEAD: u64 = u64::MAX;

/// Where the writer's frame numbers start: far enough from zero that a
/// frame up to `i32::MAX` behind the first is still a positive number.
const FIRST_FRAME: u64 = 1 << 40;

struct Shared {
    samples: Box<[AtomicU32]>,
    /// For each frame slot, the number of the frame whose audio is there
    /// (counted without wrapping, see [`RingWriter::put`]), plus one; 0
    /// for none. A slot holds audio for frame `n` only if it says `n + 1`:
    /// silence that was sent is audio, silence left where a packet never
    /// came is not, and a slot last written for an older frame is not
    /// that frame's. So frames a jump skips need no clearing: their slots
    /// name other frames. Eight bytes a frame slot (a flag of one byte
    /// before): 7 bytes more per frame of capacity.
    written: Box<[AtomicU64]>,
    mask: usize,
    channels: usize,
    /// One past the newest frame held, as a frame number counted without
    /// wrapping (its low 32 bits are the stream's timestamp), or `NO_HEAD`.
    head: AtomicU64,
    /// The oldest frame held. Raised before a slot is reused.
    floor: AtomicU32,
    /// One past the furthest frame any playout has played (see
    /// [`RingReader::mark_played`]), or `NO_HEAD`.
    played: AtomicU64,
    /// Times the writer said the stream restarted, and one past the newest
    /// frame held when it last did (`NO_HEAD` for none): see
    /// [`RingWriter::note_restart`].
    restarts: Snapshot<2>,
    /// Frames the writer stored behind `played`: see
    /// [`RingWriter::note_late`].
    arrived_late: AtomicU64,
    /// Twice the times audio already held was changed (by a reset, or by
    /// a store of other audio over a frame already written), plus one
    /// while a change is under way: a sequence lock's count. See
    /// [`RingReader::generation`].
    generation: AtomicU64,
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
        written: (0..capacity).map(|_| AtomicU64::new(0)).collect(),
        mask: capacity - 1,
        channels,
        head: AtomicU64::new(NO_HEAD),
        floor: AtomicU32::new(0),
        played: AtomicU64::new(NO_HEAD),
        restarts: Snapshot::new([0, NO_HEAD]),
        arrived_late: AtomicU64::new(0),
        generation: AtomicU64::new(0),
    });
    (
        RingWriter {
            shared: shared.clone(),
            head: None,
            head_number: FIRST_FRAME,
            floor: 0,
            restarts: 0,
            #[cfg(test)]
            slot_stores: std::cell::Cell::new(0),
        },
        RingReader::new(shared),
    )
}

/// The writing side of a ring. There is only ever one.
pub struct RingWriter {
    shared: Arc<Shared>,
    head: Option<u32>,
    /// `head` counted without wrapping; with no head, at least one past
    /// every frame number written so far, so that a stream started afresh
    /// never finds its frames' numbers in the slots.
    head_number: u64,
    floor: u32,
    restarts: u64,
    /// Stores to the ring's slots (samples and their marks), for tests of
    /// the work one put can cause.
    #[cfg(test)]
    slot_stores: std::cell::Cell<u64>,
}

impl RingWriter {
    /// The ring's size in frames: a power of two, at least 64.
    pub fn capacity_frames(&self) -> usize {
        self.shared.capacity()
    }

    /// One past the newest frame written.
    pub fn head(&self) -> Option<u32> {
        self.head
    }

    /// A new reader of this ring.
    pub fn reader(&self) -> RingReader {
        RingReader::new(self.shared.clone())
    }

    /// Says that the stream restarted (its sender came back with a new
    /// identity, new sequence numbers or new timestamps), so that a
    /// playout can tell silence a restart caused from silence a loss
    /// caused. Records the newest frame held at this moment as where the
    /// old stream ended. Changes nothing that is read.
    pub fn note_restart(&mut self) {
        self.restarts += 1;
        let ended = self.head.map_or(NO_HEAD, u64::from);
        self.shared.restarts.write([self.restarts, ended]);
    }

    /// One past the furthest frame any playout reading this ring has
    /// played, as [`RingReader::mark_played`] was told; `None` before the
    /// first, and again after [`RingWriter::reset`] until a playout next
    /// says. A frame stored behind it arrived after its time to play.
    ///
    /// With two playouts on one ring, this is the one further ahead: a
    /// frame stored behind it may still be in time for the other.
    pub fn played(&self) -> Option<u32> {
        let played = self.shared.played.load(ORDER);
        (played != NO_HEAD).then_some(played as u32)
    }

    /// Forgets everything held. The next [`RingWriter::put`] starts afresh
    /// at whatever position it names.
    ///
    /// What has been played is forgotten too (see [`RingWriter::played`]):
    /// a restarted stream's frames are not measured against the old one's.
    /// A playout that says how far it has played just after may set it
    /// from the old stream again, until it reads the new one.
    pub fn reset(&mut self) {
        // Odd while it is under way, even again once done: a reader that
        // sees anything of it sees the generation odd or moved.
        self.shared.generation.fetch_add(1, ORDER);
        // Every number written is below `head_number`, which stays as the
        // least the next stream's frames are numbered from.
        self.head = None;
        self.shared.head.store(NO_HEAD, ORDER);
        self.shared.played.store(NO_HEAD, ORDER);
        self.shared.generation.fetch_add(1, ORDER);
    }

    /// Whether the ring holds every one of the `frames` frames from
    /// `position` as written: a packet that brings them again is a
    /// duplicate, however long after. Loads one flag a frame.
    pub(crate) fn holds(&self, position: u32, frames: u32) -> bool {
        let Some(head) = self.head else {
            return false;
        };
        let shared = &*self.shared;
        let end = position.wrapping_add(frames);
        let oldest = head.wrapping_sub(shared.capacity() as u32);
        if end.wrapping_sub(head) as i32 > 0
            || oldest.wrapping_sub(position) as i32 > 0
            || self.floor.wrapping_sub(position) as i32 > 0
        {
            return false;
        }
        let number = self.number(position);
        (0..frames).all(|index| {
            let at = position.wrapping_add(index) as usize & shared.mask;
            shared.written[at].load(ORDER) == number + u64::from(index) + 1
        })
    }

    /// Says that `frames` frames were stored after they had been played
    /// (as silence): one atomic add, never waits. Readers see the total
    /// in [`RingReader::arrived_late_frames`].
    pub fn note_late(&self, frames: u64) {
        self.shared.arrived_late.fetch_add(frames, ORDER);
    }

    /// The number of the frame at `position`, counted without wrapping:
    /// the nearest to the head with those low 32 bits. Needs a head.
    fn number(&self, position: u32) -> u64 {
        let head = self.head.unwrap_or(position);
        self.head_number
            .wrapping_add_signed(i64::from(position.wrapping_sub(head) as i32))
    }

    /// Stores `samples` (interleaved) with its first frame at `position`.
    ///
    /// Writing past the head moves the head and leaves silence in any
    /// frames skipped. Writing behind the head fills in frames that were
    /// missing; `position` must then be within the ring's capacity of the
    /// head, which the caller checks.
    ///
    /// The work is the samples' own, whatever `position` is: one store
    /// for each sample and one mark for each frame, `frames × (channels +
    /// 1)` stores to the ring's slots, and a few to its head and floor.
    /// Frames skipped are not visited: their slots name older frames (see
    /// [`RingReader::read`]), so a packet far ahead costs what a packet
    /// in order does. The most a received packet can bring is bounded by
    /// the receiving thread's buffer (8,953 bytes): 4,470 frames of
    /// one-channel L16, 8,940 stores, the worst case.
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
            // Numbered afresh above everything written before: the
            // least number at or above `head_number` with these low bits.
            let base = self.head_number;
            let mut number = (base & !u64::from(u32::MAX)) | u64::from(position);
            if number < base {
                number += 1 << 32;
            }
            self.head = Some(position);
            self.head_number = number;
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

        // Frames skipped ahead, or between a frame older than the floor
        // and the floor, were never written: their slots name other
        // frames, so they read as silence with nothing cleared.
        let before_floor = self.floor.wrapping_sub(position) as i32 > 0;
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
        self.head_number = self.number(head);
        self.head = Some(head);
        self.shared.head.store(self.head_number, ORDER);
    }

    fn store(&self, position: u32, samples: &[f32]) {
        let shared = &*self.shared;
        let first = self.number(position);
        let mut changed = false;
        for (index, frame) in samples.chunks_exact(shared.channels).enumerate() {
            let frame_slot = position.wrapping_add(index as u32) as usize & shared.mask;
            // A reader looks at the mark before the samples: marked last,
            // a frame is never taken as written before its samples are.
            // (A slot about to hold another frame is below the floor
            // first: see `put`.)
            let slot = frame_slot * shared.channels;
            let number = first + index as u64 + 1;
            // A frame already held, brought again with other audio (an old
            // stream's packet over a new one's): the generation goes odd
            // before any of it is stored, and even again after the put's
            // last store. The same audio again (a duplicate, a second leg)
            // changes nothing read, and moves nothing.
            if !changed && shared.written[frame_slot].load(ORDER) == number {
                changed = shared.samples[slot..slot + shared.channels]
                    .iter()
                    .zip(frame)
                    .any(|(cell, sample)| cell.load(ORDER) != sample.to_bits());
                if changed {
                    shared.generation.fetch_add(1, ORDER);
                }
            }
            for (cell, sample) in shared.samples[slot..slot + shared.channels]
                .iter()
                .zip(frame)
            {
                cell.store(sample.to_bits(), ORDER);
            }
            shared.written[frame_slot].store(number, ORDER);
            #[cfg(test)]
            self.slot_stores
                .set(self.slot_stores.get() + 1 + shared.channels as u64);
        }
        if changed {
            shared.generation.fetch_add(1, ORDER);
        }
    }
}

/// A reading side of a ring. Reading never waits for the writer.
pub struct RingReader {
    shared: Arc<Shared>,
    underrun_frames: u64,
    /// The writer's restarts as last read.
    restarts: (u64, Option<u32>),
}

impl Clone for RingReader {
    /// The new reader counts its own underruns, from zero.
    fn clone(&self) -> Self {
        RingReader::new(self.shared.clone())
    }
}

impl RingReader {
    fn new(shared: Arc<Shared>) -> Self {
        RingReader {
            shared,
            underrun_frames: 0,
            restarts: (0, None),
        }
    }

    /// The channels of each frame held.
    pub(crate) fn channels(&self) -> usize {
        self.shared.channels
    }

    /// One past the newest frame written.
    pub fn head(&self) -> Option<u32> {
        self.head_number().map(|head| head as u32)
    }

    /// [`RingReader::head`] counted without wrapping, as the slots' marks
    /// count frames.
    fn head_number(&self) -> Option<u64> {
        let head = self.shared.head.load(ORDER);
        (head != NO_HEAD).then_some(head)
    }

    /// Frames this reader asked for that had not been written yet.
    pub fn underrun_frames(&self) -> u64 {
        self.underrun_frames
    }

    /// Copies the frames starting at `position` into `out` (interleaved,
    /// `out.len()` a multiple of the channel count). Frames that have not
    /// been written, or that the ring no longer holds, come out as silence.
    pub fn read(&mut self, position: u32, out: &mut [f32]) {
        let frames = out.len() / self.shared.channels;
        self.read_into(position, frames, out, None);
    }

    /// [`RingReader::read`], also saying in `marks` what each frame was
    /// (one entry for each frame of `out`): audio, not received yet, lost
    /// (behind the newest frame and never written), or not held (older
    /// than the ring holds, or from before the first frame written). The
    /// audio and the underrun count are exactly as `read` gives them. A
    /// frame being written at the very moment it is read may be marked as
    /// it was just before or just after.
    pub fn read_marked(&mut self, position: u32, out: &mut [f32], marks: &mut [FrameState]) {
        let frames = out.len() / self.shared.channels;
        self.read_into(position, frames, out, Some(marks));
    }

    /// [`RingReader::read_marked`] without the audio: only what each frame
    /// is, one entry of `marks` each. Counts underruns as a read does.
    pub fn marks(&mut self, position: u32, marks: &mut [FrameState]) {
        let frames = marks.len();
        self.read_into(position, frames, &mut [], Some(marks));
    }

    /// How many hold the ring, the writer's side and this one with them.
    #[cfg(test)]
    pub(crate) fn readers(&self) -> usize {
        Arc::strong_count(&self.shared)
    }

    /// Whether `other` reads the same ring.
    pub(crate) fn same_ring(&self, other: &RingReader) -> bool {
        Arc::ptr_eq(&self.shared, &other.shared)
    }

    /// [`RingReader::read_marked`] of one channel only: a sample and a mark
    /// for each frame. Silence throughout for a channel the ring does not
    /// have. Counts no underruns.
    pub(crate) fn read_channel(
        &mut self,
        position: u32,
        channel: usize,
        out: &mut [f32],
        marks: &mut [FrameState],
    ) {
        let shared = &*self.shared;
        let head = self.head_number().filter(|_| channel < shared.channels);
        for (index, (sample, mark)) in out.iter_mut().zip(marks.iter_mut()).enumerate() {
            *sample = 0.0;
            let Some(head) = head else {
                *mark = FrameState::NotYet;
                continue;
            };
            let at = position.wrapping_add(index as u32);
            let age = (head as u32).wrapping_sub(at) as i32;
            *mark = if age <= 0 {
                FrameState::NotYet
            } else if age as usize > shared.capacity() {
                FrameState::NotHeld
            } else {
                let slot = at as usize & shared.mask;
                // The mark first, as in `read_into`.
                if shared.written[slot].load(ORDER) == head - age as u64 + 1 {
                    *sample = f32::from_bits(
                        shared.samples[slot * shared.channels + channel].load(ORDER),
                    );
                    FrameState::Audio
                } else {
                    FrameState::Lost
                }
            };
        }
        // Reused by the writer while they were read, as in `read_into`.
        let stale = shared.floor.load(ORDER).wrapping_sub(position) as i32;
        if head.is_some() && stale > 0 {
            let stale = (stale as usize).min(out.len()).min(marks.len());
            out[..stale].fill(0.0);
            marks[..stale].fill(FrameState::NotHeld);
        }
    }

    /// Reads `frames` frames into `out`, or none if `out` is empty.
    fn read_into(
        &mut self,
        position: u32,
        frames: usize,
        out: &mut [f32],
        mut marks: Option<&mut [FrameState]>,
    ) {
        let shared = &*self.shared;
        let channels = shared.channels;
        let mut mark = |index: usize, state: FrameState| {
            if let Some(slot) = marks.as_deref_mut().and_then(|m| m.get_mut(index)) {
                *slot = state;
            }
        };
        let Some(head_number) = self.head_number() else {
            out.fill(0.0);
            self.underrun_frames += frames as u64;
            for index in 0..frames {
                mark(index, FrameState::NotYet);
            }
            return;
        };
        let head = head_number as u32;
        let audio = !out.is_empty();
        for index in 0..frames {
            let frame = match audio {
                true => &mut out[index * channels..(index + 1) * channels],
                false => &mut [][..],
            };
            let at = position.wrapping_add(index as u32);
            let age = head.wrapping_sub(at) as i32;
            if age > 0 && age as usize <= shared.capacity() {
                let frame_slot = at as usize & shared.mask;
                let slot = frame_slot * channels;
                // The mark first: a slot that names another frame (one a
                // jump skipped, or older) is silence, whatever it holds.
                let written =
                    shared.written[frame_slot].load(ORDER) == head_number - age as u64 + 1;
                if written && audio {
                    for (sample, cell) in
                        frame.iter_mut().zip(&shared.samples[slot..slot + channels])
                    {
                        *sample = f32::from_bits(cell.load(ORDER));
                    }
                } else {
                    frame.fill(0.0);
                }
                mark(
                    index,
                    if written {
                        FrameState::Audio
                    } else {
                        FrameState::Lost
                    },
                );
            } else {
                frame.fill(0.0);
                if age <= 0 {
                    self.underrun_frames += 1;
                    mark(index, FrameState::NotYet);
                } else {
                    mark(index, FrameState::NotHeld);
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
            if audio {
                out[..stale * channels].fill(0.0);
            }
            for index in 0..stale {
                mark(index, FrameState::NotHeld);
            }
        }
    }

    /// Of the `frames` frames from `position`, how many the ring holds
    /// now as (received, never received): for telling, once a run of
    /// silence has been played, the audio that came after its time from
    /// the audio that never came. Frames ahead of the newest, or older than
    /// the ring holds, are in neither count.
    ///
    /// One atomic load for each frame of the range, after it is clipped
    /// to what the ring holds: at most the ring's capacity, which in a
    /// [`crate::receive_session::ReceiveSession`] is 65,536 frames at 48
    /// kHz (131,072 at 96 kHz). A playout calls it once for each run of
    /// silence, as the run ends, over that run's own stream frames.
    /// Measured over 65,536 frames in a release build on an AMD Ryzen AI 5
    /// 340: 18 µs at best, 42 µs at worst of 200; 2.4 µs over 8,192.
    pub fn arrivals(&self, position: u32, frames: u32) -> (u32, u32) {
        let shared = &*self.shared;
        let Some(head_number) = self.head_number() else {
            return (0, 0);
        };
        let head = head_number as u32;
        let mut start = position;
        let mut end = position.wrapping_add(frames);
        if end.wrapping_sub(head) as i32 > 0 {
            end = head;
        }
        let oldest = head.wrapping_sub(shared.capacity() as u32);
        let floor = shared.floor.load(ORDER);
        for limit in [oldest, floor] {
            if limit.wrapping_sub(start) as i32 > 0 {
                start = limit;
            }
        }
        let span = end.wrapping_sub(start).min(i32::MAX as u32) as i32;
        let span = span.max(0) as u32;
        let mut written = 0;
        let first = head_number - u64::from(head.wrapping_sub(start));
        for index in 0..span {
            let at = start.wrapping_add(index);
            if shared.written[at as usize & shared.mask].load(ORDER) == first + u64::from(index) + 1
            {
                written += 1;
            }
        }
        (written, span - written)
    }

    /// Tells the writer that every frame before `end` has been played, so
    /// that a packet stored behind it is known to have come late. Said
    /// before the frames are read (as [`crate::playout::Playout`] does),
    /// a packet stored while they are being played is counted late too. Several
    /// playouts may read one ring: the furthest any has played is kept.
    /// Never waits; it may retry while another playout is saying the same.
    pub fn mark_played(&self, end: u32) {
        let played = &self.shared.played;
        let mut current = played.load(ORDER);
        loop {
            if current != NO_HEAD && end.wrapping_sub(current as u32) as i32 <= 0 {
                return;
            }
            match played.compare_exchange_weak(current, end as u64, ORDER, ORDER) {
                Ok(_) => return,
                Err(now) => current = now,
            }
        }
    }

    /// Frames stored after they had been played, as the writer said
    /// ([`RingWriter::note_late`]), since the ring was made. One load.
    pub fn arrived_late_frames(&self) -> u64 {
        self.shared.arrived_late.load(ORDER)
    }

    /// A sequence lock's count over changes to audio the ring held: odd
    /// while one is under way, and moved by two for each (a
    /// [`RingWriter::reset`], or a [`RingWriter::put`] of other audio over
    /// a frame it held; a duplicate of the same audio is no change). A
    /// reader that finds it even before a read and the same after read
    /// nothing changed. One load.
    pub fn generation(&self) -> u64 {
        self.shared.generation.load(ORDER)
    }

    /// How many times the writer has said the stream restarted (see
    /// [`RingWriter::note_restart`]), and where the old stream ended when it
    /// last did. Never waits: while the writer is saying it, the last
    /// answer is given again.
    pub fn restarts(&mut self) -> (u64, Option<u32>) {
        if let Some([count, ended]) = self.shared.restarts.try_read() {
            self.restarts = (count, (ended != NO_HEAD).then_some(ended as u32));
        }
        self.restarts
    }

    /// [`RingReader::restarts`] as the writer last said it, waiting out a
    /// write under way (it yields until the writer is done) instead of
    /// giving the last answer again: for a caller that must not take a
    /// stale count, off a real-time thread.
    pub fn restarts_settled(&mut self) -> (u64, Option<u32>) {
        let [count, ended] = self.shared.restarts.read();
        self.restarts = (count, (ended != NO_HEAD).then_some(ended as u32));
        self.restarts
    }
}

impl RingReader {
    /// Marks, for the frames starting at `position`, audio that was lost:
    /// frames the ring holds, behind the newest, that were never written.
    /// Frames that have not come yet are not lost, nor are frames from
    /// before the ring's oldest. Counts no underruns.
    pub fn lost_frames(&self, position: u32, lost: &mut [bool]) {
        let shared = &*self.shared;
        let Some(head_number) = self.head_number() else {
            lost.fill(false);
            return;
        };
        let head = head_number as u32;
        for (index, lost) in lost.iter_mut().enumerate() {
            let at = position.wrapping_add(index as u32);
            let age = head.wrapping_sub(at) as i32;
            *lost = age > 0
                && age as usize <= shared.capacity()
                && shared.written[at as usize & shared.mask].load(ORDER)
                    != head_number - age as u64 + 1;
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

    fn read_frames_marked(&mut self, position: u32, out: &mut [f32], marks: &mut [FrameState]) {
        self.read_marked(position, out, marks);
    }

    fn played_to(&mut self, end: u32) {
        self.mark_played(end);
    }

    fn arrivals(&mut self, position: u32, frames: u32) -> Option<(u32, u32)> {
        Some(RingReader::arrivals(self, position, frames))
    }

    fn restarts(&mut self) -> (u64, Option<u32>) {
        RingReader::restarts(self)
    }

    fn arrived_late_frames(&mut self) -> u64 {
        RingReader::arrived_late_frames(self)
    }

    fn read_marks(&mut self, position: u32, marks: &mut [FrameState]) {
        self.marks(position, marks);
    }

    fn generation(&mut self) -> Option<u64> {
        Some(RingReader::generation(self))
    }

    fn newest(&mut self) -> Option<u32> {
        self.head()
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
    /// A snapshot holding `words`.
    pub fn new(words: [u64; N]) -> Self {
        Snapshot {
            sequence: AtomicU64::new(0),
            words: words.map(AtomicU64::new),
        }
    }

    /// Replaces the words. Takes no lock and never waits, but there must be one
    /// writer at a time.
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

    /// The words as last written, waiting out any write under way: it
    /// loops, yielding, until the writer is done. On a real-time thread
    /// of higher priority than the writer's that can take as long as the
    /// writer is kept from running; use [`Snapshot::try_read`] there.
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
    fn a_settled_restart_count_is_the_writers_even_on_a_fresh_reader() {
        let (mut writer, reader) = ring(1, 64);
        writer.put(0, &[0.5; 8]);
        writer.note_restart();
        writer.note_restart();
        let mut copy = reader.clone();
        assert_eq!(copy.restarts_settled(), (2, Some(8)));
        assert_eq!(copy.restarts(), (2, Some(8)));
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

    /// The work one put does is bounded by the frames it brings, whatever
    /// its timestamp: `frames × (channels + 1)` stores to the ring's slots
    /// (a mark and the samples of each frame), never a pass over the frames
    /// it skips. A jump ahead leaves nothing of the old audio readable.
    #[test]
    fn a_put_far_ahead_costs_no_more_than_its_own_frames() {
        let channels = 64;
        let (mut writer, mut reader) = ring(channels, 32_768);
        let capacity = writer.capacity_frames() as u32;
        let packet = |position: u32, frames: usize| -> Vec<f32> {
            (0..frames as u32)
                .flat_map(|i| std::iter::repeat_n(value(position.wrapping_add(i)), channels))
                .collect()
        };
        let mut position = 0u32;
        for _ in 0..(capacity / 48 + 2) {
            writer.put(position, &packet(position, 48));
            position = position.wrapping_add(48);
        }
        let bound = |frames: u64| frames * (channels as u64 + 1);
        // Jumps of one frame, each about the ring's length ahead, and ones
        // that skip less than it holds.
        for jump in [
            capacity + 1,
            capacity * 3,
            capacity - 7,
            2 * capacity + 5,
            100,
        ] {
            writer.slot_stores.set(0);
            position = position.wrapping_add(jump);
            writer.put(position, &packet(position, 1));
            assert!(
                writer.slot_stores.get() <= bound(1),
                "a jump of {jump} frames: {} stores, bound {}",
                writer.slot_stores.get(),
                bound(1)
            );
            // What lies between the old audio and the new is silent, and
            // marked lost; the new frame is there.
            let span = jump.min(capacity) as usize;
            let mut out = vec![9.0; span * channels];
            let mut marks = vec![FrameState::Audio; span];
            let from = position.wrapping_add(1).wrapping_sub(span as u32);
            reader.read_marked(from, &mut out, &mut marks);
            let (gap, last) = out.split_at(out.len() - channels);
            assert!(gap.iter().all(|s| *s == 0.0), "jump {jump}: stale audio");
            assert!(
                marks[..span - 1]
                    .iter()
                    .all(|m| matches!(m, FrameState::Lost | FrameState::NotHeld)),
                "jump {jump}"
            );
            assert!(last.iter().all(|s| *s == value(position)), "jump {jump}");
            position = position.wrapping_add(1);
        }
        // A normal packet: the same bound for its 48 frames.
        writer.slot_stores.set(0);
        writer.put(position, &packet(position, 48));
        assert_eq!(writer.slot_stores.get(), bound(48));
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
    fn a_marked_read_says_what_each_frame_was_and_reads_the_same() {
        use FrameState::*;
        let (mut writer, mut reader) = ring(2, 64);
        let mut marks = [Audio; 4];
        let mut out = [9.0f32; 8];
        reader.read_marked(0, &mut out, &mut marks);
        assert_eq!(marks, [NotYet; 4], "nothing written yet");
        writer.put(100, &block(100, 8));
        writer.put(116, &block(116, 8));
        let mut marks = [Audio; 32];
        let mut marked = vec![9.0f32; 64];
        reader.read_marked(96, &mut marked, &mut marks);
        for (index, mark) in marks.iter().enumerate() {
            let at = 96 + index as u32;
            let want = match at {
                ..100 => NotHeld,
                108..116 => Lost,
                124.. => NotYet,
                _ => Audio,
            };
            assert_eq!(*mark, want, "frame {at}");
        }
        // 4 frames before anything was written, 4 not come yet.
        assert_eq!(reader.underrun_frames(), 8);
        let mut plain = vec![9.0f32; 64];
        reader.read(96, &mut plain);
        assert_eq!(marked, plain);
        assert_eq!(reader.underrun_frames(), 12);
        // Marks alone: the same, and the same underruns.
        let mut alone = [Audio; 32];
        reader.marks(96, &mut alone);
        assert_eq!(alone, marks);
        assert_eq!(reader.underrun_frames(), 16);
        // Beyond what the ring holds.
        writer.put(300, &block(300, 8));
        let mut marks = [Audio; 8];
        reader.read_marked(200, &mut [0.0; 16], &mut marks);
        assert_eq!(marks, [NotHeld; 8]);
    }

    #[test]
    fn the_generation_moves_when_audio_held_changes_and_only_then() {
        let (mut writer, reader) = ring(2, 64);
        assert_eq!(reader.generation(), 0);
        writer.put(100, &block(100, 8));
        writer.put(116, &block(116, 8));
        assert_eq!(reader.generation(), 0, "new frames, and a gap");
        writer.put(108, &block(108, 8));
        assert_eq!(reader.generation(), 0, "the gap filled");
        writer.put(100, &block(100, 8));
        assert_eq!(reader.generation(), 0, "the same audio again");
        let mut other = block(104, 8);
        other[5] += 0.25;
        writer.put(104, &other);
        assert_eq!(reader.generation(), 2, "a held frame given other audio");
        let mut out = [0.0f32; 16];
        reader.clone().read(104, &mut out);
        assert_eq!(out, other[..16]);
        writer.reset();
        assert_eq!(reader.generation(), 4, "forgotten");
        writer.put(104, &block(104, 8));
        assert_eq!(reader.generation(), 4, "a new stream's first frames");
    }

    #[test]
    fn arrivals_count_what_came_and_what_never_did_of_what_is_held() {
        let (mut writer, reader) = ring(1, 64);
        assert_eq!(reader.arrivals(0, 10), (0, 0));
        writer.put(100, &[0.5; 8]);
        writer.put(116, &[0.5; 8]);
        // 100..108 written, 108..116 never, 116..124 written; nothing
        // before 100 or from 124 on is counted.
        assert_eq!(reader.arrivals(90, 50), (16, 8));
        assert_eq!(reader.arrivals(108, 8), (0, 8));
        writer.put(108, &[0.5; 8]);
        assert_eq!(reader.arrivals(108, 8), (8, 0));
        // Only what the ring still holds: 64 frames behind the newest.
        writer.put(1000, &[0.5; 8]);
        assert_eq!(reader.arrivals(900, 108), (8, 56));
    }

    #[test]
    fn the_writer_sees_how_far_playout_has_got_and_readers_its_restarts() {
        let (mut writer, mut reader) = ring(1, 64);
        let other = reader.clone();
        assert_eq!(writer.played(), None);
        reader.mark_played(u32::MAX - 2);
        assert_eq!(writer.played(), Some(u32::MAX - 2));
        // Across the wrap; the furthest of several readers is kept.
        other.mark_played(10);
        reader.mark_played(5);
        assert_eq!(writer.played(), Some(10));
        assert_eq!(reader.restarts(), (0, None));
        writer.note_restart();
        assert_eq!(other.clone().restarts(), (1, None));
        writer.put(40, &[0.5; 8]);
        writer.note_restart();
        assert_eq!(reader.restarts(), (2, Some(48)));
        // A reset forgets what was played; what came late is kept.
        writer.note_late(30);
        writer.note_late(12);
        writer.reset();
        assert_eq!(writer.played(), None);
        assert_eq!(other.arrived_late_frames(), 42);
        reader.mark_played(7);
        assert_eq!(writer.played(), Some(7));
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
