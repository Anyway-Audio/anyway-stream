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
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicU8, Ordering};
use std::sync::{Arc, Mutex, PoisonError, TryLockError};
use std::time::{Duration, Instant};

use crate::anchor::{Anchor, MediaAnchor};
use crate::clock::{ClockModel, MediaClock};
use crate::delivery::FrameState;
use crate::receive_session::timed_by_ptp;
use crate::ring::{Claim, RingReader};
use crate::send_session::PacketSource;

/// The rate a tap's stream and a relay's have.
pub const RELAY_RATE: u32 = 48_000;
/// The most channels a relay carries: what a stream is sent with.
pub const MOST_CHANNELS: usize = 8;
/// The least and the greatest shift, in frames: 1 ms, which the packet
/// itself takes, and 500 ms.
pub const SHIFT_FRAMES: std::ops::RangeInclusive<u32> = 48..=24_000;
/// How long past the shift a stream may bring nothing and still be taken to
/// be late, in frames: 100 ms. After that it has stopped, and its ring is
/// not read until something new comes: 24.86 hours on, when the 32-bit
/// timestamps come round, it would hold the right ones again, with the
/// audio of the day before.
const STOPPED_AFTER: i64 = 4_800;
/// How long after a tap was taken its source counts as one that runs, if it
/// has brought something since. Far less than a day, which is when the
/// timestamps in its ring come round.
const RUNS_WITHIN: Duration = Duration::from_secs(1);
/// The ramps at the edges of audio that is not there: 1 ms.
const RAMP: u32 = 48;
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
    /// Keeps the channel in the ring; none for a ring made by a test.
    _claim: Option<Arc<Claim>>,
    anchor: MediaAnchor,
    /// The anchor as last read, for the instant it is being written.
    last: Anchor,
    /// Whether the session began timed by PTP, and what it is timed by now
    /// ([`timed_by_ptp`]).
    began_by_ptp: bool,
    timing: Arc<AtomicU8>,
    channel: u16,
    /// One past the newest frame of the stream when last looked at, and the
    /// relay's frame when that last moved on: `None` until it has, since the
    /// tap was set.
    head: Option<u32>,
    head_moved: Option<i64>,
    /// The same when the tap was taken, and when that was; and whether that
    /// had moved on when the tap was set, so that its source runs.
    taken: Option<u32>,
    taken_at: Instant,
    runs: bool,
    /// The first relay frame it was asked for, and whether it has given
    /// audio since it was set.
    since: Option<i64>,
    begun: bool,
    edge: Edge,
}

/// Softens the edges of missing audio, sample by sample: from the last
/// sample sent down to nothing over 1 ms, and up again over the first
/// millisecond of audio after it. Between them audio is untouched.
#[derive(Clone, Copy)]
struct Edge {
    /// The last sample sent.
    sent: f32,
    /// Where the ramp down began, and how much of it is left.
    from: f32,
    falling: u32,
    /// Frames of audio since some was missing, up to [`RAMP`].
    risen: u32,
}

impl Edge {
    const NONE: Edge = Edge {
        sent: 0.0,
        from: 0.0,
        falling: 0,
        risen: RAMP,
    };

    /// The sample to send for a frame: its audio, or `None`.
    fn shape(&mut self, audio: Option<f32>) -> f32 {
        if audio.is_none() && self.risen > 0 {
            // The first one missing.
            (self.from, self.falling, self.risen) = (self.sent, RAMP, 0);
        }
        self.falling = self.falling.saturating_sub(1);
        let tail = self.from * self.falling as f32 / RAMP as f32;
        self.sent = match audio {
            Some(sample) if self.risen == RAMP => sample,
            Some(sample) => {
                self.risen += 1;
                // The ramp down goes on under it, should it be that soon.
                sample * (self.risen as f32 / RAMP as f32) + tail
            }
            None => tail,
        };
        self.sent
    }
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
        claim: Option<Claim>,
        anchor: MediaAnchor,
        began_by_ptp: bool,
        timing: Arc<AtomicU8>,
        channel: u16,
    ) -> Tap {
        Tap {
            last: anchor.read(),
            taken: ring.head(),
            taken_at: Instant::now(),
            runs: false,
            ring,
            _claim: claim.map(Arc::new),
            anchor,
            began_by_ptp,
            timing,
            channel,
            head: None,
            head_moved: None,
            since: None,
            begun: false,
            edge: Edge::NONE,
        }
    }

    /// For tests of a relay without a session: a tap of a ring written by
    /// hand, timed by PTP.
    #[cfg(any(test, feature = "test-hooks"))]
    #[doc(hidden)]
    pub fn of_ring_for_test(ring: RingReader, anchor: MediaAnchor, channel: u16) -> Tap {
        Tap::new(ring, None, anchor, true, Arc::default(), channel)
    }

    /// Whether `other` is the same channel of the same stream's ring.
    fn same(&self, other: &Tap) -> bool {
        self.channel == other.channel && self.ring.same_ring(&other.ring)
    }

    /// Whether audio missing now is a hole in what it brings, and not the
    /// wait for its first: it has given some, or was given time enough.
    fn is_due(&self, frame: i64, shift: i64) -> bool {
        self.begun
            || self
                .since
                .is_some_and(|since| frame - since >= shift + STOPPED_AFTER)
    }

    /// Goes on after a packet left out: nothing was sent, so nothing is to
    /// be softened.
    fn after_a_hole(&mut self) {
        if self.begun {
            self.edge = Edge::NONE;
        }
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
        self.since.get_or_insert(frame);
        // Looked at again here: a send whose clock is held asks for nothing,
        // and may first come by a day after the tap was set.
        if std::mem::take(&mut self.runs) && self.taken_at.elapsed() < 2 * RUNS_WITHIN {
            self.head_moved = Some(frame);
        }
        let head = self.ring.head();
        if head != self.head {
            (self.head, self.head_moved) = (head, Some(frame));
        }
        // Nothing new for longer than the shift could cover, or not since the
        // tap was set: the stream has stopped, until something new comes.
        let stopped = self
            .head_moved
            .is_none_or(|moved| frame - moved >= shift + STOPPED_AFTER);
        let held = head.is_none()
            || stopped
            || !self.last.playing
            || !timed_by_ptp(self.began_by_ptp, self.timing.load(Ordering::Acquire))
            || self.anchor.asleep(&self.last);
        let from = ((frame - shift) as u32).wrapping_add(self.last.offset);
        let mut samples = [0.0f32; CHUNK];
        let mut states = [FrameState::NotHeld; CHUNK];
        for (n, part) in out.chunks_mut(CHUNK * step).enumerate() {
            let count = part.len().div_ceil(step);
            let (samples, states) = (&mut samples[..count], &mut states[..count]);
            if !held {
                let at = from.wrapping_add((n * CHUNK) as u32);
                self.ring
                    .read_channel(at, usize::from(self.channel), samples, states);
            }
            for ((to, sample), state) in part.iter_mut().step_by(step).zip(samples).zip(states) {
                let audio = (*state == FrameState::Audio).then_some(*sample);
                self.begun |= audio.is_some();
                *to = self.edge.shape(audio);
                *match state {
                    FrameState::Audio => &mut counts.audio,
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
    /// The channel is not kept yet, and there is no memory for it: the text
    /// says why.
    NoRoom(String),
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
            TapError::NoRoom(why) => f.write_str(why),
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
/// since it had one. Each silence begins and ends with a ramp of 1 ms, the
/// first from the last sample sent, the second over the first audio after
/// it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct RelayCounts {
    /// Sent with their audio (but in a packet left out for another
    /// channel's hole: [`RelayControl::leave_out_holes`]).
    pub audio: u64,
    /// Silent: the packet hadn't arrived when it was needed (the shift is
    /// too short, or the stream has just stopped).
    pub late: u64,
    /// Silent: never arrived, though later packets did.
    pub lost: u64,
    /// Silent for another reason: held for its timestamps or a sleep, not
    /// timed by PTP, its channel not kept, no packet yet or none for the shift and 100 ms, or
    /// older than the ring holds.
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
    /// [`RelayControl::leave_out_holes`].
    leave_out: AtomicBool,
}

/// Sends received channels on, each sample stamped with its own time plus a
/// fixed shift: [`relay`].
///
/// [`PacketSource::fill`] allocates and frees nothing and never waits,
/// whatever the other end does.
///
/// Drop it where nothing is timed: at the end of its send, on that send's
/// thread, or on an ordinary one. Its taps go with it, and letting go of
/// one takes a lock that is held while a session makes memory for a channel
/// or frees one's ([`ReceiveSession::use_channels`]), and frees the memory of
/// the tap's own channel if nothing else keeps it, for which it may wait some
/// milliseconds: a thread that still sends something else could wait there.
///
/// [`ReceiveSession::use_channels`]: crate::receive_session::ReceiveSession::use_channels
pub struct RelaySource {
    taps: Taps,
    /// The set changed from, until the other end has room for it.
    before: Option<Taps>,
    shift: i64,
    /// Whether the packet last filled has a hole, and isn't to be sent.
    left_out: bool,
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
        leave_out: AtomicBool::new(false),
    });
    Ok((
        RelaySource {
            taps: (0..channels).map(|_| None).collect(),
            before: None,
            shift: i64::from(shift_frames),
            left_out: false,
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
    ///
    /// **For a change with no gap,** take the new tap the shift and a packet
    /// of its source before it is set, and set it within a second: its
    /// source has then brought something since, and is heard at once. A tap
    /// set right after it was taken is silent until its source brings
    /// something new, a packet time at most while it runs; and one of a
    /// channel its stream did not keep before the tap was taken, for the
    /// whole shift after that (see [`ReceiveSession::tap`]): the old one
    /// fades out, and the new one comes after the silence.
    ///
    /// [`ReceiveSession::tap`]: crate::receive_session::ReceiveSession::tap
    pub fn set(&self, mut taps: Vec<Option<Tap>>) -> Result<(), RelayError> {
        if taps.len() != self.channels {
            return Err(RelayError::Taps {
                given: taps.len(),
                channels: self.channels,
            });
        }
        // What each source has now is what "something new" is measured
        // against: what its ring holds may be from the day before. One that
        // has brought something since its tap was taken, a moment ago, runs.
        for tap in taps.iter_mut().flatten() {
            (tap.head, tap.head_moved) = (tap.ring.head(), None);
            tap.runs = tap.head != tap.taken && tap.taken_at.elapsed() < RUNS_WITHIN;
            (tap.since, tap.begun) = (None, false);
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

    /// Whether a packet in which a source's audio is missing is left out
    /// (its number and time pass, and nothing is sent:
    /// [`SendCounts::left_out`]) instead of sent with silence there. `false`
    /// until changed; takes effect at the next packet.
    ///
    /// For a line that several computers send alike
    /// ([`SendConfig::numbered`]): where one lacks the audio, another's
    /// packet fills the place, which a packet of silence would take. What is
    /// sent is then the sources' own to the bit: no ramp before a hole or
    /// after it. A tap just set is waited for with silence, and fades in,
    /// until its first audio, or for the shift and 100 ms.
    ///
    /// **One channel without audio keeps the whole packet back, the other
    /// channels with it, for as long as it lasts:** also a source that was
    /// switched off. So it is only for while another computer sends the
    /// line too; and a channel whose source nobody has is to be given
    /// `None` ([`RelayControl::set`]), which is silence and never a hole.
    ///
    /// The packets over which routes change are not the same on two
    /// computers, unless they change at the same one.
    ///
    /// [`SendCounts::left_out`]: crate::send_session::SendCounts::left_out
    /// [`SendConfig::numbered`]: crate::send_session::SendConfig::numbered
    pub fn leave_out_holes(&self, leave_out: bool) {
        self.shared.leave_out.store(leave_out, Ordering::Relaxed);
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
    /// timestamps plus the shift. Silence for a stream it does not fit
    /// ([`PacketSource::format`]), as far as that shows here.
    fn fill(&mut self, frame: i64, _: &ClockModel, media: &MediaClock, samples: &mut [f32]) -> i64 {
        let changed = self.exchange();
        self.left_out = false;
        let mut hole = false;
        let step = self.taps.len();
        if media.sample_rate != RELAY_RATE || !samples.len().is_multiple_of(step) {
            samples.fill(0.0);
            return frame;
        }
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
                        (new.head, new.head_moved, new.edge) = (old.head, old.head_moved, old.edge);
                        (new.since, new.begun) = (old.since, old.begun);
                        new.runs = old.runs;
                    }
                    // Before it is read: its first audio may begin in here.
                    let due = new.is_due(frame, self.shift);
                    new.read(frame, self.shift, out, step, &mut counts);
                    let missing = counts.late + counts.lost + counts.not_held > 0;
                    hole |= missing && due;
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
        if hole && self.shared.leave_out.load(Ordering::Relaxed) {
            self.left_out = true;
            self.taps.iter_mut().flatten().for_each(Tap::after_a_hole);
        }
        frame
    }

    fn left_out(&self) -> bool {
        self.left_out
    }

    fn format(&self) -> Option<(u32, u16)> {
        Some((RELAY_RATE, self.taps.len() as u16))
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::AtomicBool;

    use super::*;
    use crate::anchor::AnchorWriter;
    use crate::ring::{ring, ring_of, ChannelSet, RingWriter};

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
        // Something new, the fade in, and on.
        for before in [3, 2, 1] {
            let frame = 1_002_000 - before * PACKET as i64;
            arrive_until(&mut source, (frame + 2 * PACKET as i64) as f64);
            fill(&mut relay, frame, 1);
        }
        let before = control.counts()[0];
        let mut other = 0;
        for n in 0..500 {
            let frame = 1_002_000 + n * PACKET as i64;
            arrive_until(&mut source, (frame + PACKET as i64) as f64);
            let out = fill(&mut relay, frame, 1);
            for (i, got) in out.iter().enumerate() {
                let want = sample(frame + i as i64 - i64::from(shift), 0);
                other += u32::from(*got != want);
            }
        }
        let after = control.counts()[0];
        assert_eq!(total(&after) - total(&before), 500 * PACKET as u64);
        if after.late == before.late {
            assert_eq!(other, 0, "each frame the source's own");
        }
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
            // Needs the packet before the one that has just come. Its own
            // samples but where one is missing (and its ramp down) and in
            // the one after (the ramp up); the first is the fade in.
            let out = fill(&mut relay, (n + 1) * packet, 1);
            let its_own = (0..packet).all(|i| out[i as usize] == sample((n - 1) * packet + i, 0));
            assert_eq!(its_own, ![1, 21, 22, 41, 42, 43].contains(&n), "packet {n}");
            assert_eq!(out.iter().all(|s| *s == 0.0), n == 42, "packet {n}");
        }
        let counts = control.counts()[0];
        assert_eq!((counts.lost, counts.late, counts.not_held), (48, 96, 0));
        assert_eq!(total(&counts), 99 * PACKET as u64);
    }

    /// Left out where a source has a hole, a line is the sources' own to the
    /// bit in every packet sent: no silence, and no ramp on either side.
    #[test]
    fn with_holes_left_out_what_is_sent_is_the_source_bit_for_bit() {
        let packet = PACKET as i64;
        let mut whole = Source::new(1, 5);
        let mut holed = Source::new(1, 77);
        let (mut relay, control) = relay(3, 96).unwrap();
        whole.arrives(0);
        holed.arrives(7);
        control
            .set(vec![Some(whole.tap(0)), Some(holed.tap(0)), None])
            .unwrap();
        control.leave_out_holes(true);
        let mut left_out = Vec::new();
        for n in 1..100i64 {
            // Its packets start 7 frames off the relay's.
            whole.arrives(n * packet);
            if n != 20 && !(40..=42).contains(&n) {
                holed.arrives(n * packet + 7);
            }
            let out = fill(&mut relay, (n + 1) * packet, 3);
            if relay.left_out() {
                left_out.push(n);
                continue;
            }
            if n <= 2 {
                continue; // The fade in, and the first audio of each.
            }
            for (i, row) in out.as_chunks::<3>().0.iter().enumerate() {
                let own = sample((n - 1) * packet + i as i64, 0);
                assert_eq!(*row, [own, own, 0.0], "packet {n}");
            }
        }
        // The packet before a hole ends 7 frames into what is missing.
        assert_eq!(left_out, [21, 22, 41, 42, 43, 44]);

        // Silence again when asked for, from the ramp down on.
        control.leave_out_holes(false);
        fill(&mut relay, 100 * packet, 3);
        assert!(!relay.left_out());
    }

    /// Waiting for a channel's first audio holds nothing back, but one that
    /// never brings any does after 100 ms; and none at all is no hole.
    #[test]
    fn a_new_channel_is_waited_for_with_silence_and_then_is_a_hole() {
        let packet = PACKET as i64;
        let mut whole = Source::new(1, 5);
        let mute = Source::new(1, 9);
        let (mut relay, control) = relay(2, 96).unwrap();
        control.leave_out_holes(true);
        control.set(vec![Some(whole.tap(0)), None]).unwrap();
        let mut sent = |control: &RelayControl, from: i64, count: i64, tap: Option<Tap>| {
            control.set(vec![Some(whole.tap(0)), tap]).unwrap();
            (from..from + count)
                .filter(|n| {
                    whole.arrives(n * packet);
                    fill(&mut relay, (n + 1) * packet, 2);
                    !relay.left_out()
                })
                .count()
        };
        assert_eq!(sent(&control, 1, 50, None), 50);
        assert_eq!(sent(&control, 51, 300, Some(mute.tap(0))), 102);
        // The same tap given again has waited already.
        assert_eq!(sent(&control, 351, 50, Some(mute.tap(0))), 0);
        assert_eq!(sent(&control, 401, 50, None), 50);
    }

    #[test]
    fn a_stream_that_stopped_is_late_for_100_ms_and_then_not_held() {
        let mut source = Source::new(1, 0);
        for frame in (0..4_800).step_by(PACKET) {
            source.arrives(frame);
        }
        let (mut relay, control) = relay(1, 48).unwrap();
        control.set(vec![Some(source.tap(0))]).unwrap();
        source.arrives(4_800);
        for n in 0..1_000 {
            fill(&mut relay, 4_800 + n * PACKET as i64, 1);
        }
        let counts = control.counts()[0];
        assert_eq!((counts.audio, counts.lost), (96, 0));
        assert_eq!(counts.late, 4_752);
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
                // From the first change on: before it the line is silent, and
                // up over the packet after it.
                if n > 6 {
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
        assert_eq!(fill(&mut relay, 576, 1)[47], 0.0, "down over 1 ms");
        assert_eq!(fill(&mut relay, 624, 1), vec![0.0; PACKET]);
        assert_eq!(control.counts()[0].not_held, 96);
        source.offset = 5_000_000;
        source.anchor.reanchor(source.offset);
        for frame in (960..1_920).step_by(PACKET) {
            source.arrives(frame);
        }
        fill(&mut relay, 1_392, 1);
        assert_eq!(fill(&mut relay, 1_440, 1)[7], sample(1_440 + 7 - 96, 0));
        // And one no longer timed by PTP is silent from the next packet.
        let timing: Arc<AtomicU8> = Arc::default();
        let tap = Tap::new(
            source.reader.clone(),
            None,
            source.anchor.reader(),
            true,
            timing.clone(),
            0,
        );
        control.set(vec![Some(tap)]).unwrap();
        assert_eq!(fill(&mut relay, 1_488, 1)[7], sample(1_488 + 7 - 96, 0));
        timing.store(2, Ordering::Release);
        fill(&mut relay, 1_536, 1);
        assert_eq!(fill(&mut relay, 1_584, 1), vec![0.0; PACKET]);
        assert_eq!(control.counts()[0].not_held, 192);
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
        let (mut relay, control) = relay(2, 96).unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let newest = Arc::new(AtomicU64::new(4_800));
        let (stopping, reached) = (stop.clone(), newest.clone());
        let sending = std::thread::spawn(move || {
            let mut packets = 0u64;
            while !stopping.load(Ordering::Relaxed) {
                fill(&mut relay, reached.load(Ordering::Relaxed) as i64, 2);
                packets += 1;
            }
            (relay, packets)
        });
        // The sources go on all the while.
        let go_on = |sources: &mut Vec<Source>, n: usize| {
            let frame = 4_800 + n as i64 * PACKET as i64;
            sources.iter_mut().for_each(|s| s.arrives(frame));
            newest.store(frame as u64, Ordering::Relaxed);
            frame
        };
        for n in 0..100_000usize {
            let tap = |k: usize| Some(sources[(n + k) % 4].tap((n % 2) as u16));
            control.set(vec![tap(0), tap(1)]).unwrap();
            if n % 8 == 0 {
                go_on(&mut sources, n / 8);
            }
        }
        // The last set stands.
        control
            .set(vec![Some(sources[3].tap(1)), Some(sources[2].tap(0))])
            .unwrap();
        std::thread::sleep(std::time::Duration::from_millis(20));
        stop.store(true, Ordering::Relaxed);
        let (mut relay, packets) = sending.join().unwrap();
        assert!(packets > 100, "{packets}");
        for n in 12_500..12_504 {
            let frame = go_on(&mut sources, n);
            let out = fill(&mut relay, frame, 2);
            if n == 12_503 {
                let at = frame - 96;
                assert_eq!((out[0], out[1]), (sample(at, 1), sample(at, 0)));
            }
        }
        assert!(control.counts().iter().all(|c| c.audio > 0));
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

    /// Found by review: 24.86 hours after a stream stopped, the 32-bit
    /// timestamps came round and its last 0.34 s was sent again.
    #[test]
    fn a_stopped_stream_stays_silent_when_the_timestamps_come_round() {
        let mut source = Source::new(1, 77);
        for frame in (0..48_000).step_by(PACKET) {
            source.arrives(frame);
        }
        let (mut relay, control) = relay(1, 384).unwrap();
        control.set(vec![Some(source.tap(0))]).unwrap();
        for frame in (48_000..60_000).step_by(PACKET) {
            fill(&mut relay, frame, 1);
        }
        let round: i64 = 1 << 32;
        let audio = control.counts()[0].audio;
        for frame in (round - 9_600..round + 96_000).step_by(PACKET) {
            assert_eq!(fill(&mut relay, frame, 1), [0.0; PACKET], "at {frame}");
        }
        // Set again meanwhile, as a change of another channel does.
        control.set(vec![Some(source.tap(0))]).unwrap();
        assert_eq!(fill(&mut relay, round + 30_000, 1), [0.0; PACKET]);
        assert_eq!(control.counts()[0].audio, audio);
        // Something new comes: heard again, after its ramp.
        for frame in (round + 96_000..round + 97_000).step_by(PACKET) {
            source.arrives(frame);
        }
        fill(&mut relay, round + 96_480, 1);
        let out = fill(&mut relay, round + 96_528, 1);
        assert_eq!(out[7], sample(round + 96_528 + 7 - 384, 0));
    }

    #[test]
    fn a_stream_of_another_format_gets_silence() {
        let mut source = Source::new(1, 0);
        for frame in (0..9_600).step_by(PACKET) {
            source.arrives(frame);
        }
        let (mut relay, control) = relay(2, 96).unwrap();
        control.set(vec![Some(source.tap(0)), None]).unwrap();
        fill(&mut relay, 480, 2);
        assert_eq!(relay.format(), Some((48_000, 2)));
        let media = MediaClock {
            sample_rate: 96_000,
            offset: 0,
        };
        let mut out = [9.0f32; 96 * 2];
        relay.fill(960, &ClockModel::fixed(0, 0), &media, &mut out);
        assert_eq!(out, [0.0; 96 * 2]);
    }

    /// The steps at a lost packet and at a stop are no greater than a ramp
    /// over 1 ms makes them.
    #[test]
    fn the_edges_of_missing_audio_are_ramps() {
        let tone = |frame: i64| (frame as f32 * 0.05).sin();
        let mut source = Source::new(1, 3);
        let (mut relay, control) = relay(1, 96).unwrap();
        control.set(vec![Some(source.tap(0))]).unwrap();
        let mut out = vec![];
        for n in 0..300i64 {
            // One lost, and a stop at 80; it comes back at 250.
            if n != 50 && !(80..250).contains(&n) {
                let samples: Vec<f32> = (0..48).map(|i| tone(n * 48 + i)).collect();
                source.writer.put((n * 48 + 3) as u32, &samples);
            }
            out.extend(fill(&mut relay, (n + 1) * 48, 1));
        }
        let own = 0.05;
        for (n, pair) in out[480..].windows(2).enumerate() {
            let step = (pair[1] - pair[0]).abs();
            assert!(step <= own + 1.0 / 48.0 + 1e-4, "{step} at {}", n + 480);
        }
        assert!(out[85 * 48..249 * 48].iter().all(|s| *s == 0.0));
    }

    /// A reader at the ring's tail while the writer laps it is never given
    /// another frame's sample as audio.
    #[test]
    fn a_frame_overwritten_while_it_is_read_is_not_called_audio() {
        let (mut writer, mut reader) = ring(1, 64);
        let stop = Arc::new(AtomicBool::new(false));
        let head = Arc::new(AtomicU64::new(0));
        let (stopping, newest) = (stop.clone(), head.clone());
        let writing = std::thread::spawn(move || {
            let mut frame = 0i64;
            while !stopping.load(Ordering::Relaxed) {
                let samples: Vec<f32> = (0..4).map(|i| sample(frame + i, 0)).collect();
                writer.put(frame as u32, &samples);
                frame += 4;
                newest.store(frame as u64, Ordering::Relaxed);
            }
        });
        let (mut audio, mut wrong) = (0u64, 0u64);
        let began = std::time::Instant::now();
        while began.elapsed() < std::time::Duration::from_millis(1_500) {
            let at = head.load(Ordering::Relaxed) as i64 - 60;
            let (mut out, mut marks) = ([0.0; 8], [FrameState::NotYet; 8]);
            if at < 0 {
                continue;
            }
            reader.read_channel(at as u32, 0, &mut out, &mut marks);
            for i in (0..8).filter(|i| marks[*i] == FrameState::Audio) {
                audio += 1;
                wrong += u64::from(out[i] != sample(at + i as i64, 0));
            }
        }
        stop.store(true, Ordering::Relaxed);
        writing.join().unwrap();
        assert_eq!(wrong, 0, "of {audio}");
    }

    /// Found by review: a tap set in the half second in which a day-old
    /// source's timestamps come round played 88 ms of its last audio.
    #[test]
    fn a_new_tap_is_silent_until_its_source_brings_something_new() {
        let mut source = Source::new(1, 77);
        for frame in (0..48_000).step_by(PACKET) {
            source.arrives(frame);
        }
        // Taken while it ran, or a day later: set where the ring's audio has
        // the right timestamps again.
        let mut early = source.tap(0);
        early.taken_at -= RUNS_WITHIN;
        source.arrives(48_000);
        let round: i64 = 1 << 32;
        for tap in [early, source.tap(0)] {
            let (mut relay, control) = relay(1, 384).unwrap();
            control.set(vec![Some(tap)]).unwrap();
            for frame in (round + 40_000..round + 60_000).step_by(PACKET) {
                assert_eq!(fill(&mut relay, frame, 1), [0.0; PACKET], "at {frame}");
            }
            let counts = control.counts()[0];
            assert_eq!((counts.audio, counts.late), (0, 0), "{counts:?}");
        }
        // One that runs is heard from its next packet.
        let (mut relay, control) = relay(1, 48).unwrap();
        control.set(vec![Some(source.tap(0))]).unwrap();
        source.arrives(48_048);
        fill(&mut relay, 48_096, 1);
        source.arrives(48_096);
        assert_eq!(fill(&mut relay, 48_144, 1)[7], sample(48_103, 0));
    }

    /// A send whose clock is held asks for nothing: a tap set while its source ran, and first read a
    /// day later, when the ring's audio has the right timestamps again, is silent.
    #[test]
    fn a_tap_first_read_a_day_after_it_was_set_is_silent() {
        let mut source = Source::new(1, 77);
        for frame in (0..48_000).step_by(PACKET) {
            source.arrives(frame);
        }
        let tap = source.tap(0);
        source.arrives(48_000);
        let (mut relay, control) = relay(1, 384).unwrap();
        control.set(vec![Some(tap)]).unwrap();
        {
            let mut exchange = control.shared.exchange.lock().unwrap();
            let tap = exchange.next.as_mut().unwrap()[0].as_mut().unwrap();
            assert!(tap.runs);
            tap.taken_at -= 2 * RUNS_WITHIN;
        }
        let round: i64 = 1 << 32;
        for frame in (round + 40_000..round + 60_000).step_by(PACKET) {
            assert_eq!(fill(&mut relay, frame, 1), [0.0; PACKET], "at {frame}");
        }
        assert_eq!(control.counts()[0].audio, 0);
    }

    /// The same channel set again, with a tap taken before its source stopped, does not make that
    /// source one that runs: it was found stopped, and nothing new has come.
    #[test]
    fn a_stopped_source_set_again_is_still_stopped() {
        let mut source = Source::new(1, 77);
        let (mut relay, control) = relay(1, 384).unwrap();
        control.set(vec![Some(source.tap(0))]).unwrap();
        for frame in (0..48_000).step_by(PACKET) {
            source.arrives(frame);
            fill(&mut relay, frame + 48, 1);
        }
        let again = source.tap(0);
        source.arrives(48_000);
        for frame in (48_048..60_000).step_by(PACKET) {
            fill(&mut relay, frame, 1);
        }
        let before = control.counts()[0];
        control.set(vec![Some(again)]).unwrap();
        for frame in (60_000..61_920).step_by(PACKET) {
            assert_eq!(fill(&mut relay, frame, 1), [0.0; PACKET], "at {frame}");
        }
        let after = control.counts()[0];
        assert_eq!(after.late, before.late, "stopped, not late");
        assert_eq!(after.not_held, before.not_held + 1_920);
    }

    /// A change between two sources that run, both at one level, is not heard: the new tap was taken
    /// the shift and a packet before it is set, so all it is to give is there. For source packets of
    /// 0.125, 1 and 4 ms, wherever between two of them the change comes.
    #[test]
    fn a_change_to_a_source_that_runs_has_no_dip() {
        const SHIFT: i64 = 384;
        for length in [6i64, 48, 192] {
            for phase in (0..192).step_by(6) {
                let mut sources = [Source::new(1, 7), Source::new(1, 70_000)];
                let (mut relay, control) = relay(1, SHIFT as u32).unwrap();
                control.set(vec![Some(sources[0].tap(0))]).unwrap();
                let mut arrived = 0;
                let mut go_on = |sources: &mut [Source; 2], until: i64| {
                    while arrived + length <= until {
                        for s in sources.iter_mut() {
                            let at = (arrived as u32).wrapping_add(s.offset);
                            s.writer.put(at, &vec![0.5; length as usize]);
                        }
                        arrived += length;
                    }
                };
                let mut taken = None;
                for n in 1..200 {
                    let frame = n * PACKET as i64;
                    go_on(&mut sources, frame + phase);
                    match n {
                        80 => taken = Some(sources[1].tap(0)),
                        100 => control.set(vec![taken.take()]).unwrap(),
                        _ => {}
                    }
                    let out = fill(&mut relay, frame, 1);
                    if n > 20 {
                        let least = out.iter().copied().fold(1.0, f32::min);
                        assert!(
                            least > 0.499,
                            "packets of {length}, {phase} frames on, packet {n}: {least}"
                        );
                    }
                }
            }
        }
    }

    /// One buffer goes back and forth between two channels while the writer
    /// writes both, and a tap of the first is sent on all the while, with
    /// nothing to keep its channel: the second is never heard in it. (A
    /// session's tap keeps its channel, so this cannot come to it.)
    #[test]
    fn a_buffer_given_to_another_channel_never_sounds_in_a_tap() {
        let (mut writer, reader) = ring_of(2, 1_024, ChannelSet::of([0])).unwrap();
        let channels = writer.channels();
        let anchor = AnchorWriter::new(0);
        let (mut relay, control) = relay(1, 96).unwrap();
        let tap = Tap::of_ring_for_test(reader, anchor.reader(), 0);
        control.set(vec![Some(tap)]).unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let newest = Arc::new(AtomicU64::new(0));
        let (stopping, reached) = (stop.clone(), newest.clone());
        let writing = std::thread::spawn(move || {
            // The first is 0.5 throughout, the second -1.
            let packet = [0.5f32, -1.0].repeat(PACKET);
            let mut frame = 0u64;
            while !stopping.load(Ordering::Relaxed) {
                writer.put(frame as u32, &packet);
                frame += PACKET as u64;
                reached.store(frame, Ordering::Relaxed);
                std::hint::spin_loop();
            }
        });
        let changes = Arc::new(AtomicU64::new(0));
        let (stopping, changed) = (stop.clone(), changes.clone());
        let changing = std::thread::spawn(move || {
            while !stopping.load(Ordering::Relaxed) {
                for channel in [1, 0] {
                    channels.set(ChannelSet::of([channel])).unwrap();
                    changed.fetch_add(1, Ordering::Relaxed);
                    std::thread::yield_now();
                }
            }
        });
        let began = std::time::Instant::now();
        let mut packets = 0u64;
        // For 3 s, and on a busy machine until there was enough to judge.
        let enough = || {
            let counts = control.counts()[0];
            let changes = changes.load(Ordering::Relaxed);
            changes > 200 && counts.audio > 0 && counts.not_held > 0
        };
        while began.elapsed() < std::time::Duration::from_secs(3) || !enough() {
            assert!(began.elapsed() < std::time::Duration::from_secs(120));
            let frame = newest.load(Ordering::Relaxed) as i64;
            let out = fill(&mut relay, frame, 1);
            // Its own, silence, or a ramp between them.
            let wrong = out.iter().find(|s| !(0.0..=0.5).contains(*s));
            assert_eq!(wrong, None, "in packet {packets}");
            packets += 1;
        }
        stop.store(true, Ordering::Relaxed);
        writing.join().unwrap();
        changing.join().unwrap();
        let (changes, counts) = (changes.load(Ordering::Relaxed), control.counts()[0]);
        eprintln!("{packets} packets, {changes} changes of hands: {counts:?}");
    }
}
