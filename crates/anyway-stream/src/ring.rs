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
//!
//! # Only the channels that are used
//!
//! A ring may hold some of its stream's channels only ([`ring_of`]), and be
//! told which while it is written and read ([`RingChannels`]): a stream of
//! 64 channels of which one is played then takes the memory of one. Each
//! channel held has a buffer (a *lane*) of its own. The table of lanes has
//! a place for every channel from the start; the memory of a lane is made,
//! and every page of it touched, by the thread that asks for the channel,
//! and published in one store. The writer and the readers never allocate,
//! free or wait: a channel with no lane is not stored, and reads as
//! silence.
//!
//! The lane of a channel that is let go of goes to the next one, if one is
//! asked for in the same call; else its memory is freed there and then, by
//! the thread that asks. Each lane's memory is behind a lock that no thread
//! ever waits for. The writer and the readers *try* to share it, for the
//! length of one copy, and the thread that asks tries to have it alone, and
//! only for a lane that is nobody's: so a try of the writer's or a reader's
//! fails only for a channel already let go of, which is silence. Where one
//! of them is still at a lane, its memory is freed at the next call.
//!
//! **What a lane held must never be heard as the next channel's.**
//! Three things see to it, and memory made anew is all zeros:
//!
//! * a lane names its owner: the channel, and a count of its owners. It
//!   is taken from the old owner before anything else is done;
//! * its audio is valid from a frame the *writer* names, once it has seen
//!   the new owner: past every frame it ever stored. It names it by an
//!   exchange that fails if the owner has changed again meanwhile;
//! * a reader looks at the owner before it copies and after, and gives
//!   silence if it is not the same.
//!
//! A channel is held while the program uses it, and while a
//! [`Tap`](crate::relay::Tap) of it lives: the tap itself says so, with a
//! claim of its own, so whoever says which channels are used need not know
//! of taps.
//!
//! Each channel read is a pass of its own over the frames, so reading every
//! channel of a wide stream costs about twice what one buffer for them all
//! did: at best 1.3 µs for 48 frames of 64 channels (0.7 before) on an AMD
//! Ryzen AI 5 340, and 2.1 µs (0.9 before) on an Intel Xeon W-1290P, read
//! 20 ms behind the writer as a playout does, on busy machines. One channel
//! of 64 is one pass. (Those figures are from before a lane's memory could
//! be given back; sharing it adds about 7 ns for each lane and copy: 1.6 µs
//! instead of 1.1 for the 64, on the AMD, by `tests/ring_cost.rs`.)
//!
//! What the lanes take is counted for the whole program, and may be
//! bounded: see [`set_buffer_limit`].

use std::io;
use std::sync::atomic::{AtomicBool, AtomicU16, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, RwLock, RwLockReadGuard, TryLockError};
use std::time::{Duration, Instant};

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

/// A set of channels, of the at most 256 a stream may have.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ChannelSet([u64; 4]);

impl ChannelSet {
    /// Every channel a stream has.
    pub const ALL: ChannelSet = ChannelSet([u64::MAX; 4]);
    /// None.
    pub const NONE: ChannelSet = ChannelSet([0; 4]);

    /// The channels of `list`, from 0; one past 255 is left out.
    pub fn of(list: impl IntoIterator<Item = u16>) -> ChannelSet {
        let mut set = ChannelSet::NONE;
        for channel in list {
            if let Some(word) = set.0.get_mut(usize::from(channel) / 64) {
                *word |= 1 << (channel % 64);
            }
        }
        set
    }

    /// Whether `channel` (from 0) is in it.
    pub fn has(&self, channel: u16) -> bool {
        let word = self.0.get(usize::from(channel) / 64);
        word.is_some_and(|word| word >> (channel % 64) & 1 == 1)
    }
}

impl Default for ChannelSet {
    /// [`ChannelSet::ALL`].
    fn default() -> Self {
        ChannelSet::ALL
    }
}

/// The bytes all rings of the program hold, and the most they may.
static HELD_BYTES: AtomicUsize = AtomicUsize::new(0);
static MOST_BYTES: AtomicUsize = AtomicUsize::new(usize::MAX);

/// Bounds what the receive buffers of the whole program may take together,
/// in bytes; not bounded unless this is called. What is held already stays.
/// Past it, a stream ([`ring_of`]) or a channel ([`RingChannels::set`]) is
/// refused, and nothing changes.
pub fn set_buffer_limit(bytes: usize) {
    MOST_BYTES.store(bytes, ORDER);
}

/// What the receive buffers of the whole program take now, in bytes.
pub fn buffer_bytes() -> usize {
    HELD_BYTES.load(ORDER)
}

/// Bytes counted in [`HELD_BYTES`], given back when dropped.
struct Counted(usize);

impl Counted {
    /// Counts `bytes`, or says why there is no room for them.
    fn take(bytes: usize) -> io::Result<Counted> {
        let most = MOST_BYTES.load(ORDER);
        let mut held = HELD_BYTES.load(ORDER);
        loop {
            let total = held.checked_add(bytes).filter(|total| *total <= most);
            let Some(total) = total else {
                return Err(io::Error::new(
                    io::ErrorKind::OutOfMemory,
                    format!(
                        "no room for {bytes} bytes of receive buffer: {held} of at most {most} \
                         bytes are taken"
                    ),
                ));
            };
            match HELD_BYTES.compare_exchange_weak(held, total, ORDER, ORDER) {
                Ok(_) => return Ok(Counted(bytes)),
                Err(now) => held = now,
            }
        }
    }
}

impl Drop for Counted {
    fn drop(&mut self) {
        HELD_BYTES.fetch_sub(self.0, ORDER);
    }
}

/// `len` words of 0, every page of them touched; an error if there is no
/// memory for them.
fn words(len: usize) -> io::Result<Box<[AtomicU32]>> {
    let mut words = Vec::new();
    words
        .try_reserve_exact(len)
        .map_err(|error| io::Error::new(io::ErrorKind::OutOfMemory, error.to_string()))?;
    words.extend((0..len).map(|_| AtomicU32::new(0)));
    Ok(words.into_boxed_slice())
}

/// No lane, in [`Shared::lane_of`].
const NO_LANE: u16 = u16::MAX;

/// In [`Lane::from`]: no frame yet, for the owner in the low bits.
const NOT_YET: u64 = 1 << 63;

/// One channel's buffer.
struct Lane {
    /// Its memory while it has any. Never waited for: see the module's notes.
    memory: RwLock<Option<Memory>>,
    /// Whose it is: the count of its owners in the high 32 bits, one more
    /// than the channel in the low; 0 for nobody's.
    owner: AtomicU64,
    /// The first frame number whose audio is its owner's, or `NOT_YET`
    /// with the owner's count in the low bits.
    from: AtomicU64,
}

impl Lane {
    fn empty() -> Lane {
        Lane {
            memory: RwLock::new(None),
            owner: AtomicU64::new(0),
            from: AtomicU64::new(NOT_YET),
        }
    }
}

/// A lane's memory: a word for each frame slot.
struct Memory {
    words: Box<[AtomicU32]>,
    _counted: Counted,
}

impl Memory {
    fn make(frames: usize) -> io::Result<Memory> {
        let counted = Counted::take(frames * size_of::<AtomicU32>())?;
        Ok(Memory {
            words: words(frames)?,
            _counted: counted,
        })
    }
}

/// A lane's words, which are not freed while this lives.
struct Words<'a>(RwLockReadGuard<'a, Option<Memory>>);

impl std::ops::Deref for Words<'_> {
    type Target = [AtomicU32];

    fn deref(&self) -> &[AtomicU32] {
        self.0.as_ref().map_or(&[], |memory| &memory.words)
    }
}

/// For how long, and how far apart, the memory of a lane is tried for before
/// it is left for the next call. A copy takes microseconds. By the time and
/// not by the number of tries: a sleep of 100 µs may take 15 ms on Windows.
const TRY_FOR: Duration = Duration::from_millis(5);
const TRY_AGAIN: Duration = Duration::from_micros(100);

impl Lane {
    /// Its words, if it has any now. Never waits, allocates or frees.
    fn words(&self) -> Option<Words<'_>> {
        let memory = match self.memory.try_read() {
            Ok(memory) => memory,
            Err(TryLockError::Poisoned(poisoned)) => poisoned.into_inner(),
            Err(TryLockError::WouldBlock) => return None,
        };
        memory.is_some().then_some(Words(memory))
    }

    /// Puts `memory` in place of what it has, and gives that back; or gives
    /// `memory` back, if a thread was at the lane each time. Only for a lane
    /// that is nobody's. It never queues for the lock: a thread that lets go
    /// of one waited for has to wake the one that waits, which is no work
    /// for an audio thread.
    fn swap(
        &self,
        mut memory: Option<Memory>,
        within: Duration,
    ) -> Result<Option<Memory>, Option<Memory>> {
        let began = Instant::now();
        loop {
            let place = match self.memory.try_write() {
                Ok(place) => Some(place),
                Err(TryLockError::Poisoned(poisoned)) => Some(poisoned.into_inner()),
                Err(TryLockError::WouldBlock) => None,
            };
            if let Some(mut place) = place {
                std::mem::swap(&mut *place, &mut memory);
                return Ok(memory);
            }
            if began.elapsed() >= within {
                return Err(memory);
            }
            std::thread::sleep(TRY_AGAIN);
        }
    }
}

/// The channel an owner word names.
fn channel_of(owner: u64) -> Option<usize> {
    ((owner & 0xffff_ffff) as usize).checked_sub(1)
}

/// Where a test can step in between two steps of the writer's or a reader's:
/// what another thread may do just there is done there for certain.
#[cfg(test)]
mod step_in {
    use std::cell::RefCell;

    #[derive(Clone, Copy, PartialEq, Eq, Debug)]
    pub(super) enum At {
        /// The writer has seen a lane's owner, and not yet begun it.
        OwnerSeen,
        /// A reader of one channel has found its lane, and not yet looked at
        /// the owner.
        LaneFound,
        /// A reader has copied a lane, and not yet looked at its owner again.
        Copied,
    }

    type Act = Box<dyn FnOnce()>;
    thread_local!(static ACT: RefCell<Option<(At, Act)>> = const { RefCell::new(None) });

    /// Does `act` the next time this thread comes by `at`.
    pub(super) fn next(at: At, act: impl FnOnce() + 'static) {
        ACT.with(|slot| *slot.borrow_mut() = Some((at, Box::new(act))));
    }

    pub(super) fn here(at: At) {
        let act = ACT.with(|slot| slot.borrow_mut().take_if(|(wanted, _)| *wanted == at));
        if let Some((_, act)) = act {
            act();
        }
    }
}

/// What the thread that asks for channels keeps, behind a lock no audio
/// thread takes.
struct Asked {
    /// The bytes counted for the marks.
    _marks: Counted,
    /// The channels the program uses ([`RingChannels::set`]).
    used: ChannelSet,
    /// For each channel, the claims on it that live ([`RingChannels::claim`]):
    /// it is kept while there is one, used or not.
    claims: Box<[u32]>,
}

struct Shared {
    /// A place for each channel; those in use have their owner.
    lanes: Box<[Lane]>,
    /// The lane of each channel, or `NO_LANE`: where a reader looks. The
    /// lane's owner has the last word.
    lane_of: Box<[AtomicU16]>,
    asked: Mutex<Asked>,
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
    /// The number of the first frame since the stream last went on after a
    /// pause: see [`RingWriter::note_resumed`].
    resumed: AtomicU64,
    /// Whether the packets that come now are another sender's, and it is
    /// not known yet whose stream it will be: see
    /// [`RingWriter::note_stranger`].
    stranger: AtomicBool,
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
///
/// # Panics
///
/// Past the program's limit ([`set_buffer_limit`]), or with no memory for
/// it: where either may be, use [`ring_of`].
pub fn ring(channels: usize, capacity_frames: usize) -> (RingWriter, RingReader) {
    match ring_of(channels, capacity_frames, ChannelSet::ALL) {
        Ok(ring) => ring,
        Err(error) => panic!("a ring of {channels} channels: {error}"),
    }
}

/// [`ring`] that holds only the channels in `used`, of `channels` that each
/// frame written has: see the module's notes. The others read as silence.
///
/// # Errors
///
/// OutOfMemory when it would pass the program's limit
/// ([`set_buffer_limit`]) or the system has no memory for it; nothing is
/// held then.
pub fn ring_of(
    channels: usize,
    capacity_frames: usize,
    used: ChannelSet,
) -> io::Result<(RingWriter, RingReader)> {
    let capacity = capacity_frames.max(64).next_power_of_two();
    let marks = Counted::take(capacity * size_of::<AtomicU64>())?;
    let shared = Arc::new(Shared {
        lanes: (0..channels).map(|_| Lane::empty()).collect(),
        lane_of: (0..channels).map(|_| AtomicU16::new(NO_LANE)).collect(),
        asked: Mutex::new(Asked {
            _marks: marks,
            used: ChannelSet::NONE,
            claims: vec![0; channels].into(),
        }),
        written: (0..capacity).map(|_| AtomicU64::new(0)).collect(),
        mask: capacity - 1,
        channels,
        head: AtomicU64::new(NO_HEAD),
        floor: AtomicU32::new(0),
        played: AtomicU64::new(NO_HEAD),
        restarts: Snapshot::new([0, NO_HEAD]),
        resumed: AtomicU64::new(0),
        stranger: AtomicBool::new(false),
        arrived_late: AtomicU64::new(0),
        generation: AtomicU64::new(0),
    });
    let channels = RingChannels {
        shared: shared.clone(),
    };
    channels.set(used)?;
    Ok((
        RingWriter {
            shared: shared.clone(),
            head: None,
            head_number: FIRST_FRAME,
            stored_end: FIRST_FRAME - capacity as u64,
            floor: 0,
            restarts: 0,
            #[cfg(test)]
            slot_stores: std::cell::Cell::new(0),
        },
        RingReader::new(shared),
    ))
}

/// Says which of a ring's channels it holds, while it is written and read.
/// Not for a real-time thread: it allocates, and takes a lock.
#[derive(Clone)]
pub struct RingChannels {
    shared: Arc<Shared>,
}

impl RingChannels {
    /// The ring holds the channels in `used` from now on, of those its
    /// stream has, and those with a [`Tap`](crate::relay::Tap). A channel it did not hold is silence until the writer
    /// next stores: its audio begins there, and the silence before is no
    /// loss. The others are not touched. A channel let go of is silence at
    /// once, so let go of it only when it is played no more. Its memory
    /// goes to a channel added in the same call, or is freed before this
    /// returns. Where a thread is at it for 5 ms (or for one sleep of the
    /// system's, if that is longer, as on Windows) it stays until the next
    /// call, or until [`RingChannels::bytes`] is read. The
    /// 5 ms are for each such channel, one after another: a call takes
    /// microseconds to a few milliseconds, and longer on a machine so busy
    /// that threads wait in the middle of a copy.
    ///
    /// # Errors
    ///
    /// OutOfMemory as [`ring_of`]; then nothing is changed.
    pub fn set(&self, used: ChannelSet) -> io::Result<()> {
        let mut asked = self.asked();
        let before = std::mem::replace(&mut asked.used, used);
        let arranged = self.arrange(&mut asked);
        if arranged.is_err() {
            asked.used = before;
        }
        arranged
    }

    /// Keeps `channel` in the ring for as long as the claim lives, whatever
    /// [`RingChannels::set`] says meanwhile. Errors as `set` does; one for a
    /// channel the stream does not have claims nothing.
    pub(crate) fn claim(&self, channel: u16) -> io::Result<Claim> {
        let mut asked = self.asked();
        let index = usize::from(channel);
        if let Some(claims) = asked.claims.get_mut(index) {
            *claims += 1;
            if let Err(error) = self.arrange(&mut asked) {
                asked.claims[index] -= 1;
                return Err(error);
            }
        }
        Ok(Claim {
            channels: self.clone(),
            channel: index,
        })
    }

    fn asked(&self) -> MutexGuard<'_, Asked> {
        let asked = &self.shared.asked;
        asked.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Gives a lane to each channel used or claimed, takes it from the
    /// others, and frees the memory left over.
    fn arrange(&self, asked: &mut Asked) -> io::Result<()> {
        let shared = &*self.shared;
        let Asked { used, claims, .. } = asked;
        let wanted = |channel: usize| {
            claims[channel] > 0 || u16::try_from(channel).is_ok_and(|c| used.has(c))
        };
        let held = |channel: usize| shared.lane_of[channel].load(ORDER) != NO_LANE;
        let new = (0..shared.channels).filter(|&c| wanted(c) && !held(c));
        let free = shared.lanes.iter().filter(|lane| {
            let owner = channel_of(lane.owner.load(ORDER));
            lane.words().is_some() && owner.is_none_or(|c| !wanted(c))
        });
        // The memory for all of them first, so that a refusal changes nothing.
        let lacking = new.clone().count().saturating_sub(free.count());
        let mut made = Vec::with_capacity(lacking);
        for _ in 0..lacking {
            made.push(Memory::make(shared.capacity())?);
        }
        for lane in &shared.lanes {
            let owner = lane.owner.load(ORDER);
            if let Some(channel) = channel_of(owner).filter(|&c| !wanted(c)) {
                // Nobody's first: a reader that has the lane finds out.
                lane.owner.store(owner & !0xffff_ffff, ORDER);
                shared.lane_of[channel].store(NO_LANE, ORDER);
            }
        }
        for channel in new.collect::<Vec<_>>() {
            let nobodys = |lane: &&Lane| channel_of(lane.owner.load(ORDER)).is_none();
            // One with memory, or else an empty place and memory made now.
            let kept = shared
                .lanes
                .iter()
                .filter(nobodys)
                .find(|l| l.words().is_some());
            let place = || {
                shared
                    .lanes
                    .iter()
                    .filter(nobodys)
                    .find(|l| l.words().is_none())
            };
            let Some(lane) = kept.or_else(place) else {
                continue; // There are as many places as channels.
            };
            if lane.words().is_none() {
                // As many were made as were lacking. No thread stays at a
                // lane with no memory: it is had at the first try or so.
                let _ = lane.swap(made.pop(), Duration::MAX);
            }
            // The next owner: its audio begins where the writer says, which
            // it cannot have said yet.
            let count = (lane.owner.load(ORDER) >> 32).wrapping_add(1) & 0x7fff_ffff;
            lane.from.store(NOT_YET | count, ORDER);
            lane.owner.store(count << 32 | (channel as u64 + 1), ORDER);
            let at = shared.lanes.iter().position(|l| std::ptr::eq(l, lane));
            let at = at.and_then(|at| u16::try_from(at).ok()).unwrap_or(NO_LANE);
            shared.lane_of[channel].store(at, ORDER);
        }
        self.free_left_over(TRY_FOR);
        Ok(())
    }

    /// Frees the memory of lanes that are nobody's, where no thread is at
    /// it. Only with [`Shared::asked`] held: a lane's owner is set under it.
    fn free_left_over(&self, within: Duration) {
        for lane in &self.shared.lanes {
            if channel_of(lane.owner.load(ORDER)).is_none() && lane.words().is_some() {
                // Freed here, once the lock is let go of.
                drop(lane.swap(None, within));
            }
        }
    }

    /// What the ring takes now, in bytes, of what [`buffer_bytes`] counts
    /// for the whole program: the marks of its frames, and the memory of
    /// each lane that has some, a channel's or one not yet freed. What could
    /// not be freed when its channel was let go of is tried again here,
    /// once and without waiting: read now and then, nothing stays for good.
    /// Not for an audio thread, since it may free.
    pub fn bytes(&self) -> usize {
        let asked = match self.shared.asked.try_lock() {
            Ok(asked) => Some(asked),
            Err(TryLockError::Poisoned(poisoned)) => Some(poisoned.into_inner()),
            Err(TryLockError::WouldBlock) => None,
        };
        if asked.is_some() {
            self.free_left_over(Duration::ZERO);
        }
        drop(asked);
        let lanes = self.shared.lanes.iter();
        let words = lanes.filter_map(Lane::words).map(|words| words.len());
        let marks = self.shared.written.len() * size_of::<AtomicU64>();
        marks + words.sum::<usize>() * size_of::<AtomicU32>()
    }

    /// The channels it holds now.
    pub fn held(&self) -> ChannelSet {
        let lanes = self.shared.lane_of.iter().zip(0u16..);
        ChannelSet::of(
            lanes
                .filter(|(lane, _)| lane.load(ORDER) != NO_LANE)
                .map(|(_, c)| c),
        )
    }
}

/// Keeps one channel in a ring while it lives ([`RingChannels::claim`]).
/// Its drop takes a lock no audio thread takes, and frees the channel's
/// memory if nothing else keeps it: not for an audio thread.
pub(crate) struct Claim {
    channels: RingChannels,
    channel: usize,
}

impl Drop for Claim {
    fn drop(&mut self) {
        let mut asked = self.channels.asked();
        if let Some(claims) = asked.claims.get_mut(self.channel) {
            *claims -= 1;
            // Lets go at most: that needs no memory, and cannot fail.
            let _ = self.channels.arrange(&mut asked);
        }
    }
}

/// The writing side of a ring. There is only ever one.
pub struct RingWriter {
    shared: Arc<Shared>,
    head: Option<u32>,
    /// `head` counted without wrapping; with no head, at least one past
    /// every frame number written so far, so that a stream started afresh
    /// never finds its frames' numbers in the slots.
    head_number: u64,
    /// One past the furthest frame ever stored, over every stream. Every
    /// frame of a stream started since has a number at or above it.
    stored_end: u64,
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

    /// Says which of its channels the ring holds ([`RingChannels`]).
    pub fn channels(&self) -> RingChannels {
        RingChannels {
            shared: self.shared.clone(),
        }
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

    /// Says that the stream goes on at `position` after a pause longer than any
    /// playout's delay: what is held before that had its time, and reads as
    /// silence from here on ([`FrameState::NotHeld`]). Behind the head for a
    /// stream whose timestamps once went back. A packet stored later that
    /// begins sooner came after the pause too, and is heard. One store.
    pub(crate) fn note_resumed(&self, position: u32) {
        let from = self.number(position).min(self.head_number);
        self.shared.resumed.store(from, ORDER);
    }

    /// Says whether the last packet was another sender's than the one whose
    /// audio is held: what is held may be what a sender now gone has sent
    /// last. Nobody begins with it then ([`RingReader::held_from`]).
    pub(crate) fn note_stranger(&self, stranger: bool) {
        self.shared.stranger.store(stranger, ORDER);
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
        // Every number written is below `head_number`. The next stream's
        // frames are numbered from a ring's length above it: a packet from
        // before its first may still come, and must not get the number of
        // a frame the old stream left in the slots.
        if self.head.take().is_some() {
            self.head_number += self.shared.capacity() as u64;
        }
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
        self.stored_end = self.head_number;
    }

    /// The lanes to store a put in now, each with its channel: those with an
    /// owner. For one that has a new owner this also says from which frame
    /// on its audio is that owner's: past every frame stored so far, since
    /// at those the lane holds what its last owner's stream was.
    fn lanes(&self) -> impl Iterator<Item = (usize, Words<'_>, u64)> + '_ {
        let past_all = self.stored_end;
        self.shared.lanes.iter().filter_map(move |lane| {
            let owner = lane.owner.load(ORDER);
            let channel = channel_of(owner)?;
            let samples = lane.words()?;
            #[cfg(test)]
            step_in::here(step_in::At::OwnerSeen);
            let not_yet = NOT_YET | owner >> 32;
            // Only for the owner just seen: if it has changed since, this
            // fails, and the lane is the next put's to begin.
            let said = lane.from.compare_exchange(not_yet, past_all, ORDER, ORDER);
            let from = match said {
                Ok(_) => past_all,
                Err(from) if from & NOT_YET == 0 => from,
                Err(_) => return None,
            };
            Some((channel, samples, from))
        })
    }

    fn store(&self, position: u32, samples: &[f32]) {
        let shared = &*self.shared;
        let channels = shared.channels;
        let first = self.number(position);
        let frames = samples.len() / channels;
        // Whatever is stored now came after the pause: see `note_resumed`.
        if first < shared.resumed.load(ORDER) {
            shared.resumed.store(first, ORDER);
        }
        let slot = |index: usize| position.wrapping_add(index as u32) as usize & shared.mask;
        let marked =
            |index: usize| shared.written[slot(index)].load(ORDER) == first + index as u64 + 1;
        // A frame already held, brought again with other audio (an old
        // stream's packet over a new one's): the generation goes odd before
        // any of it is stored, and even again after the put's last store.
        // The same audio again (a duplicate, a second leg) changes nothing
        // read, and moves nothing; nor does what is behind a lane's first
        // frame, which reads as silence.
        let again = (0..frames).any(marked);
        let changed = again
            && self.lanes().any(|(channel, lane, from)| {
                (0..frames).any(|index| {
                    first + index as u64 >= from
                        && marked(index)
                        && lane[slot(index)].load(ORDER)
                            != samples[index * channels + channel].to_bits()
                })
            });
        if changed {
            shared.generation.fetch_add(1, ORDER);
        }
        // A reader looks at a frame's mark before its samples: marked last,
        // a frame is never taken as written before its samples are. (A slot
        // about to hold another frame is below the floor first: see `put`.)
        #[cfg(test)]
        let mut stored = 0;
        for (channel, lane, _) in self.lanes() {
            for index in 0..frames {
                let sample = samples[index * channels + channel];
                lane[slot(index)].store(sample.to_bits(), ORDER);
            }
            #[cfg(test)]
            {
                stored += frames as u64;
            }
        }
        for index in 0..frames {
            shared.written[slot(index)].store(first + index as u64 + 1, ORDER);
        }
        #[cfg(test)]
        self.slot_stores
            .set(self.slot_stores.get() + stored + frames as u64);
        if changed {
            shared.generation.fetch_add(1, ORDER);
        }
    }
}

/// A reading side of a ring. Reading never waits for the writer.
pub struct RingReader {
    shared: Arc<Shared>,
    /// The channels it gives, in order ([`RingReader::of_channels`]); every
    /// channel if `None`.
    picked: Option<Arc<[u16]>>,
    underrun_frames: u64,
    /// The writer's restarts as last read.
    restarts: (u64, Option<u32>),
}

impl Clone for RingReader {
    /// The new reader counts its own underruns, from zero.
    fn clone(&self) -> Self {
        let picked = self.picked.clone();
        RingReader {
            picked,
            ..RingReader::new(self.shared.clone())
        }
    }
}

impl RingReader {
    fn new(shared: Arc<Shared>) -> Self {
        RingReader {
            shared,
            picked: None,
            underrun_frames: 0,
            restarts: (0, None),
        }
    }

    /// The channels of each frame it gives.
    pub(crate) fn channels(&self) -> usize {
        let picked = self.picked.as_ref();
        picked.map_or(self.shared.channels, |picked| picked.len())
    }

    /// A reader that gives the channels `list` names only (from 0, of those
    /// this one gives), in that order: a frame it reads has one sample for
    /// each. One this reader does not have is silence. Reading a few of
    /// many costs what those few do.
    ///
    /// # Panics
    ///
    /// On an empty list.
    pub fn of_channels(&self, list: &[u16]) -> RingReader {
        assert!(!list.is_empty(), "a reader gives at least one channel");
        let ring_channel = |channel: &u16| match &self.picked {
            Some(picked) => *picked.get(usize::from(*channel)).unwrap_or(&u16::MAX),
            None => *channel,
        };
        RingReader {
            picked: Some(list.iter().map(ring_channel).collect()),
            ..RingReader::new(self.shared.clone())
        }
    }

    /// One past the newest frame written.
    pub fn head(&self) -> Option<u32> {
        self.head_number().map(|head| head as u32)
    }

    /// The oldest frame the ring still holds; None before the first write,
    /// and before the first after the stream was forgotten. The writer moves
    /// it on before it writes over a frame: asked after a read, every frame
    /// of that read that was written over, also while it was read, is before
    /// it, unless the stream was forgotten meanwhile. One atomic load beside
    /// the head's.
    pub fn oldest(&self) -> Option<u32> {
        self.head_number().map(|_| self.shared.floor.load(ORDER))
    }

    /// The frame from which on what the ring holds is this stream's as it is
    /// now: not older than the ring holds, or than the stream's last restart
    /// ([`RingWriter::note_restart`]), or its last pause of a second or more
    /// that its timestamps don't show. The frames from there on may have
    /// holes. `None` before the first write, and while a restart is being
    /// noted. A few atomic loads: never waits.
    pub fn stream_from(&self) -> Option<u32> {
        self.stream_from_number().map(|(from, _)| from as u32)
    }

    /// [`RingReader::stream_from`], and the head, as numbers.
    fn stream_from_number(&self) -> Option<(u64, u64)> {
        let shared = &*self.shared;
        let head = self.head_number()?;
        let [_, ended] = shared.restarts.try_read()?;
        // A frame's number, if it is behind the head and in the ring.
        let number = |position: u32| {
            let age = (head as u32).wrapping_sub(position) as i32;
            (0..=shared.capacity() as i64)
                .contains(&i64::from(age))
                .then(|| head - age as u64)
        };
        let mut from = number(shared.floor.load(ORDER)).unwrap_or(head);
        if ended != NO_HEAD {
            // Ahead of the head: the old stream's count, which was forgotten
            // with its frames.
            from = from.max(number(ended as u32).unwrap_or(0));
        }
        from = from.max(shared.resumed.load(ORDER));
        Some((from.min(head), head))
    }

    /// [`RingReader::stream_from`] for the channels this reader gives: not
    /// older than their own first audio in the ring either, where a lane was
    /// another channel's before. The newest frame ([`RingReader::head`]) where
    /// that cannot be told: a channel the ring does not hold, or whose first
    /// audio is yet to come. `None` also while the last packet that came was
    /// another sender's: it may be about to take the stream over. A few atomic
    /// loads more for each channel.
    pub fn held_from(&self) -> Option<u32> {
        let shared = &*self.shared;
        if shared.stranger.load(ORDER) {
            return None;
        }
        let (mut from, head) = self.stream_from_number()?;
        for column in 0..self.channels() {
            let picked = self.picked.as_deref();
            let channel = picked.map_or(column, |picked| usize::from(picked[column]));
            let lane = shared.lane_of.get(channel).map(|lane| lane.load(ORDER));
            let lane = lane.and_then(|lane| shared.lanes.get(usize::from(lane)));
            let began = lane.and_then(|lane| {
                let began = lane.from.load(ORDER);
                let its_own = channel_of(lane.owner.load(ORDER)) == Some(channel);
                (its_own && began & NOT_YET == 0).then_some(began)
            });
            from = from.max(began.unwrap_or(head));
        }
        Some(from.min(head) as u32)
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
        let frames = out.len() / self.channels();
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
        let frames = out.len() / self.channels();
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
    /// for each frame. Counts no underruns.
    ///
    /// Unlike there, a mark is the channel's: a frame that came while the
    /// ring did not hold the channel, or held it for another, is
    /// [`FrameState::NotHeld`], not audio that is silent. So is every frame
    /// if its lane goes to another owner while it is read.
    pub(crate) fn read_channel(
        &mut self,
        position: u32,
        channel: usize,
        out: &mut [f32],
        marks: &mut [FrameState],
    ) {
        let shared = &*self.shared;
        let channel = match self.picked.as_deref() {
            Some(picked) => picked.get(channel).map_or(usize::MAX, |c| usize::from(*c)),
            None => channel,
        };
        // The lane, its owner and its first frame, as `read_into` looks.
        let lane = shared
            .lane_of
            .get(channel)
            .and_then(|lane| shared.lanes.get(usize::from(lane.load(ORDER))))
            .and_then(|lane| {
                #[cfg(test)]
                step_in::here(step_in::At::LaneFound);
                let owner = lane.owner.load(ORDER);
                let from = lane.from.load(ORDER);
                let its_own = channel_of(owner) == Some(channel) && from & NOT_YET == 0;
                let samples = lane.words().filter(|_| its_own)?;
                Some((lane, owner, from, samples))
            });
        let head = self.head_number();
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
                let number = head - age as u64;
                // The mark first, as in `read_into`.
                if shared.written[slot].load(ORDER) != number + 1 {
                    FrameState::Lost
                } else if let Some((.., samples)) =
                    lane.as_ref().filter(|(_, _, from, _)| number >= *from)
                {
                    *sample = f32::from_bits(samples[slot].load(ORDER));
                    FrameState::Audio
                } else {
                    FrameState::NotHeld
                }
            };
        }
        #[cfg(test)]
        step_in::here(step_in::At::Copied);
        // Given to another channel while it was read: any of it may be that
        // one's.
        if lane.is_some_and(|(lane, owner, ..)| lane.owner.load(ORDER) != owner) {
            for (sample, mark) in out.iter_mut().zip(marks.iter_mut()) {
                if *mark == FrameState::Audio {
                    (*sample, *mark) = (0.0, FrameState::NotHeld);
                }
            }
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
        let channels = self.channels();
        let shared = &*self.shared;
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
        let resumed = shared.resumed.load(ORDER);
        let audio = !out.is_empty();
        out.fill(0.0);
        // Some frames at a time: which of them are written, a bit each, then
        // each channel's audio of those.
        for start in (0..frames).step_by(64) {
            let some = (frames - start).min(64);
            let mut written = 0u64;
            for bit in 0..some {
                let index = start + bit;
                let at = position.wrapping_add(index as u32);
                let age = head.wrapping_sub(at) as i32;
                if age > 0 && head_number - (age as u64) < resumed {
                    mark(index, FrameState::NotHeld); // From before a pause.
                } else if age > 0 && age as usize <= shared.capacity() {
                    // A slot that names another frame (one a jump skipped, or
                    // older) is silence, whatever it holds.
                    let named = shared.written[at as usize & shared.mask].load(ORDER);
                    if named == head_number - age as u64 + 1 {
                        written |= 1 << bit;
                        mark(index, FrameState::Audio);
                    } else {
                        mark(index, FrameState::Lost);
                    }
                } else if age <= 0 {
                    self.underrun_frames += 1;
                    mark(index, FrameState::NotYet);
                } else {
                    mark(index, FrameState::NotHeld);
                }
            }
            if !audio || written == 0 {
                continue;
            }
            // The number of the first of them, which may be ahead of the head.
            let first_age = head.wrapping_sub(position.wrapping_add(start as u32)) as i32;
            let first = head_number.wrapping_add_signed(-i64::from(first_age));
            for column in 0..channels {
                let picked = self.picked.as_deref();
                let channel = picked.map_or(column, |picked| usize::from(picked[column]));
                let Some(lane) = shared.lane_of.get(channel) else {
                    continue;
                };
                let Some(lane) = shared.lanes.get(usize::from(lane.load(ORDER))) else {
                    continue;
                };
                let owner = lane.owner.load(ORDER);
                let from = lane.from.load(ORDER);
                let Some(samples) = lane.words() else {
                    continue;
                };
                if channel_of(owner) != Some(channel) || from & NOT_YET != 0 {
                    continue;
                }
                // Those before `from` are its last owner's.
                let others = (from.wrapping_sub(first) as i64).clamp(0, 64) as u32;
                let mut left = written & u64::MAX.checked_shl(others).unwrap_or(0);
                let slot = position.wrapping_add(start as u32) as usize & shared.mask;
                let block = &mut out[start * channels..(start + some) * channels];
                let run = samples.get(slot..slot + some);
                if let Some(run) = run.filter(|_| left.count_ones() as usize == some) {
                    // All of them, in one run: nearly every read.
                    for (frame, sample) in block.chunks_exact_mut(channels).zip(run) {
                        frame[column] = f32::from_bits(sample.load(ORDER));
                    }
                    left = 0;
                }
                while left != 0 {
                    let bit = left.trailing_zeros() as usize;
                    left &= left - 1;
                    let sample = samples[(slot + bit) & shared.mask].load(ORDER);
                    block[bit * channels + column] = f32::from_bits(sample);
                }
                #[cfg(test)]
                step_in::here(step_in::At::Copied);
                // Given to another channel while it was read: any of it may
                // be that one's.
                if lane.owner.load(ORDER) != owner {
                    for frame in block.chunks_exact_mut(channels) {
                        frame[column] = 0.0;
                    }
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
        let capacity = shared.capacity() as u32;
        // Counted back from the range's end, which is near what is held: a
        // stream silent for half a day has a range too long to be compared
        // by its start, as wrapping numbers.
        let end = position.wrapping_add(frames);
        let ahead = (end.wrapping_sub(head) as i32).max(0) as u32;
        let end = end.wrapping_sub(ahead);
        let oldest = head.wrapping_sub(capacity);
        let floor = shared.floor.load(ORDER);
        let held = |limit: u32| (end.wrapping_sub(limit) as i32).max(0) as u32;
        // Never more than the ring, whatever is asked: this runs in the
        // audio callback.
        let span = frames
            .saturating_sub(ahead)
            .min(held(oldest))
            .min(held(floor))
            .min(capacity);
        let start = end.wrapping_sub(span);
        let mut written = 0;
        let first = head_number.wrapping_sub(u64::from(head.wrapping_sub(start)));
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
/// There are two places, written in turn, so there is always a whole set
/// to read: a reader never waits for a writer, not for one that was
/// stopped in the middle of writing either. That matters where the writer
/// is an ordinary thread and the readers are real-time ones (a sound
/// card's callback and the sends that read its time): they would keep the
/// processors from the very thread they wait for, until the system takes
/// them off, on Linux after 950 ms.
///
/// Writes must not overlap: have one writer, or make writers take turns.
pub struct Snapshot<const N: usize> {
    /// How many sets were written. The newest is in the place of this
    /// number's last bit; the other place is the next writer's.
    written: AtomicU64,
    places: [[AtomicU64; N]; 2],
}

impl<const N: usize> Snapshot<N> {
    /// A snapshot holding `words`.
    pub fn new(words: [u64; N]) -> Self {
        Snapshot {
            written: AtomicU64::new(0),
            places: [words.map(AtomicU64::new), words.map(AtomicU64::new)],
        }
    }

    /// Replaces the words. Takes no lock and never waits, but there must be one
    /// writer at a time.
    pub fn write(&self, words: [u64; N]) {
        let next = self.written.load(ORDER).wrapping_add(1);
        for (cell, word) in self.places[(next % 2) as usize].iter().zip(words) {
            cell.store(word, ORDER);
        }
        self.written.store(next, ORDER);
    }

    /// The words as last written, or `None` if a whole write was made
    /// while they were read. One look, and never waits, so it is safe on a
    /// real-time thread.
    pub fn try_read(&self) -> Option<[u64; N]> {
        let before = self.written.load(ORDER);
        let place = &self.places[(before % 2) as usize];
        let words = std::array::from_fn(|index| place[index].load(ORDER));
        // This place is written again only after the other one was
        // published, which this count shows.
        (self.written.load(ORDER) == before).then_some(words)
    }

    /// The words as last written. Looks again only when a whole write was
    /// made meanwhile, so it waits for nobody and is safe on a real-time
    /// thread, whatever the writer's priority.
    pub fn read(&self) -> [u64; N] {
        loop {
            if let Some(words) = self.try_read() {
                return words;
            }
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
    fn the_oldest_frame_is_known_from_the_first_write_on() {
        let (mut writer, reader) = ring(2, 64);
        assert_eq!(reader.oldest(), None);
        writer.put(1_000, &block(1_000, 64));
        assert_eq!(reader.oldest(), Some(1_000));
        writer.put(1_064, &block(1_064, 10));
        assert_eq!(reader.oldest(), Some(1_010));
    }

    #[test]
    fn what_is_held_counts_from_a_restart_and_from_the_lanes_channel() {
        let (mut writer, reader) = ring_of(2, 256, ChannelSet::of([0])).unwrap();
        let channels = writer.channels();
        let first = reader.of_channels(&[0]);
        let second = reader.of_channels(&[1]);
        assert_eq!(first.held_from(), None);
        let start = u32::MAX - 99; // across the wrap
        let at = |frame: u32| start.wrapping_add(frame);
        writer.put(at(0), &block(at(0), 200));
        assert_eq!(first.held_from(), Some(at(0)));
        assert_eq!(second.held_from(), writer.head(), "not held: the newest");
        writer.put(at(200), &block(at(200), 100));
        assert_eq!(first.held_from(), Some(at(44)), "what was written over");
        // The other channel, on the same lane: from the next packet on.
        channels.set(ChannelSet::of([1])).unwrap();
        assert_eq!(second.held_from(), Some(at(300)), "none has come");
        writer.put(at(300), &block(at(300), 10));
        writer.put(at(310), &block(at(310), 10));
        assert_eq!(second.held_from(), Some(at(300)));
        assert_eq!(first.held_from(), Some(at(320)));
        assert_eq!(first.stream_from(), Some(at(64)), "of any channel");
        assert_eq!(reader.held_from(), Some(at(320)), "all it gives");
        // A restart that goes on, one that goes forward, one that goes back.
        writer.note_restart();
        writer.put(at(320), &block(at(320), 10));
        assert_eq!(second.held_from(), Some(at(320)));
        assert_eq!(second.stream_from(), Some(at(320)));
        for next in [at(350), at(5)] {
            writer.note_restart();
            writer.reset();
            assert_eq!(second.held_from(), None);
            writer.put(next, &block(next, 10));
            assert_eq!(second.held_from(), Some(next));
        }
    }

    /// Read at the ring's very end while it is written: whatever comes out
    /// silent is before the oldest frame asked for after the read.
    #[test]
    fn a_frame_written_over_while_it_is_read_is_before_the_oldest() {
        const FRAMES: usize = 32;
        let (mut writer, mut reader) = ring(2, 256);
        writer.put(0, &block(0, 256));
        let stop = AtomicBool::new(false);
        std::thread::scope(|scope| {
            scope.spawn(|| {
                let mut at = 256u32;
                while !stop.load(Ordering::Relaxed) {
                    writer.put(at, &block(at, FRAMES));
                    at = at.wrapping_add(FRAMES as u32);
                }
            });
            let (mut written_over, mut missed) = (0, None);
            for _ in 0..200_000 {
                let from = reader.head().unwrap().wrapping_sub(256);
                let got = read(&mut reader, from, FRAMES);
                let oldest = reader.oldest().unwrap();
                for (frame, sample) in (0..).map(|i| from.wrapping_add(i)).zip(got) {
                    if sample == 0.0 {
                        written_over += 1;
                        if oldest.wrapping_sub(frame) as i32 <= 0 {
                            missed = Some((frame, oldest));
                        }
                    }
                }
            }
            stop.store(true, Ordering::Relaxed);
            println!("measured: {written_over} frames written over while read");
            assert_eq!(missed, None, "(silent frame, the oldest told)");
        });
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

    /// A stream's first two packets the wrong way round: both are heard,
    /// on the first stream, after a restart, and on a channel that had
    /// another's lane before the restart.
    #[test]
    fn a_streams_first_two_packets_swapped_are_both_heard() {
        let (mut writer, reader) = ring_of(2, 256, ChannelSet::of([0])).unwrap();
        let channels = writer.channels();
        for (stream, first) in [(0, 100u32), (1, 100), (2, 124), (3, u32::MAX - 30)] {
            let used = stream % 2;
            channels.set(ChannelSet::of([used])).unwrap();
            let mut reader = reader.of_channels(&[used]);
            writer.reset();
            writer.put(first.wrapping_add(48), &block(first.wrapping_add(48), 48));
            writer.put(first, &block(first, 48));
            let (mut out, mut marks) = ([0.0; 96], [FrameState::NotYet; 96]);
            reader.read_marked(first, &mut out, &mut marks);
            assert_eq!(marks, [FrameState::Audio; 96], "stream {stream}");
            for (index, sample) in out.iter().enumerate() {
                let at = value(first.wrapping_add(index as u32));
                let sent = if used == 0 { at } else { -at };
                assert_eq!(*sample, sent, "stream {stream}, frame {index}");
            }
            // And as a tap reads it.
            let (mut one, mut its) = ([9.0; 96], [FrameState::NotYet; 96]);
            reader.read_channel(first, 0, &mut one, &mut its);
            assert_eq!((one, its), (out, marks), "stream {stream}");
        }
    }

    /// A restart that goes on at the old stream's timestamps, then a short
    /// late packet from before the new stream's first: what the old stream
    /// left around it stays unheard.
    #[test]
    fn a_late_packet_after_a_restart_uncovers_nothing_of_the_old_stream() {
        let (mut writer, mut reader) = ring(2, 256);
        writer.put(1_000, &block(1_000, 48));
        writer.reset();
        writer.put(1_048, &block(1_048, 48));
        writer.put(1_000, &block(1_000, 4));
        let (mut out, mut marks) = ([9.0; 192], [FrameState::NotYet; 96]);
        reader.read_marked(1_000, &mut out, &mut marks);
        assert_eq!(marks[..4], [FrameState::Audio; 4]);
        assert_eq!(marks[4..48], [FrameState::Lost; 44]);
        assert_eq!(out[8..96], [0.0; 88]);
        assert_eq!(marks[48..], [FrameState::Audio; 48]);
        assert_eq!(reader.arrivals(1_000, 96), (52, 44));
        // And as a tap reads it.
        for channel in 0..2 {
            let (mut one, mut its) = ([9.0; 96], [FrameState::NotYet; 96]);
            reader.read_channel(1_000, channel, &mut one, &mut its);
            assert_eq!(its, marks);
            assert!((0..96).all(|index| one[index] == out[index * 2 + channel]));
        }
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

    /// Asked of frames the ring let go of, or that have not come, it counts
    /// nothing and at once: it is asked in the audio callback, as a run of
    /// silence ends, and a playout catching up from far behind asks at the
    /// very end of what is held.
    #[test]
    fn arrivals_of_a_run_the_ring_no_longer_holds_are_none() {
        let (mut writer, reader) = ring(1, 64);
        // The numbers wrap in the middle of what is held.
        let first = 0u32.wrapping_sub(200);
        for at in (0..232).step_by(8) {
            writer.put(first.wrapping_add(at), &[0.5; 8]);
        }
        // Held: the last 64, from 168 to 231.
        let asked = |from: i32, frames| reader.arrivals(first.wrapping_add_signed(from), frames);
        for from in -300..400 {
            for frames in [0, 1, 7, 8, 64, 200, 1_000] {
                let held = (from..from + frames).filter(|at| (168..232).contains(at));
                let want = (held.count() as u32, 0);
                assert_eq!(asked(from, frames as u32), want, "{from}, {frames}");
            }
        }
        // Runs longer than half the way round the numbers, 12.4 h at 48
        // kHz, that end in what is held, before it and after it.
        for frames in [(1u32 << 31) - 1, 1 << 31, (1 << 31) + 9, u32::MAX] {
            for (end, want) in [(200u32, 32), (100, 0), (500, 64)] {
                let from = first.wrapping_add(end).wrapping_sub(frames);
                assert_eq!(
                    reader.arrivals(from, frames),
                    (want, 0),
                    "{frames} to {end}"
                );
            }
        }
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

    /// A ring of `channels` channels that holds those in `used`.
    fn some(channels: usize, frames: usize, used: &[u16]) -> (RingWriter, RingReader) {
        ring_of(channels, frames, ChannelSet::of(used.iter().copied())).expect("room for it")
    }

    /// `frames` frames of `channels` channels, each sample its channel's own
    /// value: 1.0 for the first, 2.0 for the second and so on.
    fn own(channels: usize, frames: usize) -> Vec<f32> {
        let frame = (1..=channels).map(|c| c as f32);
        frame.cycle().take(channels * frames).collect()
    }

    /// Channel `channel` of what `reader` gives.
    fn heard(reader: &mut RingReader, position: u32, frames: usize, channel: usize) -> Vec<f32> {
        let channels = reader.channels();
        let mut out = vec![9.0; frames * channels];
        reader.read(position, &mut out);
        out.iter()
            .skip(channel)
            .step_by(channels)
            .copied()
            .collect()
    }

    #[test]
    fn a_set_of_channels_holds_those_it_was_given() {
        let set = ChannelSet::of([0, 63, 64, 255, 256, 9_999]);
        let held: Vec<u16> = (0..=300).filter(|&c| set.has(c)).collect();
        assert_eq!(held, [0, 63, 64, 255]);
        assert!((0..=255).all(|c| ChannelSet::default().has(c) && !ChannelSet::NONE.has(c)));
    }

    #[test]
    fn a_channel_that_is_not_held_is_silence_and_the_others_are_as_sent() {
        let (mut writer, mut reader) = some(4, 64, &[1, 3]);
        writer.put(100, &own(4, 32));
        let mut out = [9.0; 4 * 32];
        let mut marks = [FrameState::NotYet; 32];
        reader.read_marked(100, &mut out, &mut marks);
        for frame in out.chunks(4) {
            assert_eq!(frame, [0.0, 2.0, 0.0, 4.0]);
        }
        assert!(marks.iter().all(|m| *m == FrameState::Audio), "{marks:?}");
        assert_eq!(writer.channels().held(), ChannelSet::of([1, 3]));
        assert_eq!(writer.channels().held(), ChannelSet::of([3, 1]));
    }

    /// Added while the stream plays: silence before, its audio from the next
    /// put on, no loss counted, and the channel beside it untouched.
    #[test]
    fn a_channel_added_begins_at_the_next_put_and_no_other_hears_of_it() {
        let (mut writer, mut reader) = some(3, 256, &[0]);
        let channels = writer.channels();
        writer.put(0, &own(3, 48));
        channels.set(ChannelSet::of([0, 2])).unwrap();
        assert_eq!(heard(&mut reader, 0, 48, 2), [0.0; 48]);
        let generation = reader.generation();
        writer.put(48, &own(3, 48));
        assert_eq!(heard(&mut reader, 0, 96, 0), [1.0; 96]);
        assert_eq!(heard(&mut reader, 0, 48, 2), [0.0; 48]);
        assert_eq!(heard(&mut reader, 48, 48, 2), [3.0; 48]);
        let mut lost = [true; 96];
        reader.lost_frames(0, &mut lost);
        assert_eq!(lost, [false; 96], "silence before it is no loss");
        assert_eq!(
            (reader.arrivals(0, 96), reader.underrun_frames()),
            ((96, 0), 0)
        );
        assert_eq!(reader.generation(), generation, "nothing held was changed");
    }

    /// The former channel's audio is a value no other channel has: it is
    /// looked for in all that is read of the next one, whatever order the
    /// packets come in, and past a jump and a restart.
    #[test]
    fn a_lane_given_to_another_channel_never_sounds_of_the_one_before() {
        const FORMER: f32 = 1.0;
        let clean = |reader: &mut RingReader, position: u32, frames: usize| {
            let got = heard(reader, position, frames, 1);
            assert!(got.iter().all(|s| *s != FORMER), "{position}: {got:?}");
            got
        };
        // The lane is full of the former channel's, ahead too: a packet that
        // came early.
        let filled = || {
            let (mut writer, reader) = some(2, 256, &[0]);
            for at in (0..192).step_by(48) {
                writer.put(at, &own(2, 48));
            }
            writer.put(240, &own(2, 48));
            writer.channels().set(ChannelSet::of([1])).unwrap();
            (writer, reader)
        };
        // Before the writer says anything.
        let (mut writer, mut reader) = filled();
        assert_eq!(clean(&mut reader, 32, 256), [0.0; 256]);
        // The late packet, behind what came early.
        writer.put(192, &own(2, 48));
        assert_eq!(clean(&mut reader, 32, 256), [0.0; 256]);
        // In order from there on.
        writer.put(288, &own(2, 48));
        let got = clean(&mut reader, 100, 236);
        assert_eq!(
            (&got[..188], &got[188..]),
            (&[0.0; 188][..], &[2.0; 48][..])
        );
        // A jump: the slots skipped still hold the former channel's.
        let (mut writer, mut reader) = filled();
        writer.put(400, &own(2, 48));
        let got = clean(&mut reader, 192, 256);
        assert_eq!(
            (&got[..208], &got[208..]),
            (&[0.0; 208][..], &[2.0; 48][..])
        );
        // The sender starts again elsewhere, and where it was.
        for again in [1_000_000, 0, 240] {
            let (mut writer, mut reader) = filled();
            writer.note_restart();
            writer.reset();
            assert_eq!(clean(&mut reader, again, 256), [0.0; 256]);
            writer.put(again, &own(2, 48));
            let got = clean(&mut reader, again, 256);
            assert_eq!((&got[..48], &got[48..]), (&[2.0; 48][..], &[0.0; 208][..]));
        }
    }

    #[test]
    fn a_reader_of_some_channels_gives_those_in_its_order() {
        let (mut writer, reader) = some(8, 128, &[1, 4, 6]);
        writer.put(0, &own(8, 100));
        let mut picked = reader.of_channels(&[6, 1, 3, 9]);
        // Across the blocks a read goes by, with frames not written yet.
        let mut out = [9.0; 4 * 110];
        let mut marks = [FrameState::Lost; 110];
        picked.read_marked(0, &mut out, &mut marks);
        for (at, frame) in out.chunks(4).enumerate() {
            let want = if at < 100 {
                [7.0, 2.0, 0.0, 0.0]
            } else {
                [0.0; 4]
            };
            assert_eq!(frame, want, "{at}");
        }
        assert_eq!(marks[99..101], [FrameState::Audio, FrameState::NotYet]);
        assert_eq!(picked.underrun_frames(), 10);
        // Its copies give the same, and a list is of what a reader gives.
        for mut reader in [
            picked.of_channels(&[1, 0]),
            picked.of_channels(&[1, 0]).clone(),
        ] {
            assert_eq!(heard(&mut reader, 0, 100, 0), [2.0; 100]);
            assert_eq!(heard(&mut reader, 0, 100, 1), [7.0; 100]);
        }
    }

    /// The lane goes from the first channel to the second just when the writer
    /// has seen that it is the first's, new and not begun: the writer must not
    /// begin it for the second, for what it stores now is the first's.
    #[test]
    fn a_lane_that_changes_hands_as_the_writer_begins_it_is_begun_anew() {
        let (mut writer, mut reader) = some(2, 256, &[0]);
        let channels = writer.channels();
        step_in::next(step_in::At::OwnerSeen, move || {
            channels.set(ChannelSet::of([1])).unwrap();
        });
        writer.put(0, &own(2, 48));
        assert_eq!(writer.channels().held(), ChannelSet::of([1]), "it was done");
        writer.put(48, &own(2, 48));
        let got = heard(&mut reader, 0, 96, 1);
        assert!(got.iter().all(|s| *s != 1.0), "the first is heard: {got:?}");
        assert_eq!(
            got[48..],
            [2.0; 48],
            "and the second is, from its first put"
        );
    }

    /// The lane goes to another channel, and is written for it, while a
    /// reader copies it for the first: that gives silence, not a mix.
    #[test]
    fn a_lane_that_changes_hands_while_it_is_read_gives_silence() {
        let (mut writer, mut reader) = some(2, 256, &[0]);
        writer.put(0, &own(2, 48));
        let channels = writer.channels();
        step_in::next(step_in::At::Copied, move || {
            channels.set(ChannelSet::of([1])).unwrap();
        });
        assert_eq!(heard(&mut reader, 0, 48, 0), [0.0; 48]);
        assert_eq!(writer.channels().held(), ChannelSet::of([1]), "it was done");
    }

    /// One channel of the ring, with what each frame is: only what is the
    /// channel's own is audio.
    #[test]
    fn one_channel_is_read_with_marks_of_its_own() {
        let mut marks = [FrameState::Lost; 48];
        let mut out = [9.0; 48];
        let (mut writer, mut reader) = some(3, 256, &[0]);
        writer.put(0, &own(3, 48));
        reader.read_channel(0, 0, &mut out, &mut marks);
        assert_eq!((out, marks), ([1.0; 48], [FrameState::Audio; 48]));
        // Not held; and one the stream does not have.
        for channel in [1, 7] {
            reader.read_channel(0, channel, &mut out, &mut marks);
            assert_eq!((out, marks), ([0.0; 48], [FrameState::NotHeld; 48]));
        }
        // Its lane goes to channel 1. What it holds is channel 0's, until the
        // writer has begun it.
        writer.channels().set(ChannelSet::of([1])).unwrap();
        for channel in [0, 1] {
            reader.read_channel(0, channel, &mut out, &mut marks);
            assert_eq!((out, marks), ([0.0; 48], [FrameState::NotHeld; 48]));
        }
        writer.put(48, &own(3, 48));
        reader.read_channel(24, 1, &mut out, &mut marks);
        assert_eq!(out[..24], [0.0; 24]);
        assert_eq!(out[24..], [2.0; 24]);
        assert_eq!(marks[..24], [FrameState::NotHeld; 24]);
        assert_eq!(marks[24..], [FrameState::Audio; 24]);
        // It changes hands just as it was copied.
        let channels = writer.channels();
        step_in::next(step_in::At::Copied, move || {
            channels.set(ChannelSet::of([2])).unwrap();
        });
        reader.read_channel(48, 1, &mut out, &mut marks);
        assert_eq!((out, marks), ([0.0; 48], [FrameState::NotHeld; 48]));
        // It changes hands, and is written for the next, just as it was
        // found: the owner is the same before and after, but another's.
        writer.channels().set(ChannelSet::of([1])).unwrap();
        writer.put(96, &own(3, 48));
        step_in::next(step_in::At::LaneFound, move || {
            writer.channels().set(ChannelSet::of([2])).unwrap();
            writer.put(144, &own(3, 48));
        });
        reader.read_channel(144, 1, &mut out, &mut marks);
        assert_eq!((out, marks), ([0.0; 48], [FrameState::NotHeld; 48]));
        // And back to the same channel: another owner all the same.
        let (mut writer, mut reader) = some(3, 256, &[0]);
        writer.channels().set(ChannelSet::of([1])).unwrap();
        writer.put(96, &own(3, 48));
        let channels = writer.channels();
        step_in::next(step_in::At::Copied, move || {
            channels.set(ChannelSet::NONE).unwrap();
            channels.set(ChannelSet::of([1])).unwrap();
        });
        reader.read_channel(96, 1, &mut out, &mut marks);
        assert_eq!((out, marks), ([0.0; 48], [FrameState::NotHeld; 48]));
    }

    #[test]
    fn a_channel_with_a_claim_is_held_whatever_is_used() {
        let (mut writer, mut reader) = some(4, 256, &[0, 1]);
        let channels = writer.channels();
        // One that is used, twice; one that was not.
        let claims = [1, 1, 3].map(|c| channels.claim(c).unwrap());
        assert_eq!(channels.held(), ChannelSet::of([0, 1, 3]));
        writer.put(0, &own(4, 48));
        channels.set(ChannelSet::of([2])).unwrap();
        assert_eq!(channels.held(), ChannelSet::of([1, 2, 3]));
        assert_eq!(heard(&mut reader, 0, 48, 1), [2.0; 48], "not touched");
        let [one, again, three] = claims;
        drop(one);
        assert_eq!(channels.held(), ChannelSet::of([1, 2, 3]));
        drop(again);
        assert_eq!(channels.held(), ChannelSet::of([2, 3]));
        // Used by then: the end of the claim leaves it.
        channels.set(ChannelSet::of([3])).unwrap();
        drop(three);
        assert_eq!(channels.held(), ChannelSet::of([3]));
        // One the stream does not have is nobody's.
        drop(channels.claim(9).unwrap());
        assert_eq!(channels.held(), ChannelSet::of([3]));
    }

    /// How many lanes have memory.
    fn with_memory(channels: &RingChannels) -> usize {
        let lanes = channels.shared.lanes.iter();
        lanes.filter(|lane| lane.words().is_some()).count()
    }

    /// The memory of channels let go of is freed, or goes to those added in
    /// the same call; the ones kept play on, and one that comes back begins
    /// anew.
    #[test]
    fn the_memory_of_channels_let_go_of_is_given_back() {
        let all: Vec<u16> = (0..64).collect();
        let (mut writer, mut reader) = some(64, 256, &all);
        let channels = writer.channels();
        writer.put(0, &own(64, 48));
        assert_eq!(with_memory(&channels), 64);
        assert_eq!(channels.bytes(), 256 * (8 + 64 * 4));
        channels.set(ChannelSet::of([3, 9])).unwrap();
        assert_eq!(with_memory(&channels), 2);
        assert_eq!(channels.bytes(), 256 * (8 + 2 * 4));
        assert_eq!(heard(&mut reader, 0, 48, 3), [4.0; 48]);
        // 9 goes and 12 comes: the same memory, never more.
        channels.set(ChannelSet::of([3, 12])).unwrap();
        assert_eq!(with_memory(&channels), 2);
        assert_eq!(heard(&mut reader, 0, 48, 12), [0.0; 48]);
        channels.set(ChannelSet::of([3, 9, 12])).unwrap();
        writer.put(48, &own(64, 48));
        assert_eq!(heard(&mut reader, 0, 48, 9), [0.0; 48]);
        assert_eq!(heard(&mut reader, 48, 48, 9), [10.0; 48]);
        assert_eq!(heard(&mut reader, 0, 96, 3), [4.0; 96]);
        // The last claim on a channel lets go of its memory as well.
        let claim = channels.claim(40).unwrap();
        channels.set(ChannelSet::NONE).unwrap();
        assert_eq!(with_memory(&channels), 1);
        drop(claim);
        assert_eq!(with_memory(&channels), 0);
        channels.set(ChannelSet::of([3])).unwrap();
        writer.put(96, &own(64, 48));
        assert_eq!(heard(&mut reader, 0, 144, 3)[..96], [0.0; 96]);
        assert_eq!(heard(&mut reader, 96, 48, 3), [4.0; 48]);
    }

    /// A thread is at the lane while its channel is let go of: nothing is
    /// freed under it, nobody waits for it, and the next call frees it.
    #[test]
    fn memory_a_thread_is_at_is_freed_at_the_next_call() {
        let (mut writer, mut reader) = some(2, 256, &[0, 1]);
        let channels = writer.channels();
        writer.put(0, &own(2, 48));
        let asks = channels.clone();
        step_in::next(step_in::At::Copied, move || {
            asks.set(ChannelSet::NONE).unwrap();
            assert_eq!(with_memory(&asks), 1, "the one being read");
        });
        assert_eq!(heard(&mut reader, 0, 48, 0), [0.0; 48]);
        assert_eq!(with_memory(&channels), 1);
        // Reading what it takes frees it too.
        assert_eq!(channels.bytes(), 256 * 8);
        assert_eq!(with_memory(&channels), 0);
        // The same for the writer.
        channels.set(ChannelSet::of([0, 1])).unwrap();
        let asks = channels.clone();
        step_in::next(step_in::At::OwnerSeen, move || {
            asks.set(ChannelSet::of([1])).unwrap();
        });
        writer.put(48, &own(2, 48));
        assert_eq!(heard(&mut reader, 48, 48, 1), [2.0; 48]);
        channels.set(ChannelSet::of([1])).unwrap();
        assert_eq!(with_memory(&channels), 1);
    }

    /// Given back and forth, and freed and made again, while the writer
    /// writes and a reader reads: no channel is ever heard as another.
    #[test]
    fn lanes_change_hands_under_a_writer_and_readers_with_no_scrap_heard() {
        use std::sync::atomic::AtomicBool;
        const SETS: [&[u16]; 7] = [&[0, 1], &[1, 2], &[2], &[2, 0], &[0], &[], &[0, 1, 2]];
        let (mut writer, mut reader) = some(3, 1024, &[0, 1]);
        let channels = writer.channels();
        let done = Arc::new(AtomicBool::new(false));
        let asked = Arc::new(AtomicU64::new(0));
        // What each reader heard of each channel, as it goes.
        let heard: Arc<[[AtomicU64; 3]; 2]> = Arc::default();
        let readers: Vec<_> = (0..2)
            .map(|n| {
                let (mut reader, done) = (reader.clone(), done.clone());
                let all = heard.clone();
                std::thread::spawn(move || {
                    let mut out = [9.0; 3 * 100];
                    while !done.load(ORDER) {
                        let Some(head) = reader.head() else { continue };
                        for behind in [100u32, 400, 900] {
                            reader.read(head.wrapping_sub(behind), &mut out);
                            for frame in out.chunks(3) {
                                for (channel, sample) in frame.iter().enumerate() {
                                    let own = channel as f32 + 1.0;
                                    assert!(
                                        *sample == 0.0 || *sample == own,
                                        "channel {channel} sounds {sample}"
                                    );
                                    if *sample == own {
                                        all[n][channel].fetch_add(1, ORDER);
                                    }
                                }
                            }
                        }
                    }
                })
            })
            .collect();
        let asks = {
            let (channels, done, asked) = (channels.clone(), done.clone(), asked.clone());
            std::thread::spawn(move || {
                while !done.load(ORDER) {
                    for used in SETS {
                        channels.set(ChannelSet::of(used.iter().copied())).unwrap();
                        asked.fetch_add(1, ORDER);
                    }
                    // All three kept for a moment now and then, for a machine
                    // that runs the others only when this thread waits.
                    if asked.load(ORDER).is_multiple_of(7 * 50) {
                        std::thread::sleep(Duration::from_millis(1));
                    }
                }
            })
        };
        let packet = own(3, 48);
        let began = Instant::now();
        let mut at = 0u32;
        // Until the channels have changed hands 100 times, and each reader
        // has heard each, too: on a machine with few cores these threads
        // leave the asking one little, and it may stand still at one set for
        // most of the time.
        let count = |heard: &[AtomicU64; 3]| heard.each_ref().map(|n| n.load(ORDER));
        let each_heard = || heard.iter().all(|one| count(one).iter().all(|n| *n > 0));
        while began.elapsed() < Duration::from_millis(1_500)
            || asked.load(ORDER) <= 100
            || !each_heard()
        {
            if readers.iter().any(|reader| reader.is_finished()) {
                break; // It heard a scrap, and says so below.
            }
            let ran = began.elapsed();
            if ran >= Duration::from_secs(60) {
                // The other threads end too, not to slow the tests after.
                done.store(true, ORDER);
                let heard = heard.each_ref().map(count);
                panic!("{} turns in {ran:?}, heard {heard:?}", asked.load(ORDER));
            }
            // Now and then out of order, and now and then a jump.
            if at & 7 == 3 {
                writer.put(at.wrapping_add(48), &packet);
            }
            writer.put(at, &packet);
            at = at.wrapping_add(if at.is_multiple_of(1_001) { 500 } else { 48 });
        }
        done.store(true, ORDER);
        asks.join().unwrap();
        for reader in readers {
            reader.join().expect("no channel heard as another");
        }
        // The ring they left: each set is heard whole, and nothing else.
        for used in SETS {
            channels.set(ChannelSet::of(used.iter().copied())).unwrap();
            let mut first = at;
            for _ in 0..1024 / 48 {
                writer.put(at, &packet);
                at = at.wrapping_add(48);
            }
            first = first.wrapping_add(48);
            let mut out = [9.0; 3 * 48];
            while first != at {
                reader.read(first, &mut out);
                for frame in out.chunks(3) {
                    for (channel, sample) in (0u16..).zip(frame) {
                        let own = f32::from(channel) + 1.0;
                        let wanted = if used.contains(&channel) { own } else { 0.0 };
                        assert_eq!(*sample, wanted, "channel {channel} of {used:?}");
                    }
                }
                first = first.wrapping_add(48);
            }
        }
    }

    /// The writer is stopped in the middle, as an ordinary thread is by the
    /// real-time ones that read what it writes: they have the set before.
    #[test]
    fn a_writer_stopped_half_way_holds_up_no_reader() {
        for sets in 0..4u64 {
            let snapshot = Snapshot::new([0u64; 3]);
            (1..=sets).for_each(|n| snapshot.write([n, n * 2, n * 3]));
            // The next write, as far as its first word.
            let place = &snapshot.places[((sets + 1) % 2) as usize];
            place[0].store(99, ORDER);
            assert_eq!(snapshot.try_read(), Some([sets, sets * 2, sets * 3]));
            assert_eq!(snapshot.read(), [sets, sets * 2, sets * 3]);
            // It goes on.
            snapshot.write([7, 8, 9]);
            assert_eq!(snapshot.read(), [7, 8, 9]);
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
