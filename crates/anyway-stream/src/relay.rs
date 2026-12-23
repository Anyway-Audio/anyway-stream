// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! Sending on what is received: channels of streams being received, as the
//! audio of a stream sent, each sample a fixed time later.
//!
//! A receiver that takes streams from one address only (a Dante device in
//! AES67 mode, once it is subscribed) hears another source when a line it
//! is subscribed to carries that source instead. [`ReceiveSession::tap`]
//! gives a channel of a stream being received; [`relay`] makes the
//! [`RelaySource`] a [`SendSession`] sends, and the [`RelayControl`] that
//! says which taps it carries.
//!
//! Both streams are timed by one PTP leader, so nothing is converted: a
//! sample leaves with the bits it came with, and with its own timestamp
//! plus the shift. Whether the two streams do have one leader is the
//! caller's to know; a stream not timed by PTP is refused, and silent if it
//! stops being so.
//!
//! The shift has to cover what the received packets take: a source whose
//! packets come 3 ms after their timestamps needs a shift of 3 ms, wherever
//! its packets start ([`RelayCounts::late`] says when it was too short).
//!
//! [`ReceiveSession::tap`]: crate::receive_session::ReceiveSession::tap
//! [`SendSession`]: crate::send_session::SendSession

use std::fmt;
use std::sync::atomic::{AtomicU64, AtomicU8, Ordering};
use std::sync::{Arc, Mutex, PoisonError, TryLockError};

use crate::anchor::{Anchor, MediaAnchor};
use crate::clock::{ClockModel, MediaClock};
use crate::delivery::FrameState;
use crate::receive_session::timed_by_ptp;
use crate::ring::RingReader;
use crate::send_session::PacketSource;

/// The rate a tap's stream and a relay's have.
pub const RELAY_RATE: u32 = 48_000;
/// The most channels a relay carries: what a stream is sent with.
pub const MOST_CHANNELS: usize = 8;
/// The least and the greatest shift, in frames: 1 ms, which the packet
/// itself takes, and 500 ms.
pub const SHIFT_FRAMES: std::ops::RangeInclusive<u32> = 48..=24_000;
/// How long a stream may bring nothing and still be taken to be late, in
/// frames: 100 ms. After that it has stopped.
const STOPPED_AFTER: i64 = 4_800;
/// Frames read at a time, into room on the stack.
const CHUNK: usize = 48;

/// One channel of a stream being received, for a relay to send on:
/// [`ReceiveSession::tap`]. It outlives its session safely, and is silent
/// then.
///
/// [`ReceiveSession::tap`]: crate::receive_session::ReceiveSession::tap
#[derive(Clone)]
pub struct Tap {
    ring: RingReader,
    anchor: MediaAnchor,
    /// The anchor as last read, for the instant it is being written.
    last: Anchor,
    /// Whether the session began timed by PTP, and what it is timed by now
    /// ([`timed_by_ptp`]).
    began_by_ptp: bool,
    timing: Arc<AtomicU8>,
    channel: u16,
    /// One past the newest frame of the stream when last looked at, and the
    /// relay's frame when that last moved on.
    head: Option<u32>,
    head_moved: i64,
}

impl fmt::Debug for Tap {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Tap")
            .field("channel", &self.channel)
            .finish_non_exhaustive()
    }
}

impl Tap {
    pub(crate) fn new(
        ring: RingReader,
        anchor: MediaAnchor,
        began_by_ptp: bool,
        timing: Arc<AtomicU8>,
        channel: u16,
    ) -> Tap {
        Tap {
            last: anchor.read(),
            ring,
            anchor,
            began_by_ptp,
            timing,
            channel,
            head: None,
            head_moved: 0,
        }
    }

    /// For tests of a relay without a session: a tap of a ring written by
    /// hand, timed by PTP.
    #[cfg(any(test, feature = "test-hooks"))]
    #[doc(hidden)]
    pub fn of_ring_for_test(ring: RingReader, anchor: MediaAnchor, channel: u16) -> Tap {
        Tap::new(ring, anchor, true, Arc::default(), channel)
    }

    /// Whether `other` is the same channel of the same stream's ring.
    fn same(&self, other: &Tap) -> bool {
        self.channel == other.channel && self.ring.same_ring(&other.ring)
    }

    /// Fills `out`, samples `step` apart, with the source's frames whose
    /// timestamps are those of relay frame `frame` less `shift`; adds what
    /// each frame was to `counts`.
    fn read(
        &mut self,
        frame: i64,
        shift: i64,
        out: &mut [f32],
        step: usize,
        counts: &mut RelayCounts,
    ) {
        if let Some(now) = self.anchor.try_read() {
            self.last = now;
        }
        let frames = out.len().div_ceil(step);
        let head = self.ring.head();
        if head != self.head || self.head.is_none() {
            (self.head, self.head_moved) = (head, frame);
        }
        let held = !self.last.playing
            || !timed_by_ptp(self.began_by_ptp, self.timing.load(Ordering::Acquire))
            || self.anchor.asleep(&self.last);
        if held || head.is_none() {
            out.iter_mut().step_by(step).for_each(|s| *s = 0.0);
            counts.not_held += frames as u64;
            return;
        }
        // Nothing for a while: the stream has stopped, and no shift would
        // have covered it.
        let stopped = frame - self.head_moved >= STOPPED_AFTER;
        let from = ((frame - shift) as u32).wrapping_add(self.last.offset);
        let mut samples = [0.0f32; CHUNK];
        let mut states = [FrameState::NotYet; CHUNK];
        for (n, part) in out.chunks_mut(CHUNK * step).enumerate() {
            let count = part.len().div_ceil(step);
            let at = from.wrapping_add((n * CHUNK) as u32);
            let (samples, states) = (&mut samples[..count], &mut states[..count]);
            self.ring
                .read_channel(at, usize::from(self.channel), samples, states);
            for ((to, sample), state) in part.iter_mut().step_by(step).zip(samples).zip(states) {
                *to = *sample;
                *match state {
                    FrameState::Audio => &mut counts.audio,
                    FrameState::NotYet if stopped => &mut counts.not_held,
                    FrameState::NotYet => &mut counts.late,
                    FrameState::Lost => &mut counts.lost,
                    FrameState::NotHeld => &mut counts.not_held,
                } += 1;
            }
        }
    }
}

/// Why a channel cannot be tapped.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum TapError {
    /// The stream has no such channel (channels are counted from 0).
    NoChannel {
        /// The channel asked for.
        asked: u16,
        /// How many the stream has.
        channels: u16,
    },
    /// The stream is at this rate, not 48 kHz.
    Rate(u32),
    /// The stream is not timed by PTP now, so its timestamps cannot be
    /// compared with those of a stream sent.
    NotPtp,
}

impl fmt::Display for TapError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            TapError::NoChannel { asked, channels } => write!(
                f,
                "the stream has {channels} channels, and channel {} was asked for",
                u32::from(*asked) + 1
            ),
            TapError::Rate(rate) => write!(
                f,
                "the stream is at {rate} Hz: only one at {RELAY_RATE} Hz can be sent on"
            ),
            TapError::NotPtp => {
                f.write_str("the stream is not timed by PTP, so it cannot be sent on in time")
            }
        }
    }
}

impl std::error::Error for TapError {}

/// Why a relay is refused.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum RelayError {
    /// Not 1 to [`MOST_CHANNELS`] channels.
    Channels(usize),
    /// A shift outside [`SHIFT_FRAMES`].
    Shift(u32),
    /// As many taps as the relay has channels are given, some of them
    /// `None`.
    Taps {
        /// How many were given.
        given: usize,
        /// The relay's channels.
        channels: usize,
    },
}

impl fmt::Display for RelayError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            RelayError::Channels(channels) => write!(
                f,
                "a relay has 1 to {MOST_CHANNELS} channels, not {channels}"
            ),
            RelayError::Shift(frames) => write!(
                f,
                "a relay's shift is {} to {} frames, not {frames}",
                SHIFT_FRAMES.start(),
                SHIFT_FRAMES.end()
            ),
            RelayError::Taps { given, channels } => write!(
                f,
                "{given} taps were given for a relay of {channels} channels: give one for each, \
                 or none for a silent one"
            ),
        }
    }
}

impl std::error::Error for RelayError {}

/// What a relay's channel has sent since the start, in frames. Counted only
/// while the channel has a tap, so the four together are the frames sent
/// since it had one.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct RelayCounts {
    /// Sent with their audio.
    pub audio: u64,
    /// Silent: the packet hadn't arrived when it was needed (the shift is
    /// too short, or the stream has just stopped).
    pub late: u64,
    /// Silent: never arrived, though later packets did.
    pub lost: u64,
    /// Silent for another reason: held for its timestamps or a sleep, not
    /// timed by PTP, no packet yet or none for 100 ms, or older than the
    /// ring holds.
    pub not_held: u64,
}

/// One set of taps, a channel each.
type Taps = Vec<Option<Tap>>;

/// What the two ends hand each other. The lock is only ever held to move a
/// pointer, and the send thread only tries it.
#[derive(Default)]
struct Exchange {
    /// The set to change to.
    next: Option<Taps>,
    /// The set changed from, for the other end to free.
    old: Option<Taps>,
}

struct Shared {
    exchange: Mutex<Exchange>,
    /// audio, late, lost, not held; one set a channel.
    counts: Vec<[AtomicU64; 4]>,
}

/// Sends received channels on, each sample stamped with its own time plus a
/// fixed shift: [`relay`].
///
/// [`PacketSource::fill`] allocates and frees nothing and never waits,
/// whatever the other end does.
pub struct RelaySource {
    taps: Taps,
    /// The set changed from, until the other end has room for it.
    before: Option<Taps>,
    shift: i64,
    shared: Arc<Shared>,
}

/// The other end of a [`RelaySource`], for the thread that changes routes.
pub struct RelayControl {
    channels: usize,
    shared: Arc<Shared>,
}

impl fmt::Debug for RelaySource {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RelaySource")
            .field("taps", &self.taps)
            .field("shift", &self.shift)
            .finish_non_exhaustive()
    }
}

impl fmt::Debug for RelayControl {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RelayControl")
            .field("counts", &self.counts())
            .finish_non_exhaustive()
    }
}

/// A relay of `channels` channels (1 to 8), all silent at first, for a
/// stream at 48 kHz: what a tapped stream has at a timestamp leaves with
/// that timestamp and `shift_frames` (48 to 24,000), each counted from its
/// own stream's media clock offset.
pub fn relay(
    channels: usize,
    shift_frames: u32,
) -> Result<(RelaySource, RelayControl), RelayError> {
    if !(1..=MOST_CHANNELS).contains(&channels) {
        return Err(RelayError::Channels(channels));
    }
    if !SHIFT_FRAMES.contains(&shift_frames) {
        return Err(RelayError::Shift(shift_frames));
    }
    let shared = Arc::new(Shared {
        exchange: Mutex::default(),
        counts: (0..channels).map(|_| Default::default()).collect(),
    });
    Ok((
        RelaySource {
            taps: (0..channels).map(|_| None).collect(),
            before: None,
            shift: i64::from(shift_frames),
            shared: shared.clone(),
        },
        RelayControl { channels, shared },
    ))
}

impl RelayControl {
    /// What each channel carries from now on; a channel with none is
    /// silent. Takes effect whole, at a packet boundary: at the next
    /// packet, or the one after when the send thread comes by in this very
    /// moment. A channel whose tap changes goes from the old to the new
    /// over that packet; one whose tap does not is untouched, bit for bit.
    ///
    /// The taps replaced are freed here (at the next call, those just
    /// replaced), never on the send thread.
    pub fn set(&self, taps: Vec<Option<Tap>>) -> Result<(), RelayError> {
        if taps.len() != self.channels {
            return Err(RelayError::Taps {
                given: taps.len(),
                channels: self.channels,
            });
        }
        let freed = {
            let mut exchange = self
                .shared
                .exchange
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            (exchange.old.take(), exchange.next.replace(taps))
        };
        // With the lock let go: freeing a ring can take a while.
        drop(freed);
        Ok(())
    }

    /// Frees the taps last replaced, if the send thread is done with them;
    /// [`RelayControl::set`] does so too, at the next change.
    pub fn collect(&self) {
        let old = self
            .shared
            .exchange
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .old
            .take();
        drop(old);
    }

    /// Counts since the start, for each channel. Never waits.
    pub fn counts(&self) -> Vec<RelayCounts> {
        self.shared
            .counts
            .iter()
            .map(|c| {
                let [audio, late, lost, not_held] =
                    [0, 1, 2, 3].map(|k| c[k].load(Ordering::Relaxed));
                RelayCounts {
                    audio,
                    late,
                    lost,
                    not_held,
                }
            })
            .collect()
    }
}

/// Turns `out` (samples `step` apart), as the new tap filled it, into the
/// straight fade over its length from what `old` had there. `None` is
/// silence, either way.
fn fade_from(old: Option<&mut Tap>, frame: i64, shift: i64, out: &mut [f32], step: usize) {
    let frames = out.len().div_ceil(step);
    let mut old = old;
    let mut before = [0.0f32; CHUNK];
    for (n, part) in out.chunks_mut(CHUNK * step).enumerate() {
        let done = n * CHUNK;
        let before = &mut before[..part.len().div_ceil(step)];
        if let Some(old) = old.as_deref_mut() {
            // Counted by the tap that takes over.
            let mut uncounted = RelayCounts::default();
            old.read(frame + done as i64, shift, before, 1, &mut uncounted);
        }
        for (i, (to, was)) in part.iter_mut().step_by(step).zip(before).enumerate() {
            let share = (done + i + 1) as f32 / frames as f32;
            *to = *was * (1.0 - share) + *to * share;
        }
    }
}

impl RelaySource {
    /// Takes the set to change to, if there is one and the other end is not
    /// at it now, and hands back the one that was changed from last. True
    /// when it changed: the set before is then `self.before`.
    fn exchange(&mut self) -> bool {
        let mut exchange = match self.shared.exchange.try_lock() {
            Ok(exchange) => exchange,
            Err(TryLockError::Poisoned(poisoned)) => poisoned.into_inner(),
            Err(TryLockError::WouldBlock) => return false,
        };
        if exchange.old.is_none() {
            exchange.old = self.before.take();
        }
        // Room for the set changed from: always so when a new one is given,
        // as that frees the old one under the same lock.
        if self.before.is_some() {
            return false;
        }
        match exchange.next.take() {
            Some(next) => {
                self.before = Some(std::mem::replace(&mut self.taps, next));
                true
            }
            None => false,
        }
    }
}

impl PacketSource for RelaySource {
    /// The packet from media frame `frame`, and `frame`: the audio's own
    /// timestamps plus the shift.
    fn fill(&mut self, frame: i64, _: &ClockModel, _: &MediaClock, samples: &mut [f32]) -> i64 {
        let changed = self.exchange();
        let step = self.taps.len();
        for channel in 0..step.min(samples.len()) {
            let out = &mut samples[channel..];
            let new = &mut self.taps[channel];
            let old = match (changed, &mut self.before) {
                (true, Some(before)) => before[channel].as_mut(),
                _ => None,
            };
            let stays = match (&new, &old) {
                (Some(new), Some(old)) => new.same(old),
                (None, None) => true,
                _ => false,
            };
            let mut counts = RelayCounts::default();
            match new {
                Some(new) => {
                    if let (true, Some(old)) = (stays, &old) {
                        (new.head, new.head_moved) = (old.head, old.head_moved);
                    }
                    new.read(frame, self.shift, out, step, &mut counts);
                }
                None => out.iter_mut().step_by(step).for_each(|s| *s = 0.0),
            }
            if changed && !stays {
                fade_from(old, frame, self.shift, out, step);
            }
            let counts = [counts.audio, counts.late, counts.lost, counts.not_held];
            for (to, n) in self.shared.counts[channel].iter().zip(counts) {
                to.fetch_add(n, Ordering::Relaxed);
            }
        }
        frame
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::AtomicBool;

    use super::*;
    use crate::anchor::AnchorWriter;
    use crate::ring::{ring, RingWriter};

    const MEDIA: MediaClock = MediaClock {
        sample_rate: RELAY_RATE,
        offset: 0,
    };
    const PACKET: usize = 48;

    /// A stream received, written by hand: what its sender sent at each of
    /// its own media frames, stamped with an offset of its own.
    struct Source {
        writer: RingWriter,
        anchor: AnchorWriter,
        reader: RingReader,
        channels: usize,
        offset: u32,
    }

    /// The sample of a source's media frame and channel: 24-bit values that
    /// repeat only after a long prime number of frames, and never zero.
    fn sample(frame: i64, channel: usize) -> f32 {
        let n = (frame.rem_euclid(1_000_003) * 8 + channel as i64 + 1) as f32;
        n / 8_388_608.0
    }

    impl Source {
        fn new(channels: usize, offset: u32) -> Source {
            let (writer, reader) = ring(channels, 16_384);
            Source {
                writer,
                anchor: AnchorWriter::new(offset),
                reader,
                channels,
                offset,
            }
        }

        /// The packet from media frame `frame` arrives.
        fn arrives(&mut self, frame: i64) {
            let samples: Vec<f32> = (0..PACKET * self.channels)
                .map(|n| sample(frame + (n / self.channels) as i64, n % self.channels))
                .collect();
            let at = (frame as u32).wrapping_add(self.offset);
            self.writer.put(at, &samples);
        }

        /// The packet from media frame `frame` arrives, every sample `level`.
        fn arrives_at_level(&mut self, frame: i64, level: f32) {
            let at = (frame as u32).wrapping_add(self.offset);
            self.writer.put(at, &vec![level; PACKET * self.channels]);
        }

        fn tap(&self, channel: u16) -> Tap {
            Tap::of_ring_for_test(self.reader.clone(), self.anchor.reader(), channel)
        }
    }

    fn fill(relay: &mut RelaySource, frame: i64, channels: usize) -> Vec<f32> {
        let mut out = vec![9.0f32; PACKET * channels];
        let model = ClockModel::fixed(0, 0);
        assert_eq!(relay.fill(frame, &model, &MEDIA, &mut out), frame);
        out
    }

    fn total(c: &RelayCounts) -> u64 {
        c.audio + c.late + c.lost + c.not_held
    }

    #[test]
    fn a_relayed_channel_is_the_source_bit_for_bit_a_fixed_shift_later() {
        // The source's 32-bit timestamps wrap on the way, and its offset is
        // not the relay's (0).
        const SHIFT: u32 = 384;
        const PACKETS: i64 = 200_000;
        let begins: i64 = (1 << 32) - PACKETS * PACKET as i64 / 2;
        let mut source = Source::new(3, 0x89ab_cdef);
        let (mut relay, control) = relay(2, SHIFT).unwrap();
        control.set(vec![Some(source.tap(2)), None]).unwrap();
        for n in 0..16 {
            source.arrives(begins + n * PACKET as i64);
        }
        // Past the fade from nothing, which the first packet is.
        let first = begins + 8 * PACKET as i64;
        fill(&mut relay, first, 2);
        for n in 1..PACKETS {
            let frame = first + n * PACKET as i64;
            source.arrives(frame + 7 * PACKET as i64);
            let out = fill(&mut relay, frame, 2);
            for (i, row) in out.as_chunks::<2>().0.iter().enumerate() {
                let want = sample(frame + i as i64 - i64::from(SHIFT), 2);
                assert_eq!(row[0].to_bits(), want.to_bits(), "packet {n}, frame {i}");
                assert_eq!(row[1], 0.0);
            }
        }
        let counts = control.counts();
        assert_eq!(counts[0].audio, PACKETS as u64 * PACKET as u64);
        assert_eq!(total(&counts[0]), counts[0].audio);
        assert_eq!(counts[1], RelayCounts::default(), "nothing to carry");
    }

    /// As it is on a network: the packet from media frame `s` arrives `late`
    /// frames after it, and a relay's packet is filled when its last frame
    /// is due. The frames sent without audio, for source packets that start
    /// `phase` frames off the relay's, at a shift of `shift`.
    fn missing(shift: u32, late: f64, phase: i64) -> RelayCounts {
        let mut source = Source::new(1, 77);
        let (mut relay, control) = relay(1, shift).unwrap();
        let begins = 1_000_000 + phase;
        let mut next = begins;
        let mut arrive_until = |source: &mut Source, now: f64| {
            while next as f64 + late <= now {
                source.arrives(next);
                next += PACKET as i64;
            }
        };
        arrive_until(&mut source, 1_002_000.0);
        control.set(vec![Some(source.tap(0))]).unwrap();
        fill(&mut relay, 1_002_000 - PACKET as i64, 1);
        let before = control.counts()[0];
        for n in 0..500 {
            let frame = 1_002_000 + n * PACKET as i64;
            arrive_until(&mut source, (frame + PACKET as i64) as f64);
            let out = fill(&mut relay, frame, 1);
            for (i, got) in out.iter().enumerate() {
                let want = sample(frame + i as i64 - i64::from(shift), 0);
                assert!(*got == want || *got == 0.0, "never another frame's");
            }
        }
        let after = control.counts()[0];
        assert_eq!(total(&after) - total(&before), 500 * PACKET as u64);
        RelayCounts {
            audio: after.audio - before.audio,
            late: after.late - before.late,
            lost: after.lost - before.lost,
            not_held: after.not_held - before.not_held,
        }
    }

    #[test]
    fn packets_need_not_line_up() {
        for phase in 1..PACKET as i64 {
            let counts = missing(480, 60.0, phase);
            assert_eq!(counts.audio, 500 * PACKET as u64, "{phase} frames off");
        }
    }

    #[test]
    fn the_least_shift() {
        // A source whose packets come 3.0 ms after their timestamps, at a
        // shift of 3 ms: nothing is lost wherever its packets start.
        for phase in 0..PACKET as i64 {
            let counts = missing(144, 3.0 * 48.0, phase);
            assert_eq!(counts.late, 0, "{phase} frames off");
        }
        // At 3.1 ms, some starts lose audio, and it is counted as late.
        let worst = (0..PACKET as i64)
            .map(|phase| missing(144, 3.1 * 48.0, phase))
            .max_by_key(|c| c.late)
            .unwrap();
        assert!(worst.late > 0, "{worst:?}");
        assert_eq!((worst.lost, worst.not_held), (0, 0));
    }

    #[test]
    fn a_packet_later_than_the_shift_is_silent_and_counted_late_a_lost_one_lost() {
        let packet = PACKET as i64;
        let mut source = Source::new(1, 5);
        let (mut relay, control) = relay(1, 96).unwrap();
        source.arrives(0);
        control.set(vec![Some(source.tap(0))]).unwrap();
        for n in 1..100i64 {
            match n {
                // Never comes.
                20 => {}
                // Nothing comes, and then all of it at once.
                40..=42 => {}
                43 => (40..=43).for_each(|k| source.arrives(k * packet)),
                _ => source.arrives(n * packet),
            }
            // Needs the packet before the one that has just come.
            let out = fill(&mut relay, (n + 1) * packet, 1);
            let silent = out.iter().all(|s| *s == 0.0);
            assert_eq!(silent, [21, 41, 42].contains(&n), "packet {n}");
        }
        let counts = control.counts()[0];
        assert_eq!((counts.lost, counts.late, counts.not_held), (48, 96, 0));
        assert_eq!(total(&counts), 99 * PACKET as u64);
    }

    #[test]
    fn a_stream_that_stopped_is_late_for_100_ms_and_then_not_held() {
        let mut source = Source::new(1, 0);
        for frame in (0..4_800).step_by(PACKET) {
            source.arrives(frame);
        }
        let (mut relay, control) = relay(1, 48).unwrap();
        control.set(vec![Some(source.tap(0))]).unwrap();
        for n in 0..1_000 {
            fill(&mut relay, 4_800 + n * PACKET as i64, 1);
        }
        let counts = control.counts()[0];
        assert_eq!((counts.audio, counts.lost), (48, 0));
        assert!((4_700..=4_800).contains(&counts.late), "{counts:?}");
        assert_eq!(total(&counts), 48_000);
        // And before the first packet, it is not late either.
        let empty = Source::new(1, 0);
        control.set(vec![Some(empty.tap(0))]).unwrap();
        fill(&mut relay, 60_000, 1);
        let after = control.counts()[0];
        assert_eq!(after.not_held - counts.not_held, 48);
    }

    #[test]
    fn changing_one_channel_leaves_the_others_untouched() {
        let mut steady = Source::new(2, 1_000);
        let (mut up, mut down) = (Source::new(1, 9), Source::new(1, 99));
        let (mut relay, control) = relay(3, 96).unwrap();
        let mut last = 0.0f32;
        let mut carried = 0;
        for n in 0..400i64 {
            let frame = n * PACKET as i64;
            steady.arrives(frame);
            up.arrives_at_level(frame, 0.5);
            down.arrives_at_level(frame, -0.5);
            // Up, down, nothing and back, every ten packets.
            if n % 10 == 5 {
                let changing = match n / 10 % 3 {
                    0 => Some(up.tap(0)),
                    1 => Some(down.tap(0)),
                    _ => None,
                };
                let taps = vec![Some(steady.tap(1)), changing, Some(steady.tap(0))];
                control.set(taps).unwrap();
            }
            let sent = frame - PACKET as i64;
            for (i, row) in fill(&mut relay, sent, 3)
                .as_chunks::<3>()
                .0
                .iter()
                .enumerate()
            {
                // From the first change on: before it the line is silent.
                if n > 5 {
                    let at = sent + i as i64 - 96;
                    assert_eq!(row[0], sample(at, 1), "packet {n}");
                    assert_eq!(row[2], sample(at, 0), "packet {n}");
                    carried += 1;
                }
                // One straight fade a packet: at most the whole way, from
                // 0.5 to -0.5, in 48 steps.
                let step = (row[1] - last).abs();
                assert!(step <= 1.0 / 48.0 + 1e-6, "packet {n}, frame {i}: {step}");
                last = row[1];
            }
        }
        assert!(carried > 18_000);
    }

    #[test]
    fn a_reanchored_source_is_followed_at_the_next_packet_and_a_held_one_is_silent() {
        let mut source = Source::new(1, 100);
        let (mut relay, control) = relay(1, 96).unwrap();
        control.set(vec![Some(source.tap(0))]).unwrap();
        for frame in (0..960).step_by(PACKET) {
            source.arrives(frame);
        }
        fill(&mut relay, 480, 1);
        assert_eq!(fill(&mut relay, 528, 1)[7], sample(528 + 7 - 96, 0));
        // The sender comes back with another offset.
        source.anchor.hold(100);
        assert_eq!(fill(&mut relay, 576, 1), vec![0.0; PACKET]);
        assert_eq!(control.counts()[0].not_held, 48);
        source.offset = 5_000_000;
        source.anchor.reanchor(source.offset);
        for frame in (960..1_920).step_by(PACKET) {
            source.arrives(frame);
        }
        assert_eq!(fill(&mut relay, 1_440, 1)[7], sample(1_440 + 7 - 96, 0));
        // And one no longer timed by PTP is silent from the next packet.
        let timing: Arc<AtomicU8> = Arc::default();
        let tap = Tap::new(
            source.reader.clone(),
            source.anchor.reader(),
            true,
            timing.clone(),
            0,
        );
        control.set(vec![Some(tap)]).unwrap();
        assert_eq!(fill(&mut relay, 1_488, 1)[7], sample(1_488 + 7 - 96, 0));
        timing.store(2, Ordering::Release);
        assert_eq!(fill(&mut relay, 1_536, 1), vec![0.0; PACKET]);
        assert_eq!(control.counts()[0].not_held, 96);
    }

    #[test]
    fn a_tap_of_a_stopped_session_is_silence() {
        let mut source = Source::new(1, 0);
        for frame in (0..960).step_by(PACKET) {
            source.arrives(frame);
        }
        let (mut relay, control) = relay(1, 96).unwrap();
        control.set(vec![Some(source.tap(0))]).unwrap();
        drop(source);
        for n in 0..200 {
            let out = fill(&mut relay, 1_056 + n * PACKET as i64, 1);
            assert_eq!(out, vec![0.0; PACKET], "packet {n}");
        }
    }

    #[test]
    fn setting_routes_never_blocks_the_send_thread() {
        let mut sources: Vec<Source> = (0..4).map(|n| Source::new(2, n * 1_000)).collect();
        for source in &mut sources {
            for frame in (0..9_600).step_by(PACKET) {
                source.arrives(frame);
            }
        }
        let (mut relay, control) = relay(2, 96).unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let stopping = stop.clone();
        let sending = std::thread::spawn(move || {
            let mut packets = 0u64;
            while !stopping.load(Ordering::Relaxed) {
                fill(&mut relay, 4_800, 2);
                packets += 1;
            }
            (relay, packets)
        });
        for n in 0..100_000usize {
            let tap = |k: usize| Some(sources[(n + k) % 4].tap((n % 2) as u16));
            control.set(vec![tap(0), tap(1)]).unwrap();
        }
        // The last set stands.
        control
            .set(vec![Some(sources[3].tap(1)), Some(sources[2].tap(0))])
            .unwrap();
        std::thread::sleep(std::time::Duration::from_millis(20));
        stop.store(true, Ordering::Relaxed);
        let (mut relay, packets) = sending.join().unwrap();
        assert!(packets > 100, "{packets}");
        fill(&mut relay, 4_800, 2);
        let out = fill(&mut relay, 4_800, 2);
        assert_eq!((out[0], out[1]), (sample(4_704, 1), sample(4_704, 0)));
        for counts in control.counts() {
            assert_eq!(total(&counts), counts.audio, "{counts:?}");
        }
    }

    /// The taps changed from are let go of, by the end that changes routes.
    #[test]
    fn the_taps_replaced_are_freed_at_the_next_changes() {
        let sources: Vec<Source> = (0..5).map(|_| Source::new(1, 0)).collect();
        let (mut relay, control) = relay(1, 96).unwrap();
        for source in &sources {
            control.set(vec![Some(source.tap(0))]).unwrap();
            fill(&mut relay, 480, 1);
            fill(&mut relay, 528, 1);
        }
        control.collect();
        let held = |s: &Source| s.reader.readers();
        // The source's own reader and writer, and the relay's last tap.
        let least = held(&sources[0]);
        for (n, source) in sources.iter().enumerate() {
            let more = held(source) - least;
            assert_eq!(more, usize::from(n == 4), "source {n}");
        }
    }

    #[test]
    fn what_cannot_be_is_refused_in_words() {
        assert_eq!(relay(0, 96).unwrap_err(), RelayError::Channels(0));
        assert_eq!(relay(9, 96).unwrap_err(), RelayError::Channels(9));
        assert_eq!(relay(2, 47).unwrap_err(), RelayError::Shift(47));
        assert_eq!(relay(2, 24_001).unwrap_err(), RelayError::Shift(24_001));
        let (_, control) = relay(2, 24_000).unwrap();
        let refused = control.set(vec![None]).unwrap_err();
        assert_eq!(
            refused,
            RelayError::Taps {
                given: 1,
                channels: 2
            }
        );
        assert!(refused.to_string().contains("1 taps") && refused.to_string().contains("2 ch"));
        let no = TapError::NoChannel {
            asked: 2,
            channels: 2,
        };
        assert_eq!(
            no.to_string(),
            "the stream has 2 channels, and channel 3 was asked for"
        );
    }
}
