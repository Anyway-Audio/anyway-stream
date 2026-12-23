// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! What a playout handed to the sound card: every frame counted once, as
//! audio or as silence, and every run of silence logged with when it
//! started, how long it lasted and why.
//!
//! The counting is done by [`crate::playout::Playout`] at the point where
//! it produces each output frame, at the device's rate, so it does not
//! depend on the size of the blocks the card asks for or on how far ahead
//! the resampler reads. An output frame is silence when the stream frame
//! it is made from (the whole frame at or just before its fractional read
//! position) was not in the ring when the block was made: not received
//! yet, lost, or older than the ring holds. The frames either side of a
//! lost run that are faded (1 ms each way) are audio, and so are frames the
//! resampler made partly from silence just beyond them.
//!
//! The numbers are written by the audio thread into a [`DeliveryLog`]
//! without a lock, an allocation or a system call, and read from any other
//! thread: [`DeliveryLog::counts`] for the totals and the run under way,
//! a [`RunCursor`] for the runs as they end. The log keeps the last
//! [`RUN_LOG_CAPACITY`] runs; a reader that falls further behind is told
//! how many it missed, and the writer never waits for it.
//!
//! # Counting dropouts
//!
//! - Count from the totals, [`DeliveryLog::counts`]: they miss no run
//!   that has ended. [`DeliveryCounts::long_runs`] and `long_run_frames`
//!   are the ended runs of silence of at least
//!   [`DeliveryCounts::long_run_threshold`] device frames (20 ms at the
//!   device's rate unless the host chose otherwise with
//!   [`crate::playout::Playout::with_long_run_threshold`]), start-up
//!   silence left out; [`DeliveryCounts::silent_frames_for`] splits the
//!   ended silence by cause. A run counts there when it ends: a dropout
//!   still under way is only in [`DeliveryCounts::open`].
//! - Read the log, through a [`RunCursor`], for when and why: each run's
//!   start (device frame, local time, RTP timestamp), length and
//!   [`SilenceCause`]. It keeps 64 runs, so poll it at least every 250 ms
//!   to see every run under heavy loss (50% packet loss is about 254 runs a
//!   second); [`RunCursor::missed`] says how many were overwritten unread,
//!   and the totals still count them.
//! - A run's `missing_frames` were not there when it ended; some may come
//!   later. [`DeliveryCounts::arrived_late_frames`] counts, in stream
//!   frames, those that came after they were played, whenever they came:
//!   silence played = never came + `arrived_late_frames`, exactly when the
//!   device's rate is the stream's, and within 1 stream frame per run
//!   when it differs (a run's `media_frames` is from the first stream
//!   frame read to one past the last, and the read grid can step over a
//!   frame at either end).
//! - [`SilenceCause::SenderRestart`] is silence around a sender's restart;
//!   the receiver's side of the story, lock-free, is
//!   [`crate::receiver::ReceiveCounts`] (loss, lateness, restarts, the
//!   old stream's stragglers).

use std::fmt;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use crate::ring::Snapshot;

const ORDER: Ordering = Ordering::SeqCst;

/// What a stream frame was when a playout read it.
#[non_exhaustive]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FrameState {
    /// Received: it played as sent (which may itself be silence).
    Audio,
    /// Not received yet: at or past the newest frame received, or nothing
    /// received at all.
    NotYet,
    /// Behind the newest frame received, and never received: its packet
    /// was lost, or is still to come out of order.
    Lost,
    /// Older than the ring holds, or from before the first frame received.
    NotHeld,
}

/// Why a run of silence was played, as known when it ended.
#[non_exhaustive]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SilenceCause {
    /// Nothing had been played yet: the card was being learned, there was
    /// no clock yet, or the stream had not begun. Every playout starts with
    /// one of these unless its first frame is audio.
    ///
    /// Its length can read short of the silence heard by up to one block
    /// plus 47 frames (half the resampler's reach, less one): 86 ms at
    /// 4096-frame blocks at 48 kHz.
    NotStarted,
    /// Audio that was not there when it was played: when the run ended,
    /// at least one of its stream frames had not been received. It may
    /// never come (lost) or still come late, after the run has ended; that
    /// is counted in [`DeliveryCounts::arrived_late_frames`], and the run
    /// is not changed.
    Missing,
    /// Audio known to have come after its time: when the run ended, every
    /// one of its stream frames that the ring still held had been
    /// received, after it was played.
    Late,
    /// The playout jumped while silent (the clock or the stream stepped,
    /// or the link offset was raised), so which stream frames the run
    /// covered is not one range.
    Resync,
    /// The sender restarted while silent, or the run began where the
    /// stream before a restart ended: a new SSRC, new sequence numbers, or
    /// timestamps that jumped (see [`crate::receiver::ReceiveCounts`]).
    SenderRestart,
    /// The run was still going when the playout stopped (its feed was
    /// removed): the stream had stopped, or had not come back yet.
    Stopped,
    /// The stream's timestamps did not agree with its description (a
    /// sender that restarted on a new media clock offset), and playback
    /// was held, not reading the stream, while its description was read
    /// again (see [`crate::anchor`]). A run of this begins when the hold
    /// does and ends when it is let go, whatever ran before and after.
    AwaitingDescription,
    /// The machine slept, and playback was held, not reading the stream,
    /// from when that was noticed until the stream's timestamps were
    /// checked again against the clock after it (see [`crate::anchor`] and
    /// [`crate::sleep`]). The audio sent meanwhile was never received; it
    /// is not counted as lost.
    Sleep,
    /// The network interface the stream is received on went away (its
    /// address no longer the machine's: an adapter unplugged, say), and
    /// playback was held, not reading the stream, until it came back and
    /// the stream's group was joined again (see [`crate::link`]). The
    /// audio sent meanwhile was never received; it is not counted as lost.
    InterfaceAway,
}

const CAUSES: usize = 9;

impl SilenceCause {
    /// Every cause, in the order of their numbers in the log.
    pub const ALL: [SilenceCause; CAUSES] = [
        SilenceCause::NotStarted,
        SilenceCause::Missing,
        SilenceCause::Late,
        SilenceCause::Resync,
        SilenceCause::SenderRestart,
        SilenceCause::Stopped,
        SilenceCause::AwaitingDescription,
        SilenceCause::Sleep,
        SilenceCause::InterfaceAway,
    ];

    fn index(self) -> usize {
        match self {
            SilenceCause::NotStarted => 0,
            SilenceCause::Missing => 1,
            SilenceCause::Late => 2,
            SilenceCause::Resync => 3,
            SilenceCause::SenderRestart => 4,
            SilenceCause::Stopped => 5,
            SilenceCause::AwaitingDescription => 6,
            SilenceCause::Sleep => 7,
            SilenceCause::InterfaceAway => 8,
        }
    }

    fn from_index(index: u64) -> SilenceCause {
        Self::ALL
            .get(index as usize)
            .copied()
            .unwrap_or(SilenceCause::Missing)
    }
}

impl fmt::Display for SilenceCause {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            SilenceCause::NotStarted => "not started",
            SilenceCause::Missing => "packets missing",
            SilenceCause::Late => "packets late",
            SilenceCause::Resync => "playout jumped",
            SilenceCause::SenderRestart => "sender restarted",
            SilenceCause::Stopped => "stopped",
            SilenceCause::AwaitingDescription => "waiting for the stream's description",
            SilenceCause::Sleep => "the machine slept",
            SilenceCause::InterfaceAway => "the network interface was away",
        })
    }
}

/// One run of silence played, once it has ended.
#[non_exhaustive]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SilenceRun {
    /// Its place among the runs this playout has played: 0, 1, 2, ... with
    /// none skipped, so a gap in what a reader gets is runs it missed.
    pub index: u64,
    /// Device frames the playout had produced before the run's first
    /// frame: where in the card's output it began.
    pub start_frame: u64,
    /// Its length, in device frames.
    pub frames: u64,
    /// The local time ([`crate::net::local_now_ns`]'s clock) at which its
    /// first frame was due at the converter, when the playout was told
    /// (see [`crate::playout::Playout::render_timed`]).
    pub start_local_ns: Option<i64>,
    /// The stream's RTP timestamp of the frame that should have played
    /// first: `None` when nothing was being read from the stream then (the
    /// card being learned, no clock).
    pub media_start: Option<u32>,
    /// Stream frames from `media_start` to one past the last frame played
    /// as silence; 0 when that is not one range (the run jumped, or began
    /// before the stream was read).
    pub media_frames: u32,
    /// Of those stream frames, how many the ring held received when the
    /// run ended: known to have come after they were played.
    pub late_frames: u32,
    /// The rest of those stream frames: not in the ring when the run ended,
    /// because they had not come yet (they may still come, late), never
    /// will, or are older than the ring holds (for a run longer than the
    /// ring, the oldest frames of it, whether or not they came late).
    /// `late_frames + missing_frames == media_frames`. A run is written
    /// once and never changed: what comes after it ended is counted in
    /// [`DeliveryCounts::arrived_late_frames`].
    pub missing_frames: u32,
    /// Why the run was silent, as far as the log could tell.
    pub cause: SilenceCause,
}

/// A run of silence still being played.
#[non_exhaustive]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OpenSilence {
    /// As [`SilenceRun::start_frame`].
    pub start_frame: u64,
    /// Device frames played as silence in it so far.
    pub frames: u64,
    /// As [`SilenceRun::start_local_ns`].
    pub start_local_ns: Option<i64>,
    /// As [`SilenceRun::media_start`].
    pub media_start: Option<u32>,
    /// Whether it is [`SilenceCause::AwaitingDescription`]: playback held.
    pub waiting: bool,
    /// Whether it is [`SilenceCause::Sleep`]: playback held after the
    /// machine slept.
    pub asleep: bool,
    /// Whether it is [`SilenceCause::InterfaceAway`]: playback held while
    /// the network interface was away.
    pub away: bool,
}

/// Everything a playout has handed to the card, counted once per device
/// frame. `audio_frames + silent_frames == delivered_frames`.
#[non_exhaustive]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct DeliveryCounts {
    /// Device frames produced.
    pub delivered_frames: u64,
    /// Of those, frames made from received audio.
    pub audio_frames: u64,
    /// Of those, frames played as silence: the runs ended so far and the
    /// one under way.
    pub silent_frames: u64,
    /// Runs of silence ended so far: the index the next one will have.
    pub runs: u64,
    /// The run of silence under way, if one is.
    pub open: Option<OpenSilence>,
    /// Stream frames (at the stream's rate, not the device's) played as
    /// silence whose packets came afterwards: counted by the receiver as
    /// each such packet is stored (its
    /// [`crate::receiver::ReceiveCounts::late_frames`]), whether the run
    /// had ended by then or not, and read here each block. Of the stream
    /// frames of the ended runs that cover one range (`media_frames`),
    /// those never received are the rest: `Σ media_frames -
    /// arrived_late_frames`, give or take the runs still open, exactly
    /// when the device's rate is the stream's and within 1 stream frame
    /// per run when it differs.
    ///
    /// The receiver counts for its ring, so with two playouts reading one
    /// ring this is what the one further ahead played as silence (see
    /// [`crate::ring::RingReader::mark_played`]).
    pub arrived_late_frames: u64,
    /// Ended runs at least [`DeliveryCounts::long_run_threshold`] device
    /// frames long, of any cause but [`SilenceCause::NotStarted`]: the
    /// dropouts a listener would call one. Counted as each run ends, so
    /// no ended run is missed however many the log has overwritten; a
    /// dropout still under way is only in [`DeliveryCounts::open`] until
    /// it ends.
    pub long_runs: u64,
    /// Device frames in those runs.
    pub long_run_frames: u64,
    /// The length, in device frames, from which a run counts in
    /// `long_runs`: fixed when the log is made (see
    /// [`DeliveryLog::long_run_threshold`]).
    pub long_run_threshold: u64,
    by_cause: [u64; CAUSES],
}

impl DeliveryCounts {
    /// Device frames in the ended runs of this cause.
    pub fn silent_frames_for(&self, cause: SilenceCause) -> u64 {
        self.by_cause[cause.index()]
    }
}

/// How many ended runs the log keeps for readers.
pub const RUN_LOG_CAPACITY: usize = 64;

const NONE: u64 = u64::MAX;
const COUNT_WORDS: usize = 12 + CAUSES;
const RUN_WORDS: usize = 8;

fn local_word(ns: Option<i64>) -> u64 {
    ns.unwrap_or(i64::MIN) as u64
}

fn local_from(word: u64) -> Option<i64> {
    Some(word as i64).filter(|ns| *ns != i64::MIN)
}

fn media_word(media: Option<u32>) -> u64 {
    media.map_or(NONE, u64::from)
}

fn media_from(word: u64) -> Option<u32> {
    (word != NONE).then_some(word as u32)
}

impl SilenceRun {
    fn words(&self) -> [u64; RUN_WORDS] {
        [
            self.index,
            self.start_frame,
            self.frames,
            local_word(self.start_local_ns),
            media_word(self.media_start),
            self.media_frames as u64,
            self.late_frames as u64 | (self.missing_frames as u64) << 32,
            self.cause.index() as u64,
        ]
    }

    fn from_words(words: [u64; RUN_WORDS]) -> SilenceRun {
        SilenceRun {
            index: words[0],
            start_frame: words[1],
            frames: words[2],
            start_local_ns: local_from(words[3]),
            media_start: media_from(words[4]),
            media_frames: words[5] as u32,
            late_frames: words[6] as u32,
            missing_frames: (words[6] >> 32) as u32,
            cause: SilenceCause::from_index(words[7]),
        }
    }
}

/// Where one playout's counts and runs are published: written by the
/// playout on the audio thread, read by anyone. Get it from
/// [`crate::playout::Playout::delivery`].
pub struct DeliveryLog {
    counts: Snapshot<COUNT_WORDS>,
    slots: Box<[Snapshot<RUN_WORDS>]>,
    /// Runs written so far.
    written: AtomicU64,
    long_threshold: u64,
}

impl Default for DeliveryLog {
    fn default() -> Self {
        DeliveryLog::new()
    }
}

impl fmt::Debug for DeliveryLog {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DeliveryLog")
            .field("runs_written", &self.runs_written())
            .finish_non_exhaustive()
    }
}

/// What [`DeliveryLog::run`] found.
#[non_exhaustive]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RunLookup {
    /// That run has not ended yet.
    NotYet,
    /// That run was overwritten by later ones before it was read.
    Gone,
    /// The run, as it was written.
    Found(SilenceRun),
}

impl DeliveryLog {
    /// An empty log whose long runs are those of 960 frames or more (20 ms
    /// at 48 kHz). Allocates; a playout makes its own when it is made, with
    /// the threshold it is given (see
    /// [`crate::playout::Playout::with_long_run_threshold`]).
    pub fn new() -> Self {
        DeliveryLog::with_threshold(960)
    }

    fn with_threshold(long_threshold: u64) -> Self {
        let mut counts = [0; COUNT_WORDS];
        counts[4] = NONE;
        DeliveryLog {
            counts: Snapshot::new(counts),
            slots: (0..RUN_LOG_CAPACITY)
                .map(|_| Snapshot::new([NONE; RUN_WORDS]))
                .collect(),
            written: AtomicU64::new(0),
            long_threshold,
        }
    }

    /// The length, in device frames, from which an ended run counts in
    /// [`DeliveryCounts::long_runs`].
    pub fn long_run_threshold(&self) -> u64 {
        self.long_threshold
    }

    /// The counts as of the end of the last block, read as one set. Waits
    /// out a block being published: it loops, yielding, until the audio
    /// thread is done, which on a thread of higher priority than the audio
    /// thread's can take as long as the audio thread is kept from running.
    /// Never call it on a real-time thread; use
    /// [`DeliveryLog::try_counts`] there.
    pub fn counts(&self) -> DeliveryCounts {
        self.decode(self.counts.read())
    }

    /// [`DeliveryLog::counts`], or `None` if a block is being published
    /// this instant. Never waits.
    pub fn try_counts(&self) -> Option<DeliveryCounts> {
        self.counts.try_read().map(|words| self.decode(words))
    }

    fn decode(&self, words: [u64; COUNT_WORDS]) -> DeliveryCounts {
        let open = (words[4] != NONE).then(|| OpenSilence {
            start_frame: words[4],
            frames: words[5],
            start_local_ns: local_from(words[7]),
            media_start: media_from(words[6]),
            waiting: words[11 + CAUSES] == Held::Waiting as u64,
            asleep: words[11 + CAUSES] == Held::Asleep as u64,
            away: words[11 + CAUSES] == Held::Away as u64,
        });
        let mut by_cause = [0; CAUSES];
        by_cause.copy_from_slice(&words[11..11 + CAUSES]);
        DeliveryCounts {
            delivered_frames: words[0],
            audio_frames: words[1],
            silent_frames: words[2],
            runs: words[3],
            open,
            arrived_late_frames: words[8],
            long_runs: words[9],
            long_run_frames: words[10],
            long_run_threshold: self.long_threshold,
            by_cause,
        }
    }

    /// Runs ended and written so far.
    pub fn runs_written(&self) -> u64 {
        self.written.load(ORDER)
    }

    /// The run with this index. Never waits.
    pub fn run(&self, index: u64) -> RunLookup {
        if index >= self.written.load(ORDER) {
            return RunLookup::NotYet;
        }
        let slot = &self.slots[(index % RUN_LOG_CAPACITY as u64) as usize];
        match slot.try_read() {
            Some(words) if words[0] == index => RunLookup::Found(SilenceRun::from_words(words)),
            // Being overwritten, or overwritten, by a later run.
            _ => RunLookup::Gone,
        }
    }

    /// A reader of the runs from the first this playout played.
    pub fn cursor(self: &Arc<Self>) -> RunCursor {
        RunCursor {
            log: self.clone(),
            next: 0,
            missed: 0,
        }
    }

    fn push(&self, run: &SilenceRun) {
        let slot = &self.slots[(run.index % RUN_LOG_CAPACITY as u64) as usize];
        slot.write(run.words());
        self.written.store(run.index + 1, ORDER);
    }
}

/// Reads a playout's runs of silence in order, each once. Any number of
/// cursors may read one log, each at its own pace.
#[derive(Clone)]
pub struct RunCursor {
    log: Arc<DeliveryLog>,
    next: u64,
    missed: u64,
}

impl RunCursor {
    /// The next run not yet read, if one has ended. Runs overwritten
    /// before they were read are skipped and counted in
    /// [`RunCursor::missed`]. Never waits.
    pub fn next_run(&mut self) -> Option<SilenceRun> {
        loop {
            match self.log.run(self.next) {
                RunLookup::Found(run) => {
                    self.next += 1;
                    return Some(run);
                }
                RunLookup::Gone => {
                    // The oldest a reader can still hope for.
                    let written = self.log.runs_written();
                    let oldest = written
                        .saturating_sub(RUN_LOG_CAPACITY as u64)
                        .max(self.next + 1);
                    self.missed += oldest - self.next;
                    self.next = oldest;
                }
                RunLookup::NotYet => return None,
            }
        }
    }

    /// Runs this cursor skipped because they were overwritten first.
    pub fn missed(&self) -> u64 {
        self.missed
    }

    /// The index of the next run it will give.
    pub fn next_index(&self) -> u64 {
        self.next
    }
}

/// The run of silence a playout is in.
#[derive(Debug, Clone, Copy)]
struct Open {
    start_frame: u64,
    frames: u64,
    start_local_ns: Option<i64>,
    /// The first stream frame played as silence and one past the last.
    media: Option<(u32, u32)>,
    /// The source's restart count when it began.
    restarts_at_start: u64,
    /// Whether the playout jumped, or stopped reading the stream, in it.
    jumped: bool,
    /// Whether any audio had been played before it.
    after_audio: bool,
    /// The stream frame the last audio before it was read from.
    read_before: Option<u32>,
    /// Whether it is playback held (see [`Accountant::waiting`] and
    /// [`Accountant::asleep`]), and why.
    held: Held,
}

/// Why a run of silence is playback held, if it is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Held {
    No = 0,
    Waiting = 1,
    Asleep = 2,
    Away = 3,
}

/// The counting a playout does, frame by frame. Lives on the audio
/// thread: nothing here allocates, locks or calls the system.
pub(crate) struct Accountant {
    log: Arc<DeliveryLog>,
    delivered: u64,
    audio: u64,
    silent: u64,
    runs: u64,
    by_cause: [u64; CAUSES],
    open: Option<Open>,
    played_audio: bool,
    /// The source's restarts as last read, and the count as of the last
    /// run put down to a restart.
    restarts: (u64, Option<u32>),
    attributed: u64,
    long_runs: u64,
    long_run_frames: u64,
    /// The stream frame the last audio frame was read from.
    last_audio: Option<u32>,
    /// The source's count of frames that came after they were played.
    arrived_late: u64,
}

impl Accountant {
    /// Counting runs of `long_run_threshold` device frames or more apart.
    pub(crate) fn new(long_run_threshold: u64) -> Self {
        Accountant {
            log: Arc::new(DeliveryLog::with_threshold(long_run_threshold)),
            long_runs: 0,
            long_run_frames: 0,
            delivered: 0,
            audio: 0,
            silent: 0,
            runs: 0,
            by_cause: [0; CAUSES],
            open: None,
            played_audio: false,
            restarts: (0, None),
            attributed: 0,
            last_audio: None,
            arrived_late: 0,
        }
    }

    pub(crate) fn log(&self) -> Arc<DeliveryLog> {
        self.log.clone()
    }

    pub(crate) fn set_restarts(&mut self, restarts: (u64, Option<u32>)) {
        self.restarts = restarts;
    }

    pub(crate) fn set_arrived_late(&mut self, frames: u64) {
        self.arrived_late = frames;
    }

    /// The playout jumped instead of reading on.
    pub(crate) fn jumped(&mut self) {
        if let Some(open) = &mut self.open {
            open.jumped = true;
        }
    }

    /// The stream frames the run under way covers, if they are one range.
    pub(crate) fn open_range(&self) -> Option<(u32, u32)> {
        self.open
            .filter(|open| !open.jumped)
            .and_then(|open| open.media)
    }

    /// Tests only: the run under way began `frames` stream frames earlier
    /// than it did, so that hours of silence need not be played.
    #[cfg(test)]
    pub(crate) fn began_earlier(&mut self, frames: u32) {
        let open = self.open.as_mut().expect("a run under way");
        assert!(!open.jumped, "a run that jumped is not looked at");
        let (from, _) = open.media.as_mut().expect("read from the stream");
        *from = from.wrapping_sub(frames);
    }

    /// `frames` device frames played as silence, the first at `local_ns`,
    /// read from stream frame `media` (`None`: not read from the stream).
    pub(crate) fn silent(&mut self, frames: u64, media: Option<u32>, local_ns: Option<i64>) {
        self.silence(frames, media, local_ns, Held::No);
    }

    /// `frames` device frames of silence played while playback was held,
    /// the stream not read: a run of their own
    /// ([`SilenceCause::AwaitingDescription`]), ending the run before if
    /// it was another, and ended by the next frame that is not one of them.
    pub(crate) fn waiting(&mut self, frames: u64, local_ns: Option<i64>) {
        self.silence(frames, None, local_ns, Held::Waiting);
    }

    /// As [`Accountant::waiting`], held because the machine slept
    /// ([`SilenceCause::Sleep`]).
    pub(crate) fn asleep(&mut self, frames: u64, local_ns: Option<i64>) {
        self.silence(frames, None, local_ns, Held::Asleep);
    }

    /// As [`Accountant::waiting`], held while the network interface was
    /// away ([`SilenceCause::InterfaceAway`]).
    pub(crate) fn away(&mut self, frames: u64, local_ns: Option<i64>) {
        self.silence(frames, None, local_ns, Held::Away);
    }

    fn silence(&mut self, frames: u64, media: Option<u32>, local_ns: Option<i64>, held: Held) {
        if frames == 0 {
            return;
        }
        if self.open.is_some_and(|open| open.held != held) {
            self.close(None, false);
        }
        match &mut self.open {
            None => {
                self.open = Some(Open {
                    start_frame: self.delivered,
                    frames,
                    start_local_ns: local_ns,
                    media: media.map(|at| (at, at.wrapping_add(1))),
                    restarts_at_start: self.restarts.0,
                    jumped: false,
                    after_audio: self.played_audio,
                    read_before: self.last_audio,
                    held,
                });
            }
            Some(open) => {
                open.frames += frames;
                match (&mut open.media, media) {
                    // Read on: a frame repeated (the card's rate higher
                    // than the stream's) or one skipped (lower) is still
                    // one range.
                    (Some((_, end)), Some(at)) => {
                        if at.wrapping_sub(*end) as i32 >= 0 {
                            *end = at.wrapping_add(1);
                        }
                    }
                    (Some(_), None) => open.jumped = true,
                    (None, _) => {}
                }
            }
        }
        self.delivered += frames;
        self.silent += frames;
    }

    /// One device frame of audio, read from stream frame `media`.
    /// `arrivals` is what the source holds of [`Accountant::open_range`] as
    /// (received, never received), if a run is ending.
    pub(crate) fn audio(&mut self, media: u32, arrivals: Option<(u32, u32)>) {
        self.close(arrivals, false);
        self.delivered += 1;
        self.audio += 1;
        self.played_audio = true;
        self.last_audio = Some(media);
    }

    /// The stream frame last played as audio.
    #[cfg(test)]
    pub(crate) fn last_audio(&self) -> Option<u32> {
        self.last_audio
    }

    /// [`Accountant::audio`] for `frames` in a row, the last of them made
    /// from stream frame `last`: the same counts, in one step. Only with no
    /// silence under way: false, with nothing counted, if one is.
    pub(crate) fn audio_run(&mut self, frames: u64, last: u32) -> bool {
        if self.in_silence() {
            return false;
        }
        self.delivered += frames;
        self.audio += frames;
        self.played_audio = true;
        self.last_audio = Some(last);
        true
    }

    /// Whether a run of silence is under way.
    pub(crate) fn in_silence(&self) -> bool {
        self.open.is_some()
    }

    /// Ends the run under way as [`SilenceCause::Stopped`].
    pub(crate) fn stop(&mut self) {
        self.close(None, true);
    }

    fn close(&mut self, arrivals: Option<(u32, u32)>, stopped: bool) {
        let Some(open) = self.open.take() else {
            return;
        };
        let (restarts, ended_at) = self.restarts;
        let media_start = open.media.map(|(first, _)| first);
        // A restart not yet put down to a run, where the old stream ended
        // within the run's first read step: after the last frame read as
        // audio, at or before the first read as silence. The read grid
        // steps over frames when the card's rate is below the stream's.
        let began_where_it_ended = match (media_start, ended_at) {
            (Some(start), Some(ended)) => {
                start.wrapping_sub(ended) as i32 >= 0
                    && open
                        .read_before
                        .map_or(start == ended, |last| ended.wrapping_sub(last) as i32 > 0)
            }
            _ => false,
        };
        let restarted = restarts != open.restarts_at_start
            || (restarts != self.attributed && began_where_it_ended);
        let media_frames = match open.media {
            Some((first, end)) if !open.jumped => end.wrapping_sub(first),
            _ => 0,
        };
        let (received, missing) = arrivals.unwrap_or((0, 0));
        let late = received.min(media_frames);
        let missing_frames = media_frames - late;
        let cause = if stopped {
            SilenceCause::Stopped
        } else if open.held == Held::Waiting {
            SilenceCause::AwaitingDescription
        } else if open.held == Held::Asleep {
            SilenceCause::Sleep
        } else if open.held == Held::Away {
            SilenceCause::InterfaceAway
        } else if restarted {
            SilenceCause::SenderRestart
        } else if !open.after_audio {
            SilenceCause::NotStarted
        } else if open.jumped {
            SilenceCause::Resync
        } else if missing == 0 && late > 0 {
            SilenceCause::Late
        } else {
            SilenceCause::Missing
        };
        if restarted && open.held == Held::No {
            self.attributed = restarts;
        }
        let run = SilenceRun {
            index: self.runs,
            start_frame: open.start_frame,
            frames: open.frames,
            start_local_ns: open.start_local_ns,
            media_start,
            media_frames,
            late_frames: late,
            missing_frames,
            cause,
        };
        self.log.push(&run);
        self.runs += 1;
        self.by_cause[cause.index()] += open.frames;
        if open.frames >= self.log.long_threshold && cause != SilenceCause::NotStarted {
            self.long_runs += 1;
            self.long_run_frames += open.frames;
        }
    }

    /// Publishes the counts as they stand: once a block.
    pub(crate) fn publish(&self) {
        let mut words = [0; COUNT_WORDS];
        words[0] = self.delivered;
        words[1] = self.audio;
        words[2] = self.silent;
        words[3] = self.runs;
        match &self.open {
            Some(open) => {
                words[4] = open.start_frame;
                words[5] = open.frames;
                words[6] = media_word(open.media.map(|(first, _)| first));
                words[7] = local_word(open.start_local_ns);
                words[11 + CAUSES] = open.held as u64;
            }
            None => {
                words[4] = NONE;
                words[6] = NONE;
                words[7] = local_word(None);
            }
        }
        words[8] = self.arrived_late;
        words[9] = self.long_runs;
        words[10] = self.long_run_frames;
        words[11..11 + CAUSES].copy_from_slice(&self.by_cause);
        self.log.counts.write(words);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicBool;

    fn run(index: u64) -> SilenceRun {
        SilenceRun {
            index,
            start_frame: index * 1000,
            frames: index * 7 + 1,
            start_local_ns: Some(index as i64 * 3 - 5),
            media_start: Some(u32::MAX - index as u32),
            media_frames: index as u32 * 2,
            late_frames: index as u32,
            missing_frames: index as u32 + 1,
            cause: SilenceCause::ALL[index as usize % CAUSES],
        }
    }

    #[test]
    fn a_run_survives_the_trip_through_the_log() {
        let log = Arc::new(DeliveryLog::new());
        let mut cursor = log.cursor();
        assert_eq!(cursor.next_run(), None);
        let mut none = run(0);
        none.start_local_ns = None;
        none.media_start = None;
        log.push(&none);
        log.push(&run(1));
        assert_eq!(cursor.next_run(), Some(none));
        assert_eq!(cursor.next_run(), Some(run(1)));
        assert_eq!(cursor.next_run(), None);
        assert_eq!(cursor.missed(), 0);
        assert_eq!(log.run(2), RunLookup::NotYet);
    }

    #[test]
    fn a_reader_that_falls_behind_is_told_how_many_it_missed() {
        let log = Arc::new(DeliveryLog::new());
        let mut cursor = log.cursor();
        for index in 0..100 {
            log.push(&run(index));
        }
        assert_eq!(log.run(35), RunLookup::Gone);
        let got: Vec<u64> = std::iter::from_fn(|| cursor.next_run().map(|r| r.index)).collect();
        assert_eq!(got, (36..100).collect::<Vec<_>>());
        assert_eq!(cursor.missed(), 36);
        // Another reader, from the start, misses the same.
        let mut late = log.cursor();
        assert_eq!(late.next_run().map(|r| r.index), Some(36));
        assert_eq!(late.missed(), 36);
    }

    /// A reader beside a writer that laps it again and again only ever
    /// gets whole runs, in order, and accounts for every one.
    #[test]
    fn a_reader_racing_the_writer_gets_whole_runs_or_counts_them_missed() {
        let log = Arc::new(DeliveryLog::new());
        let done = Arc::new(AtomicBool::new(false));
        let reader = {
            let (log, done) = (log.clone(), done.clone());
            std::thread::spawn(move || {
                let mut cursor = log.cursor();
                let mut got = 0u64;
                loop {
                    let finished = done.load(Ordering::SeqCst);
                    while let Some(r) = cursor.next_run() {
                        assert_eq!(r, run(r.index), "a torn run");
                        got += 1;
                    }
                    assert_eq!(got + cursor.missed(), cursor.next_index());
                    if finished {
                        return (got, cursor.missed(), cursor.next_index());
                    }
                }
            })
        };
        let total = 300_000;
        for index in 0..total {
            log.push(&run(index));
        }
        done.store(true, Ordering::SeqCst);
        let (got, missed, next) = reader.join().unwrap();
        assert_eq!(next, total);
        assert_eq!(got + missed, total);
        assert!(got > 0);
    }

    #[test]
    fn runs_at_least_as_long_as_the_threshold_are_counted_apart() {
        let mut a = Accountant::new(10);
        let log = a.log();
        assert_eq!(log.long_run_threshold(), 10);
        // Not a dropout: nothing had played.
        a.silent(100, None, None);
        for frames in [9, 10, 15, 3] {
            a.audio(0, None);
            a.silent(frames, None, None);
        }
        a.audio(0, None);
        // Under way: not counted until it ends.
        a.silent(40, None, None);
        a.publish();
        let counts = log.counts();
        assert_eq!(counts.runs, 5);
        assert_eq!((counts.long_runs, counts.long_run_frames), (2, 25));
        assert_eq!(counts.long_run_threshold, 10);
        a.stop();
        a.publish();
        let counts = log.counts();
        assert_eq!((counts.long_runs, counts.long_run_frames), (3, 65));
    }

    #[test]
    fn silence_while_held_is_a_run_of_its_own_and_the_totals_add_up() {
        let mut a = Accountant::new(10);
        let log = a.log();
        for _ in 0..20 {
            a.audio(0, None);
        }
        // Missing audio, then held, then audio not there yet, then audio.
        a.silent(5, Some(20), Some(0));
        a.waiting(30, Some(5));
        a.publish();
        let open = log.counts().open.unwrap();
        assert!(open.waiting);
        assert_eq!((open.frames, open.start_frame), (30, 25));
        a.waiting(30, None);
        a.silent(7, Some(900), Some(70));
        a.audio(907, None);
        a.publish();
        let counts = log.counts();
        assert_eq!(counts.open, None);
        assert_eq!(
            counts.silent_frames_for(SilenceCause::AwaitingDescription),
            60
        );
        assert_eq!(counts.silent_frames_for(SilenceCause::Missing), 12);
        assert_eq!(
            counts.audio_frames + counts.silent_frames,
            counts.delivered_frames
        );
        assert_eq!(counts.silent_frames, 72);
        let mut cursor = log.cursor();
        let causes: Vec<_> = std::iter::from_fn(|| cursor.next_run())
            .map(|run| (run.cause, run.frames))
            .collect();
        assert_eq!(
            causes,
            [
                (SilenceCause::Missing, 5),
                (SilenceCause::AwaitingDescription, 60),
                (SilenceCause::Missing, 7)
            ]
        );
        // One long run (10 frames or more): the held one.
        assert_eq!((counts.long_runs, counts.long_run_frames), (1, 60));
        assert_eq!(
            SilenceCause::AwaitingDescription.to_string(),
            "waiting for the stream's description"
        );
    }

    #[test]
    fn silence_held_while_the_interface_was_away_is_a_run_of_its_own() {
        let mut a = Accountant::new(10);
        let log = a.log();
        for _ in 0..20 {
            a.audio(0, None);
        }
        a.away(30, Some(5));
        a.publish();
        let open = log.counts().open.unwrap();
        assert!(open.away && !open.asleep && !open.waiting);
        a.asleep(5, None);
        a.audio(100, None);
        a.publish();
        let counts = log.counts();
        let mut cursor = log.cursor();
        let causes: Vec<_> = std::iter::from_fn(|| cursor.next_run())
            .map(|run| (run.cause, run.frames))
            .collect();
        assert_eq!(
            causes,
            [(SilenceCause::InterfaceAway, 30), (SilenceCause::Sleep, 5)]
        );
        assert_eq!(counts.silent_frames_for(SilenceCause::InterfaceAway), 30);
        assert_eq!(counts.silent_frames_for(SilenceCause::Missing), 0);
        assert_eq!(
            SilenceCause::InterfaceAway.to_string(),
            "the network interface was away"
        );
    }

    #[test]
    fn silence_held_after_a_sleep_is_a_run_of_its_own_not_lost() {
        let mut a = Accountant::new(10);
        let log = a.log();
        for _ in 0..20 {
            a.audio(0, None);
        }
        a.asleep(40, Some(5));
        a.publish();
        let open = log.counts().open.unwrap();
        assert!(open.asleep && !open.waiting);
        // Checked, then held for the description: another run.
        a.waiting(10, None);
        a.asleep(5, None);
        a.audio(100, None);
        a.publish();
        let counts = log.counts();
        let mut cursor = log.cursor();
        let causes: Vec<_> = std::iter::from_fn(|| cursor.next_run())
            .map(|run| (run.cause, run.frames))
            .collect();
        assert_eq!(
            causes,
            [
                (SilenceCause::Sleep, 40),
                (SilenceCause::AwaitingDescription, 10),
                (SilenceCause::Sleep, 5)
            ]
        );
        assert_eq!(counts.silent_frames_for(SilenceCause::Sleep), 45);
        assert_eq!(counts.silent_frames_for(SilenceCause::Missing), 0);
        assert_eq!(SilenceCause::Sleep.to_string(), "the machine slept");
    }

    #[test]
    fn the_counts_say_the_run_under_way_and_the_ended_ones_by_cause() {
        let mut a = Accountant::new(960);
        let log = a.log();
        a.silent(100, None, Some(0));
        for _ in 0..50 {
            a.audio(0, None);
        }
        a.silent(10, Some(7), Some(5));
        a.publish();
        let counts = log.counts();
        assert_eq!(
            (
                counts.delivered_frames,
                counts.audio_frames,
                counts.silent_frames
            ),
            (160, 50, 110)
        );
        assert_eq!(counts.runs, 1);
        assert_eq!(counts.silent_frames_for(SilenceCause::NotStarted), 100);
        let open = counts.open.unwrap();
        assert_eq!(
            (
                open.start_frame,
                open.frames,
                open.media_start,
                open.start_local_ns
            ),
            (150, 10, Some(7), Some(5))
        );
        a.stop();
        a.publish();
        let counts = log.counts();
        assert_eq!(counts.open, None);
        assert_eq!(counts.silent_frames_for(SilenceCause::Stopped), 10);
        let mut cursor = log.cursor();
        assert_eq!(cursor.next_run().unwrap().cause, SilenceCause::NotStarted);
        let stopped = cursor.next_run().unwrap();
        assert_eq!(
            (stopped.cause, stopped.media_frames),
            (SilenceCause::Stopped, 1)
        );
    }
}
