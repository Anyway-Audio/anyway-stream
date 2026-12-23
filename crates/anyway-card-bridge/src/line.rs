// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! What the bridge needs of a sound card ([`CardIo`]), for the cards of
//! other systems than the Mac's.

// The bridge between the network's clock and the card's frame count.
//
// The card has one clock, its frame count. `Line` keeps the network's
// media clock (frames since the PTP epoch, at the card's rate: 48 kHz
// unless the bridge runs at another) a fixed whole number
// of frames from that count once the card has settled on the network's
// rate, and publishes the line the card should follow. `assemble_inputs`
// puts received streams on the card's input by card frame, and
// `OutputHistory` keeps what the card played so packets can be cut from
// it by card frame.
//
// Everything here but `Line::new`, `InputFeed::span` and
// `OutputHistory::new` runs on a real-time thread: no allocation, locks,
// formatting or printing.

use anyway_stream::clock::{ClockModel, MediaClock};
use anyway_stream::ring::RingReader;

use crate::rules::CardFormat;

/// What the bridge needs of the card: the Mac's card implements it inside
/// this crate (on `anyway_card::Card`), tests use a fake.
///
/// Every method is called on the real-time thread: an implementation must
/// not allocate, free, lock, print or make a system call that may block.
/// [`CardIo::input_lead`] and [`CardIo::output_lag`] are also read when the
/// engine is built and after the card is attached again, off it, and on it
/// in the pass that finds a new [`CardIo::timing_epoch`]: they must be
/// plain loads.
///
/// **Local time.** Every time given to or asked of a card is on the
/// library's local clock, [`anyway_stream::net::local_now_ns`] (the one
/// `anyway-stream` item a card implementer needs), in nanoseconds: the clock
/// that stops while the machine sleeps. On macOS it is Mach's uptime clock
/// (`CLOCK_UPTIME_RAW`, `mach_absolute_time` in nanoseconds), the clock
/// the Mac's card is on. On Linux it is `CLOCK_MONOTONIC_RAW` as the
/// system reads it, with no offset (not `CLOCK_MONOTONIC`, which an NTP
/// daemon slews by up to 8 % while it corrects the system clock), so a
/// card there may read that clock itself; one that hands times to an
/// interface on `CLOCK_MONOTONIC` (a PipeWire driver's
/// `spa_io_clock.nsec`) must bring them over by the two clocks' present
/// difference, read beside them. On any other system it counts from its
/// first use, and a card takes its times from it.
///
/// **Passes.** The engine makes one pass a millisecond, each calling
/// [`CardIo::tick`] first: on the packet times of the first send when
/// there are sends, and on the engine's own milliseconds when there are
/// none. A pass can come late (a stall of the machine), and none come while
/// the card is attached again ([`Reattach`]: 100 ms a try while it is
/// unavailable), nor after the bridge stops.
///
/// **A card driven by `tick`.** Where `tick` is what runs another system's
/// graph (a PipeWire driver whose cycles the card starts), it may be the
/// only thing that does: such a card keeps its own deadline and runs its
/// graph itself when no tick came for a while (a stall, a reattach), and
/// should run a cycle that is a whole number of the engine's packets (48
/// frames at the default 48 kHz in 1 ms; see
/// [`CardFormat`]), so that each cycle starts on a
/// pass, not up to a pass late.
///
/// **Handles.** A card whose system objects can be made again while the
/// bridge runs (a node remade for a resize, or after its server restarted)
/// must not hand this side a raw handle to them without a fence: the
/// thread that frees one must first be sure this side is not using it
/// (say, a pointer this side loads and the other thread clears, then waits
/// for this side to be out of its use of it).
pub trait CardIo {
    /// (inputs, outputs).
    fn channels(&self) -> (usize, usize);
    /// How far ahead of the card's present frame its inputs must be
    /// written, in frames. A plain load (see [`CardIo::timing_epoch`]).
    /// It must be longer than the time between two passes (a millisecond,
    /// or a send's packet time), in the card's frames at its rate: a card
    /// whose lead a pass outruns finds every pass behind it, and is
    /// written nothing.
    fn input_lead(&self) -> u32;
    /// How far behind the card's present frame its outputs are read, in
    /// frames. A plain load (see [`CardIo::timing_epoch`]).
    fn output_lag(&self) -> u32;
    /// Read by the engine once a pass. When it differs from the value the
    /// engine last read, the engine reads [`CardIo::input_lead`] and
    /// [`CardIo::output_lag`] again in that pass, on the real-time thread,
    /// and goes on by them, without settling the card again and without
    /// attaching it again: its writes go on from where they were (a longer
    /// lead is written up to in that pass; frames the card took before then
    /// were not written in time, and are missed, as many as the lead grew;
    /// a shorter lead writes nothing until the card catches up), its reads
    /// go back where a longer lag puts them (the sends' packets are then
    /// cut that much further behind the card), and a feed read at the
    /// card's least delay follows the new lead. For a card whose timing can
    /// change while it runs (a cycle the system may lengthen); one whose
    /// timing cannot never overrides it. By default 0.
    ///
    /// A card whose timing changes stores the new lead and lag first and
    /// the new epoch after them, the epoch with `Ordering::Release`, and
    /// loads the epoch here with `Ordering::Acquire` (before the engine
    /// loads the lead and lag): so the engine, seeing the new epoch, sees
    /// the new lead and lag, never the epoch with the old ones.
    fn timing_epoch(&self) -> u32 {
        0
    }
    /// Called once on every pass of the engine (see the trait's notes), at
    /// local time `now_local_ns`, before anything else the engine does with
    /// the card in that pass, whether or not it has a clock, is locked or
    /// the card is stale. By default it does nothing.
    fn tick(&self, now_local_ns: u64) {
        let _ = now_local_ns;
    }
    /// The engine stops calling the card for a while from now: it is
    /// parked (a remake), attaching the card again, or at the end of its
    /// run (a move, a stop). It is back on the card at its next
    /// [`CardIo::tick`] (after a reattach, the reattach's own calls come
    /// first). A card
    /// that runs its own graph when no tick comes (see the trait's notes)
    /// may take this as the word to, rather than wait to see ticks
    /// missed. Called on the real-time thread. By default it does nothing.
    fn off_card(&self) {}
    /// The card's frame count at local time `local_ns`, on the card's
    /// latest line.
    fn frame_at(&self, local_ns: i64) -> f64;
    /// Card frame `frame` should fall at local time `local_ns`, running at
    /// `ratio`.
    fn publish_line(&self, local_ns: i64, frame: f64, ratio: f64);
    /// Writes the card's inputs from card frame `frame` on: `samples`
    /// interleaved, as many channels wide as the card has inputs. Every
    /// sample is a number, and within -1.0..=1.0 unless the bridge was
    /// started with [`BridgeConfig::card_headroom`](crate::BridgeConfig::card_headroom);
    /// a card that converts them to integers clamps them to its own full
    /// scale first ([`anyway_stream::output_guard::OutputLimit::integer`]):
    /// +1.0 does not fit in any integer format, and some conversions wrap
    /// it to full-scale negative.
    fn write_input(&self, frame: u64, samples: &[f32]) -> Result<(), Stale>;
    /// Reads the card's outputs from card frame `frame` on into `out`,
    /// interleaved, as many channels wide as the card has outputs; gives
    /// how many frames were real (the rest silence).
    fn read_output(&self, frame: u64, out: &mut [f32]) -> Result<usize, Stale>;
    /// The oldest frame of its outputs the card still has: what it kept of
    /// those before is gone, and [`CardIo::read_output`] reads silence for
    /// them. `near` is a frame just read, for a card that counts in fewer
    /// bits. Asked on the real-time thread after a read that came late, so
    /// that a send says it had no audio where the card had lost it. By
    /// default 0: a card that keeps everything, or does not say.
    fn oldest_output(&self, near: u64) -> u64 {
        let _ = near;
        0
    }
    /// Read by the engine once a pass, on the real-time thread (so: no
    /// allocation, lock or blocking call): input frames the card missed so
    /// far, whether no program is using the card, whether it is driven and
    /// how many of its cycles did not finish. By default
    /// [`CardHealth::default`]: nothing missed, in use, driven, every cycle
    /// finished.
    fn health(&self) -> CardHealth {
        CardHealth::default()
    }
}

/// What a card says of itself once a pass ([`CardIo::health`]). Made with
/// [`CardHealth::new`], and the builder methods for what a card driven by
/// [`CardIo::tick`] can say besides.
#[non_exhaustive]
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct CardHealth {
    /// Input frames the card missed so far (it read them before they were
    /// written).
    pub input_missing: u64,
    /// No program is using the card: its clock is not moving.
    pub idle: bool,
    /// Something runs the card's cycles: true unless the card knows that
    /// nothing does (another driver took the graph its ticks would run).
    pub driven: bool,
    /// The card's cycles that had not finished when the next began, so far.
    pub unfinished: u64,
}

impl Default for CardHealth {
    /// Nothing missed, in use, driven, every cycle finished.
    fn default() -> CardHealth {
        CardHealth::new(0, false)
    }
}

impl CardHealth {
    /// `input_missing` frames missed so far; `idle` when no program is
    /// using the card. Driven, with no cycle unfinished.
    pub fn new(input_missing: u64, idle: bool) -> CardHealth {
        CardHealth {
            input_missing,
            idle,
            driven: true,
            unfinished: 0,
        }
    }

    /// The same, with `driven`: false when the card knows nothing runs
    /// its cycles.
    pub fn with_driven(self, driven: bool) -> CardHealth {
        CardHealth { driven, ..self }
    }

    /// The same, with `unfinished` cycles so far that had not finished when
    /// the next began.
    pub fn with_unfinished(self, unfinished: u64) -> CardHealth {
        CardHealth { unfinished, ..self }
    }
}

/// A card that can be attached again after it changed ([`Stale`]): the
/// one method of a card's real-time side that is called off real-time
/// scheduling, by the engine's thread, and may block.
pub trait Reattach {
    /// Attaches again; gives the counts, or why not. Tried again every
    /// 100 ms while it answers [`Reattached::Unavailable`]. The counts a
    /// reattach gives ([`Reattached::Counts`]) must be what
    /// [`CardIo::channels`] gives from then on: the engine sizes what it
    /// writes and reads by them, and the bridge waits for them after a
    /// resize.
    fn reattach(&mut self) -> Reattached;
}

/// What attaching again to a card that changed gave.
#[non_exhaustive]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Reattached {
    /// Attached again, with these (inputs, outputs).
    Counts(usize, usize),
    /// Another program owns the card now: this process, if the card knows
    /// it. A card with no single owner never answers this.
    Busy(Option<u32>),
    /// Not reachable for now (the sound server restarting, say): tried
    /// again shortly.
    Unavailable,
}

/// The card changed under its owner (its channels, a Core Audio restart,
/// or another program took it): attach again.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Stale;

/// How close, in ppm, the card's measured rate must stay to the model's.
pub(crate) const SETTLED_PPM: f64 = 1.0;
/// How long, in seconds, it must stay that close before the offset is fixed.
pub(crate) const SETTLED_SECS: f64 = 1.0;
/// How far, in milliseconds, the card may stray from the locked line
/// before the offset is chosen again (48 frames at 48 kHz).
pub(crate) const RESYNC_MS: f64 = 1.0;

/// The card's rate is measured over at least this long a window of local
/// time: 1 ppm over a second is 0.048 frames, well above what reading the
/// card's frame and the local time a few microseconds apart blurs.
const MEASURE_NS: i64 = 1_000_000_000;
/// Readings of the card's frame are kept at least this far apart.
const READING_NS: i64 = 125_000_000;
/// Enough readings to always hold one at least [`MEASURE_NS`] old.
const READINGS: usize = (MEASURE_NS / READING_NS) as usize + 2;

/// Whether the card has settled on the clock.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum LineState {
    /// The card's rate is still moving toward the network's: no offset yet,
    /// and no audio.
    Settling,
    /// The offset is fixed: card frames and media frames are the same thing
    /// but for it.
    Locked,
}

/// media frame = card frame + offset, fixed once the card has settled on
/// the clock.
///
/// While settling, each [`Line::tick`] publishes a line through the card's
/// present frame at the model's ratio, so the card only has to change rate,
/// never chase a phase error (which it closes at only 4.8 frames a second).
/// Once locked it publishes the fixed line: card frame = media position at
/// that local time less the offset, at ratio 1 + the model's drift.
pub(crate) struct Line {
    /// Some once locked.
    offset: Option<i64>,
    resyncs: u64,
    /// (local ns, card frame) readings while settling, oldest overwritten.
    readings: [(i64, f64); READINGS],
    /// How many of `readings` are held, and where the newest is.
    held: usize,
    newest: usize,
    /// Since when the card's measured rate has stayed within
    /// [`SETTLED_PPM`] of the model's.
    calm_since: Option<i64>,
    /// The media clock the line counts in: frames since the PTP epoch, at
    /// the card's rate, which the line rises at (one card frame per media
    /// frame).
    media: MediaClock,
    /// [`RESYNC_MS`] in frames.
    resync_frames: f64,
}

impl Default for Line {
    fn default() -> Line {
        Line::new()
    }
}

impl Line {
    /// A line at 48 kHz ([`CardFormat::DEFAULT`]).
    pub(crate) fn new() -> Line {
        Line::at(CardFormat::DEFAULT)
    }

    /// A line for a card running at `format`'s rate.
    pub(crate) fn at(format: CardFormat) -> Line {
        Line {
            offset: None,
            resyncs: 0,
            readings: [(0, 0.0); READINGS],
            held: 0,
            newest: 0,
            calm_since: None,
            media: format.media(),
            resync_frames: RESYNC_MS * format.rate() as f64 / 1000.0,
        }
    }

    /// The rate the line rises at, in frames a second.
    fn rate(&self) -> f64 {
        self.media.sample_rate as f64
    }

    /// Call every tick. While settling it publishes a line through the
    /// card's present frame at the model's ratio and watches the card's
    /// rate; when the card has run within [`SETTLED_PPM`] of the model for
    /// [`SETTLED_SECS`] it fixes the offset and returns `Locked`. Once
    /// locked it publishes the fixed line; if the card is more than
    /// [`RESYNC_MS`] from the line it drops back to settling and counts
    /// a resync.
    ///
    /// The card's frame is taken at `now_local_ns` itself, so the rate is
    /// measured against exactly the times given. A card frame that is not a
    /// number is no reading: the line settles (counting one resync if it was
    /// locked), publishes nothing and measures nothing until the card reads
    /// again.
    pub(crate) fn tick(
        &mut self,
        card: &dyn CardIo,
        model: &ClockModel,
        now_local_ns: i64,
    ) -> LineState {
        let ratio = 1.0 + model.drift;
        let card_now = card.frame_at(now_local_ns);
        if !card_now.is_finite() {
            if self.offset.is_some() {
                self.unlock();
            } else {
                self.held = 0;
                self.newest = 0;
                self.calm_since = None;
            }
            return LineState::Settling;
        }
        let (media, fraction) = self.media.position(model.ptp_ns(now_local_ns));

        if let Some(offset) = self.offset {
            let on_line = (media - offset) as f64 + fraction;
            if (card_now - on_line).abs() <= self.resync_frames {
                card.publish_line(now_local_ns, on_line, ratio);
                return LineState::Locked;
            }
            // This machine stalled, the card jumped or the clock stepped:
            // choose the offset again.
            self.unlock();
        }

        card.publish_line(now_local_ns, card_now, ratio);
        match self.measure(now_local_ns, card_now) {
            Some(measured) if ((measured - ratio) * 1e6).abs() <= SETTLED_PPM => {
                let since = *self.calm_since.get_or_insert(now_local_ns);
                if (now_local_ns - since) as f64 >= SETTLED_SECS * 1e9 {
                    let whole = card_now.floor();
                    let offset =
                        media - whole as i64 + (fraction - (card_now - whole)).round() as i64;
                    self.offset = Some(offset);
                    let on_line = (media - offset) as f64 + fraction;
                    card.publish_line(now_local_ns, on_line, ratio);
                    return LineState::Locked;
                }
            }
            _ => self.calm_since = None,
        }
        LineState::Settling
    }

    /// Notes a reading of the card and gives the card's rate (as a ratio to
    /// the line's rate on the local clock) since the newest reading at least
    /// [`MEASURE_NS`] old, if there is one.
    fn measure(&mut self, now: i64, frame: f64) -> Option<f64> {
        let mut since: Option<(i64, f64)> = None;
        for &(at, at_frame) in &self.readings[..self.held] {
            if now - at >= MEASURE_NS && since.is_none_or(|(t, _)| at > t) {
                since = Some((at, at_frame));
            }
        }
        if self.held == 0 || now - self.readings[self.newest].0 >= READING_NS {
            self.newest = if self.held == 0 {
                0
            } else {
                (self.newest + 1) % READINGS
            };
            self.readings[self.newest] = (now, frame);
            self.held = (self.held + 1).min(READINGS);
        }
        let rate = self.rate();
        since.map(|(at, at_frame)| (frame - at_frame) / ((now - at) as f64 * rate / 1e9))
    }

    /// The clock source changed: settle again. Counts a resync.
    pub(crate) fn unlock(&mut self) {
        self.offset = None;
        self.held = 0;
        self.newest = 0;
        self.calm_since = None;
        self.resyncs += 1;
    }

    /// How many times the offset was given up.
    pub(crate) fn resyncs(&self) -> u64 {
        self.resyncs
    }

    /// Counts on from `resyncs`: a line made again for a card at another
    /// rate keeps the count since the start.
    pub(crate) fn carry_resyncs(&mut self, resyncs: u64) {
        self.resyncs = resyncs;
    }

    /// The card frame of a media frame; None while settling.
    pub(crate) fn card_frame(&self, media_frame: i64) -> Option<i64> {
        self.offset.map(|offset| media_frame - offset)
    }

    /// The media frame of a card frame; None while settling.
    pub(crate) fn media_frame(&self, card_frame: i64) -> Option<i64> {
        self.offset.map(|offset| card_frame + offset)
    }
}

/// A stream channel patched to no card input.
pub(crate) const NO_INPUT: u16 = u16::MAX;

/// One receive's place on the card.
pub(crate) struct InputFeed {
    /// One entry per stream channel: the card input it lands on, from 0,
    /// or [`NO_INPUT`]. Allocated off the real-time thread, and changed
    /// there only in place.
    pub(crate) map: Box<[u16]>,
    /// The receive's ring, by RTP timestamp, as wide as `map`.
    pub(crate) reader: RingReader,
    /// The stream's media clock (its `mediaclk:direct=` offset).
    pub(crate) media: MediaClock,
    /// How far behind the media clock the stream is read, in frames.
    pub(crate) delay_frames: u32,
    /// The stream's restarts when the feed was made
    /// ([`RingReader::restarts`]): after another, the feed is read at the
    /// old stream's positions until it is made again, and those reads are
    /// not said ([`RingReader::mark_played`]), so that the new stream's
    /// packets are not counted late against them.
    restarts: u64,
    /// Frames in each of the stream's packets (its description's
    /// `ptime`), 0 when not known: a packet longer than the card's moves
    /// the least delay back by the difference ([`assemble_inputs`]).
    pub(crate) packet_frames: u32,
}

impl InputFeed {
    /// A feed of `map`, read from `reader` by `media` and `delay_frames`.
    /// Off the real-time thread (the map is allocated by the caller).
    pub(crate) fn new(
        map: Box<[u16]>,
        mut reader: RingReader,
        media: MediaClock,
        delay_frames: u32,
    ) -> InputFeed {
        // Waited for, not taken from the reader's last answer: a reader
        // just cloned may hold an old count (0 from a fresh session's), and
        // `restarts` gives that again while the writer is writing, which
        // would leave a feed comparing against a count the ring has
        // already passed and never saying how far it read.
        let restarts = reader.restarts_settled().0;
        InputFeed {
            map,
            reader,
            media,
            delay_frames,
            restarts,
            packet_frames: 0,
        }
    }

    /// The same feed, its stream sent in packets of `frames` frames.
    pub(crate) fn with_packet_frames(mut self, frames: u32) -> InputFeed {
        self.packet_frames = frames;
        self
    }

    /// A feed whose `channels` stream channels land on the card's inputs
    /// from `first_channel` (from 0) on, in order. Off the real-time thread:
    /// it allocates the map. An input past what a map entry can name is
    /// taken as one past the card, so the feed writes nothing.
    #[cfg(test)]
    pub(crate) fn span(
        first_channel: usize,
        channels: usize,
        reader: RingReader,
        media: MediaClock,
        delay_frames: u32,
    ) -> InputFeed {
        let map = (first_channel..first_channel.saturating_add(channels))
            .map(|input| match u16::try_from(input) {
                Ok(input) if input != NO_INPUT => input,
                _ => NO_INPUT - 1,
            })
            .collect();
        InputFeed::new(map, reader, media, delay_frames)
    }

    /// Whether every input it names is on a card of `card_inputs` inputs.
    pub(crate) fn fits(&self, card_inputs: usize) -> bool {
        self.map
            .iter()
            .all(|&input| input == NO_INPUT || (input as usize) < card_inputs)
    }

    /// The input its first channel lands on, when its channels land on
    /// consecutive inputs, in order.
    fn contiguous(&self) -> Option<usize> {
        let first = *self.map.first()?;
        let consecutive = self
            .map
            .iter()
            .enumerate()
            .all(|(c, &input)| input != NO_INPUT && input as usize == first as usize + c);
        consecutive.then_some(first as usize)
    }

    /// The loudest sample it put on `block` (`card_inputs` wide); 0 for a
    /// feed that does not fit the card.
    pub(crate) fn peak(&self, block: &[f32], card_inputs: usize) -> f32 {
        if card_inputs == 0 || !self.fits(card_inputs) {
            return 0.0;
        }
        block.chunks_exact(card_inputs).fold(0f32, |peak, row| {
            self.map
                .iter()
                .filter(|&&input| input != NO_INPUT)
                .fold(peak, |peak, &input| peak.max(row[input as usize].abs()))
        })
    }
}

/// Fills `block` (interleaved, `card_inputs` wide, zeroed first) for card
/// frames [`first`, `first + frames`): for each feed, the stream's samples
/// whose RTP timestamp is `media.timestamp(line.media_frame(f)) - delay`,
/// where `delay` is the feed's `delay_frames` but never less than
/// `least_delay` (the card's least delay, from its input lead), moved
/// back by however much the feed's packets are longer than the card's
/// (`card_packet` frames), so that a feed in longer packets keeps the same
/// room after a packet's last frame.
///
/// Each stream channel lands on the input its feed's map names; a channel
/// mapped to [`NO_INPUT`] is not heard. Silence while the line is settling.
/// A feed whose map names an input past the card's writes nothing. `scratch` holds one read from a feed's ring;
/// one smaller than the block is used in pieces. A `block` shorter than
/// `frames` frames is filled as far as it goes.
///
/// Returns how many feeds were left silent because `scratch` cannot hold
/// one of their frames.
// The real-time thread's pieces, passed apart so that none is borrowed twice.
#[allow(clippy::too_many_arguments)]
pub(crate) fn assemble_inputs(
    line: &Line,
    feeds: &mut [InputFeed],
    card_inputs: usize,
    first: u64,
    frames: usize,
    block: &mut [f32],
    scratch: &mut [f32],
    least_delay: u32,
    card_packet: u32,
) -> usize {
    if card_inputs == 0 {
        return 0;
    }
    let frames = frames.min(block.len() / card_inputs);
    let block = &mut block[..frames * card_inputs];
    block.fill(0.0);
    let Some(media_first) = line.media_frame(first as i64) else {
        return 0;
    };
    let mut skipped = 0;
    for feed in feeds {
        let width = feed.map.len();
        if width == 0 || !feed.fits(card_inputs) {
            continue;
        }
        let contiguous = feed.contiguous();
        let piece = scratch.len() / width;
        if piece == 0 {
            skipped += 1;
            continue;
        }
        let start = feed
            .media
            .timestamp(media_first)
            .wrapping_sub(feed.delay_frames.max(feed_least_delay(
                least_delay,
                card_packet,
                feed.packet_frames,
            )));
        // Said before the frames are read, as a playout says it: a packet
        // stored behind this, its frames already gone to the card as
        // silence, is then counted late (`ReceiveCounts::late`) instead of
        // being kept without a word. Lock-free (a compare-exchange that
        // retries only if another reader marks at the same moment; a
        // feed's ring has one), allocating nothing. Not after the stream
        // restarted: these are the old stream's positions.
        if feed.reader.restarts().0 == feed.restarts {
            feed.reader.mark_played(start.wrapping_add(frames as u32));
        }
        let mut done = 0;
        while done < frames {
            let n = piece.min(frames - done);
            let samples = &mut scratch[..n * width];
            feed.reader.read(start.wrapping_add(done as u32), samples);
            let rows =
                block[done * card_inputs..(done + n) * card_inputs].chunks_exact_mut(card_inputs);
            for (row, frame) in rows.zip(samples.chunks_exact(width)) {
                match contiguous {
                    Some(first) => row[first..first + width].copy_from_slice(frame),
                    None => {
                        for (&input, &sample) in feed.map.iter().zip(frame) {
                            if input != NO_INPUT {
                                row[input as usize] = sample;
                            }
                        }
                    }
                }
            }
            done += n;
        }
    }
    skipped
}

/// The least delay a feed sent in packets of `feed_packet` frames is read
/// at, on a card whose least delay is `least_delay` for its own packets of
/// `card_packet` frames: later by the difference when the feed's packets
/// are longer, so that both leave the card's room after a packet's last
/// frame; the card's own otherwise (a feed's packet not known, 0, too).
pub(crate) fn feed_least_delay(least_delay: u32, card_packet: u32, feed_packet: u32) -> u32 {
    least_delay.saturating_add(feed_packet.saturating_sub(card_packet))
}

/// The card's recent output, kept so that packets can be cut from it by
/// card frame. Its memory is allocated once, in [`OutputHistory::new`].
pub(crate) struct OutputHistory {
    /// `frames` frames at up to `max_channels`; frame `f` at slot
    /// `f % frames`, `channels` wide.
    samples: Vec<f32>,
    /// By the same slot: whether the frame is the card's, not one it had
    /// lost before it was read ([`OutputHistory::push_lost`]).
    real: Vec<bool>,
    frames: usize,
    max_channels: usize,
    /// The width of what is held; 0 when nothing is.
    channels: usize,
    /// The frames held: [`start`, `end`).
    start: u64,
    end: u64,
}

impl OutputHistory {
    /// The most channels it holds.
    #[cfg(test)]
    pub(crate) fn max_channels(&self) -> usize {
        self.max_channels
    }

    /// The frames it holds.
    #[cfg(test)]
    pub(crate) fn frames(&self) -> usize {
        self.frames
    }

    /// Holds the last `frames` frames, at most `max_channels` wide.
    pub(crate) fn new(max_channels: usize, frames: usize) -> OutputHistory {
        OutputHistory {
            samples: vec![0.0; frames * max_channels],
            real: vec![false; frames],
            frames,
            max_channels,
            channels: 0,
            start: 0,
            end: 0,
        }
    }

    /// Keeps `samples` (interleaved, `channels` wide) as card frames from
    /// `first_frame` on. A push that does not follow the last one, or at
    /// another width, restarts: what was held before is gone. A width the
    /// history cannot hold leaves it holding nothing.
    pub(crate) fn push(&mut self, first_frame: u64, channels: usize, samples: &[f32]) {
        let frames = samples.len() / channels.max(1);
        self.extend(first_frame, channels, frames, |history, frame, slot| {
            let from = (frame - first_frame) as usize * channels;
            history.samples[slot * channels..][..channels]
                .copy_from_slice(&samples[from..from + channels]);
            history.real[slot] = true;
        });
    }

    /// Keeps the place of `frames` card frames from `first_frame` on that
    /// the card no longer had when they were read: they are cut as frames
    /// not held, and what is held before them stays.
    pub(crate) fn push_lost(&mut self, first_frame: u64, channels: usize, frames: usize) {
        self.extend(first_frame, channels, frames, |history, _, slot| {
            history.real[slot] = false;
        });
    }

    /// Goes on to `first_frame + frames` ([`OutputHistory::push`]), `keep`
    /// called with each frame that is held then and its slot.
    fn extend(
        &mut self,
        first_frame: u64,
        channels: usize,
        frames: usize,
        mut keep: impl FnMut(&mut OutputHistory, u64, usize),
    ) {
        if channels == 0 || channels > self.max_channels {
            self.channels = 0;
            return;
        }
        if channels != self.channels || first_frame != self.end {
            self.channels = channels;
            self.start = first_frame;
            self.end = first_frame;
        }
        let end = first_frame + frames as u64;
        // More than the history holds: only the end can be kept.
        let oldest = end.saturating_sub(self.frames as u64);
        for frame in first_frame.max(oldest)..end {
            keep(self, frame, (frame % self.frames as u64) as usize);
        }
        self.end = end;
        self.start = self.start.max(oldest);
    }

    /// Copies channels [`first_channel`, `first_channel + n`) of card frames
    /// [`frame`, `frame + frames`) into `out` (interleaved `n` wide). Frames
    /// not held (too old, not yet read, before a restart) are silence, as
    /// are channels the output does not have; returns how many frames were
    /// real. An `out` shorter than `frames` frames is filled as far as it
    /// goes.
    #[cfg(test)]
    pub(crate) fn take(
        &self,
        frame: i64,
        frames: usize,
        first_channel: usize,
        n: usize,
        out: &mut [f32],
    ) -> usize {
        if n == 0 {
            return 0;
        }
        let frames = frames.min(out.len() / n);
        let out = &mut out[..frames * n];
        out.fill(0.0);
        if self.channels == 0
            || first_channel
                .checked_add(n)
                .is_none_or(|end| end > self.channels)
        {
            return 0;
        }
        let mut real = 0;
        for (index, dest) in out.chunks_exact_mut(n).enumerate() {
            // Past the last frame number: not held.
            let Some(at) = frame.checked_add(index as i64) else {
                continue;
            };
            if at < 0 || (at as u64) < self.start || at as u64 >= self.end {
                continue;
            }
            let slot = (at as u64 % self.frames as u64) as usize;
            if !self.real[slot] {
                continue;
            }
            let slot = slot * self.channels + first_channel;
            dest.copy_from_slice(&self.samples[slot..slot + n]);
            real += 1;
        }
        real
    }

    /// Copies the channels `outputs` names (from 0), in its order, of card
    /// frames [`frame`, `frame + frames`) into `out` (interleaved
    /// `outputs.len()` wide): stream channel k is channel `outputs[k]`.
    /// Frames not held are silence, and so is all of it when `outputs`
    /// names a channel the output does not have; returns how many frames
    /// were real. An `out` shorter than `frames` frames is filled as far
    /// as it goes.
    pub(crate) fn take_each(
        &self,
        frame: i64,
        frames: usize,
        outputs: &[u16],
        out: &mut [f32],
    ) -> usize {
        let n = outputs.len();
        if n == 0 {
            return 0;
        }
        let frames = frames.min(out.len() / n);
        let out = &mut out[..frames * n];
        out.fill(0.0);
        if self.channels == 0 || outputs.iter().any(|&c| c as usize >= self.channels) {
            return 0;
        }
        let mut real = 0;
        for (index, dest) in out.chunks_exact_mut(n).enumerate() {
            let Some(at) = frame.checked_add(index as i64) else {
                continue;
            };
            if at < 0 || (at as u64) < self.start || at as u64 >= self.end {
                continue;
            }
            let slot = (at as u64 % self.frames as u64) as usize;
            if !self.real[slot] {
                continue;
            }
            let slot = slot * self.channels;
            let held = &self.samples[slot..slot + self.channels];
            for (sample, &channel) in dest.iter_mut().zip(outputs) {
                *sample = held[channel as usize];
            }
            real += 1;
        }
        real
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use anyway_stream::ring::ring;
    use std::cell::RefCell;

    const PTP_NOW: i64 = 1_797_000_000_000_000_000;
    /// The fake card's zero period, 16,384 frames at 48 kHz.
    const PERIOD_NS: i64 = 341_333_333;
    const TICK_NS: i64 = 10_000_000;

    /// A card that runs as the plug-in does, simplified: its rate is
    /// constant through each period and, at each period's end, moves at
    /// most 20 ppm toward the published line's ratio plus a correction
    /// toward the line (the error over a second, at most 100 ppm).
    struct FakeCard {
        state: RefCell<Fake>,
    }

    struct Fake {
        period_start: i64,
        frame_at_start: f64,
        ratio: f64,
        line: Option<(i64, f64, f64)>,
        now: i64,
        /// Gives a frame that is not a number, as a broken card might.
        broken: bool,
    }

    impl Fake {
        fn frame_on(&self, t: i64) -> f64 {
            self.frame_at_start + (t - self.period_start) as f64 * 48e-6 * self.ratio
        }
    }

    impl FakeCard {
        fn new(local_ns: i64, frame: f64) -> FakeCard {
            FakeCard {
                state: RefCell::new(Fake {
                    period_start: local_ns,
                    frame_at_start: frame,
                    ratio: 1.0,
                    line: None,
                    now: local_ns,
                    broken: false,
                }),
            }
        }

        fn advance(&self, to: i64) {
            let mut s = self.state.borrow_mut();
            while s.period_start + PERIOD_NS <= to {
                let end = s.period_start + PERIOD_NS;
                s.frame_at_start = s.frame_on(end);
                s.period_start = end;
                if let Some((at, frame, ratio)) = s.line {
                    let on_line = frame + (end - at) as f64 * 48e-6 * ratio;
                    let correction =
                        ((on_line - s.frame_at_start) / 48_000.0).clamp(-100e-6, 100e-6);
                    let step = (ratio + correction - s.ratio).clamp(-20e-6, 20e-6);
                    s.ratio += step;
                }
            }
            s.now = to;
        }

        fn jump(&self, frames: f64) {
            self.state.borrow_mut().frame_at_start += frames;
        }

        fn ratio(&self) -> f64 {
            self.state.borrow().ratio
        }

        /// The card's frame at the time it was last advanced to.
        fn frame_now(&self) -> f64 {
            let s = self.state.borrow();
            s.frame_on(s.now)
        }

        fn frame_on(&self, t: i64) -> f64 {
            self.state.borrow().frame_on(t)
        }

        fn break_frames(&self, broken: bool) {
            self.state.borrow_mut().broken = broken;
        }
    }

    impl CardIo for FakeCard {
        fn channels(&self) -> (usize, usize) {
            (6, 6)
        }
        fn input_lead(&self) -> u32 {
            144
        }
        fn output_lag(&self) -> u32 {
            48
        }
        fn frame_at(&self, local_ns: i64) -> f64 {
            let s = self.state.borrow();
            if s.broken {
                return f64::NAN;
            }
            s.frame_on(local_ns)
        }
        fn publish_line(&self, local_ns: i64, frame: f64, ratio: f64) {
            self.state.borrow_mut().line = Some((local_ns, frame, ratio));
        }
        fn write_input(&self, _frame: u64, _samples: &[f32]) -> Result<(), Stale> {
            Ok(())
        }
        fn read_output(&self, _frame: u64, _out: &mut [f32]) -> Result<usize, Stale> {
            Ok(0)
        }
    }

    fn model(drift: f64) -> ClockModel {
        ClockModel {
            local_ref: 5_000_000_000,
            ptp_ref: PTP_NOW,
            drift,
        }
    }

    /// Ticks every 10 ms from `from` until `until` (local ns), or until the
    /// line says `want`; returns the local time it stopped at and the state.
    fn run(
        line: &mut Line,
        card: &FakeCard,
        model: &ClockModel,
        from: i64,
        until: i64,
        want: LineState,
    ) -> (i64, LineState) {
        let mut now = from;
        let mut state = if line.offset.is_some() {
            LineState::Locked
        } else {
            LineState::Settling
        };
        while now < until {
            now += TICK_NS;
            card.advance(now);
            state = line.tick(card, model, now);
            if state == want {
                break;
            }
        }
        (now, state)
    }

    /// The card's distance from the locked line now, in frames.
    fn off_line(line: &Line, card: &FakeCard, model: &ClockModel, now: i64) -> f64 {
        let (frame, fraction) = line.media.position(model.ptp_ns(now));
        let on_line = line.card_frame(frame).unwrap() as f64 + fraction;
        card.frame_now() - on_line
    }

    const START: i64 = 6_000_000_000;
    const SECOND: i64 = 1_000_000_000;

    fn settles_and_locks(drift: f64) {
        let card = FakeCard::new(START, 3_000_000.25);
        let model = model(drift);
        let mut line = Line::new();
        assert_eq!(line.card_frame(86_000_000_000_000), None);
        assert_eq!(line.media_frame(3_000_000), None);
        // Not before a second of measuring and a second of calm.
        let (now, state) = run(
            &mut line,
            &card,
            &model,
            START,
            START + 2 * SECOND,
            LineState::Locked,
        );
        assert_eq!(state, LineState::Settling, "locked too soon, at {now}");
        assert_eq!(line.card_frame(86_000_000_000_000), None);
        let (now, state) = run(
            &mut line,
            &card,
            &model,
            now,
            START + 20 * SECOND,
            LineState::Locked,
        );
        assert_eq!(state, LineState::Locked, "never locked");
        let ppm = (card.ratio() - 1.0 - drift) * 1e6;
        assert!(ppm.abs() <= SETTLED_PPM, "card {ppm} ppm off the model");
        assert!(off_line(&line, &card, &model, now).abs() <= 0.5);
        for f in [0i64, 3_000_000, 86_000_000_000_000, -7] {
            assert_eq!(line.card_frame(line.media_frame(f).unwrap()), Some(f));
        }
        // It stays locked, and the card stays on the line.
        let (now, state) = run(
            &mut line,
            &card,
            &model,
            now,
            now + 30 * SECOND,
            LineState::Settling,
        );
        assert_eq!(state, LineState::Locked);
        let off = off_line(&line, &card, &model, now);
        assert!(off.abs() < 0.1, "{off} frames off the line");
        assert_eq!(line.resyncs(), 0);
    }

    #[test]
    fn settles_and_locks_at_plus_30_ppm() {
        settles_and_locks(30e-6);
    }

    #[test]
    fn settles_and_locks_at_minus_80_ppm() {
        settles_and_locks(-80e-6);
    }

    #[test]
    fn while_settling_the_line_runs_through_the_cards_present_frame() {
        let card = FakeCard::new(START, 1_000.0);
        let model = model(-80e-6);
        let mut line = Line::new();
        card.advance(START + TICK_NS);
        assert_eq!(
            line.tick(&card, &model, START + TICK_NS),
            LineState::Settling
        );
        let (at, frame, ratio) = card.state.borrow().line.unwrap();
        assert_eq!(at, START + TICK_NS);
        assert_eq!(frame, card.frame_now());
        assert_eq!(ratio, 1.0 - 80e-6);
    }

    #[test]
    fn a_jump_of_the_card_counts_one_resync_and_settles_again() {
        let card = FakeCard::new(START, 3_000_000.0);
        let model = model(30e-6);
        let mut line = Line::new();
        let (now, state) = run(
            &mut line,
            &card,
            &model,
            START,
            START + 20 * SECOND,
            LineState::Locked,
        );
        assert_eq!(state, LineState::Locked);
        let before = line.media_frame(0).unwrap();
        card.jump(100.0);
        let now = now + TICK_NS;
        card.advance(now);
        assert_eq!(line.tick(&card, &model, now), LineState::Settling);
        assert_eq!(line.resyncs(), 1);
        assert_eq!(line.card_frame(0), None);
        let (now, state) = run(
            &mut line,
            &card,
            &model,
            now,
            now + 20 * SECOND,
            LineState::Locked,
        );
        assert_eq!(state, LineState::Locked);
        assert_eq!(line.resyncs(), 1);
        let after = line.media_frame(0).unwrap();
        assert!(
            (after - (before - 100)).abs() <= 1,
            "offset {before} became {after}"
        );
        assert!(off_line(&line, &card, &model, now).abs() <= 0.5);
    }

    #[test]
    fn the_card_is_read_at_the_time_the_tick_is_given() {
        let card = FakeCard::new(START, 1_000.0);
        // The card's own clock has moved on past the tick's time.
        card.advance(START + 5 * TICK_NS);
        let mut line = Line::new();
        line.tick(&card, &model(0.0), START + TICK_NS);
        let (at, frame, _) = card.state.borrow().line.unwrap();
        assert_eq!(at, START + TICK_NS);
        assert_eq!(frame, card.frame_on(START + TICK_NS));
        assert_ne!(frame, card.frame_now());
    }

    #[test]
    fn a_card_frame_that_is_not_a_number_counts_one_resync_and_publishes_nothing() {
        let card = FakeCard::new(START, 3_000_000.0);
        let model = model(30e-6);
        let mut line = Line::new();
        let (mut now, state) = run(
            &mut line,
            &card,
            &model,
            START,
            START + 20 * SECOND,
            LineState::Locked,
        );
        assert_eq!(state, LineState::Locked);
        let published = card.state.borrow().line;
        card.break_frames(true);
        for _ in 0..500 {
            now += TICK_NS;
            card.advance(now);
            assert_eq!(line.tick(&card, &model, now), LineState::Settling);
            assert_eq!(card.state.borrow().line, published, "a line was published");
        }
        assert_eq!(line.resyncs(), 1);
        assert_eq!(line.card_frame(0), None);
        // A card that reads again settles again, with no more resyncs.
        card.break_frames(false);
        let (_, state) = run(
            &mut line,
            &card,
            &model,
            now,
            now + 20 * SECOND,
            LineState::Locked,
        );
        assert_eq!(state, LineState::Locked);
        assert_eq!(line.resyncs(), 1);
    }

    #[test]
    fn unlock_counts_a_resync_and_settles_again() {
        let card = FakeCard::new(START, 3_000_000.0);
        let model = model(30e-6);
        let mut line = Line::new();
        let (now, state) = run(
            &mut line,
            &card,
            &model,
            START,
            START + 20 * SECOND,
            LineState::Locked,
        );
        assert_eq!(state, LineState::Locked);
        line.unlock();
        assert_eq!(line.resyncs(), 1);
        assert_eq!(line.media_frame(0), None);
        let now = now + TICK_NS;
        card.advance(now);
        assert_eq!(line.tick(&card, &model, now), LineState::Settling);
        let (_, state) = run(
            &mut line,
            &card,
            &model,
            now,
            now + 20 * SECOND,
            LineState::Locked,
        );
        assert_eq!(state, LineState::Locked);
        assert_eq!(line.resyncs(), 1);
    }

    #[test]
    fn a_refined_model_does_not_resync() {
        let card = FakeCard::new(START, 3_000_000.0);
        let mut current = model(30e-6);
        let mut line = Line::new();
        let (mut now, state) = run(
            &mut line,
            &card,
            &current,
            START,
            START + 20 * SECOND,
            LineState::Locked,
        );
        assert_eq!(state, LineState::Locked);
        // PTP keeps refining the model: each second a new one, anchored at
        // the present, its drift a little different.
        for step in 0..20 {
            current = ClockModel {
                local_ref: now,
                ptp_ref: current.ptp_ns(now),
                drift: 30e-6 + if step % 2 == 0 { 0.4e-6 } else { -0.3e-6 },
            };
            let (later, state) = run(
                &mut line,
                &card,
                &current,
                now,
                now + SECOND,
                LineState::Settling,
            );
            assert_eq!(state, LineState::Locked, "resync after model {step}");
            now = later;
        }
        assert_eq!(line.resyncs(), 0);
        assert!(off_line(&line, &card, &current, now).abs() < 1.0);
    }

    /// A line locked with `offset`, as tick would leave it.
    fn locked(offset: i64) -> Line {
        let mut line = Line::new();
        line.offset = Some(offset);
        line
    }

    /// A sample that names its feed, timestamp and channel; never zero.
    fn value(feed: u32, ts: u32, channel: usize) -> f32 {
        let v = (ts % 100_000) as f32 + 1.0 + feed as f32 * 200_000.0;
        if channel == 0 {
            v
        } else {
            -v
        }
    }

    /// A feed of two channels whose ring holds `frames` frames of
    /// `value(feed, ..)` from timestamp `from`.
    fn feed(
        feed: u32,
        first_channel: usize,
        clock: (u32, u32),
        from: u32,
        frames: u32,
    ) -> InputFeed {
        let (media_offset, delay) = clock;
        let (mut writer, reader) = ring(2, 4096);
        let samples: Vec<f32> = (0..frames)
            .flat_map(|i| {
                let ts = from.wrapping_add(i);
                [value(feed, ts, 0), value(feed, ts, 1)]
            })
            .collect();
        writer.put(from, &samples);
        let media = MediaClock {
            sample_rate: 48_000,
            offset: media_offset,
        };
        InputFeed::span(first_channel, 2, reader, media, delay)
    }

    #[test]
    fn inputs_land_on_their_columns_with_the_delay_across_the_wrap() {
        let offset = 86_000_000_000_000i64;
        let (first, frames) = (1_000u64, 300usize);
        let media_first = first as i64 + offset;
        // Feed A's timestamps, less its delay, wrap 100 frames into the block.
        let delay_a = 480u32;
        let offset_a = 0u32
            .wrapping_sub((media_first + 100) as u32)
            .wrapping_add(delay_a);
        let start_a = (media_first as u32)
            .wrapping_add(offset_a)
            .wrapping_sub(delay_a);
        assert_eq!(start_a, u32::MAX - 99);
        let (offset_b, delay_b) = (77_777u32, 12_000u32);
        let start_b = (media_first as u32)
            .wrapping_add(offset_b)
            .wrapping_sub(delay_b);
        let mut feeds = [
            feed(0, 0, (offset_a, delay_a), start_a.wrapping_sub(50), 1_000),
            feed(1, 4, (offset_b, delay_b), start_b.wrapping_sub(50), 1_000),
            // Would pass the card's width: writes nothing.
            feed(2, 5, (offset_b, delay_b), start_b.wrapping_sub(50), 1_000),
        ];
        let line = locked(offset);
        let mut block = vec![7.0f32; frames * 6];
        // Smaller than the block: the rings are read in pieces.
        let mut scratch = vec![0.0f32; 2 * 64];
        let skipped = assemble_inputs(
            &line,
            &mut feeds,
            6,
            first,
            frames,
            &mut block,
            &mut scratch,
            0,
            48,
        );
        assert_eq!(skipped, 0);
        for (i, frame) in block.as_chunks::<6>().0.iter().enumerate() {
            let ts_a = start_a.wrapping_add(i as u32);
            let ts_b = start_b.wrapping_add(i as u32);
            let want = [
                value(0, ts_a, 0),
                value(0, ts_a, 1),
                0.0,
                0.0,
                value(1, ts_b, 0),
                value(1, ts_b, 1),
            ];
            assert_eq!(*frame, want, "card frame {}", first + i as u64);
        }
    }

    #[test]
    fn inputs_are_silent_while_settling_and_where_nothing_was_received() {
        let mut feeds = [feed(0, 0, (0, 0), 1_000, 100)];
        let mut block = vec![7.0f32; 64 * 6];
        let mut scratch = vec![0.0f32; 2 * 64];
        assemble_inputs(
            &Line::new(),
            &mut feeds,
            6,
            1_000,
            64,
            &mut block,
            &mut scratch,
            0,
            48,
        );
        assert!(block.iter().all(|&s| s == 0.0));
        // Locked, but the ring holds nothing for these frames.
        block.fill(7.0);
        assemble_inputs(
            &locked(0),
            &mut feeds,
            6,
            5_000,
            64,
            &mut block,
            &mut scratch,
            0,
            48,
        );
        assert!(block.iter().all(|&s| s == 0.0));
        // And it is heard once locked where the ring holds it.
        assemble_inputs(
            &locked(0),
            &mut feeds,
            6,
            1_000,
            64,
            &mut block,
            &mut scratch,
            0,
            48,
        );
        assert_eq!(block[0], value(0, 1_000, 0));
    }

    #[test]
    fn a_feed_wider_than_the_scratch_is_silent_and_counted() {
        let mut feeds = [
            feed(0, 0, (0, 0), 1_000, 100),
            feed(1, 2, (0, 0), 1_000, 100),
        ];
        let mut block = vec![7.0f32; 64 * 6];
        // Less than one frame of a two-channel feed.
        let mut scratch = vec![0.0f32; 1];
        let skipped = assemble_inputs(
            &locked(0),
            &mut feeds,
            6,
            1_000,
            64,
            &mut block,
            &mut scratch,
            0,
            48,
        );
        assert_eq!(skipped, 2);
        assert!(block.iter().all(|&s| s == 0.0));
    }

    fn output(frame: u64, channel: usize) -> f32 {
        (frame % 1_000_000) as f32 + 1.0 + channel as f32 * 0.25
    }

    const HISTORY_FRAMES: usize = 9_600;

    fn outputs(first: u64, frames: usize, channels: usize) -> Vec<f32> {
        (0..frames as u64)
            .flat_map(|i| (0..channels).map(move |c| output(first + i, c)))
            .collect()
    }

    #[test]
    fn history_gives_back_what_was_pushed_by_frame_and_channel() {
        let mut history = OutputHistory::new(256, HISTORY_FRAMES);
        let capacity = history.samples.capacity();
        let mut out = vec![9.0f32; 40 * 2];
        assert_eq!(history.take(0, 40, 0, 2, &mut out), 0);
        assert!(out.iter().all(|&s| s == 0.0));

        history.push(1_000, 4, &outputs(1_000, 100, 4));
        history.push(1_100, 4, &outputs(1_100, 100, 4));
        out.fill(9.0);
        // 10 frames from before the first held, 30 held.
        assert_eq!(history.take(990, 40, 1, 2, &mut out), 30);
        for (i, frame) in out.as_chunks::<2>().0.iter().enumerate() {
            let at = 990 + i as u64;
            let want = if at < 1_000 {
                [0.0, 0.0]
            } else {
                [output(at, 1), output(at, 2)]
            };
            assert_eq!(*frame, want, "frame {at}");
        }
        // Not read from the card yet.
        assert_eq!(history.take(1_190, 40, 0, 2, &mut out), 10);
        assert_eq!(out[18..20], [output(1_199, 0), output(1_199, 1)]);
        assert!(out[20..].iter().all(|&s| s == 0.0));
        // Channels the card's output does not have.
        out.fill(9.0);
        assert_eq!(history.take(1_100, 40, 3, 2, &mut out), 0);
        assert!(out.iter().all(|&s| s == 0.0));
        // Negative frames are never held.
        assert_eq!(history.take(-20, 40, 0, 2, &mut out), 0);
        // Nor frames past the last a frame number can name.
        out.fill(9.0);
        assert_eq!(history.take(i64::MAX - 5, 40, 0, 2, &mut out), 0);
        assert!(out.iter().all(|&s| s == 0.0));

        // Pushed on until the first frames are too old.
        let mut at = 1_200u64;
        while at < 1_000 + HISTORY_FRAMES as u64 + 500 {
            history.push(at, 4, &outputs(at, 480, 4));
            at += 480;
        }
        let oldest = at - HISTORY_FRAMES as u64;
        out.fill(9.0);
        assert_eq!(history.take(oldest as i64 - 10, 40, 0, 2, &mut out), 30);
        assert!(out[..20].iter().all(|&s| s == 0.0));
        assert_eq!(out[20..22], [output(oldest, 0), output(oldest, 1)]);
        assert_eq!(
            out[78..80],
            [output(oldest + 29, 0), output(oldest + 29, 1)]
        );
        // One push longer than the history keeps its end.
        history.push(at, 4, &outputs(at, HISTORY_FRAMES + 100, 4));
        let end = at + HISTORY_FRAMES as u64 + 100;
        assert_eq!(
            history.take(
                (end - HISTORY_FRAMES as u64) as i64 - 1,
                2,
                0,
                2,
                &mut out[..4]
            ),
            1
        );
        assert_eq!(
            out[..4],
            [
                0.0,
                0.0,
                output(end - HISTORY_FRAMES as u64, 0),
                output(end - HISTORY_FRAMES as u64, 1)
            ]
        );
        assert_eq!(history.samples.capacity(), capacity);
    }

    /// Frames the card had lost before they were read are silence and not
    /// real; those before and after them stay what they were.
    #[test]
    fn history_tells_what_the_card_had_lost() {
        let mut history = OutputHistory::new(2, 1_000);
        history.push(5_000, 2, &outputs(5_000, 100, 2));
        history.push_lost(5_100, 2, 300);
        history.push(5_400, 2, &outputs(5_400, 100, 2));
        let mut out = vec![9.0f32; 500 * 2];
        assert_eq!(history.take_each(5_000, 500, &[1, 0], &mut out), 200);
        for (at, frame) in (5_000..).zip(out.as_chunks::<2>().0) {
            let want = match (5_100..5_400).contains(&at) {
                true => [0.0, 0.0],
                false => [output(at, 1), output(at, 0)],
            };
            assert_eq!(*frame, want, "frame {at}");
        }
        assert_eq!(history.take(5_000, 500, 0, 2, &mut out), 200);
        // The slots are the card's again once written, a whole round on.
        history.push(5_500, 2, &outputs(5_500, 700, 2));
        assert_eq!(history.take(5_400, 500, 0, 2, &mut out), 500);
        // More lost than it holds: nothing is.
        history.push_lost(6_200, 2, 5_000);
        assert_eq!(history.take(10_300, 500, 0, 2, &mut out), 0);
        assert_eq!(history.samples.len() + history.real.len(), 3_000);
    }

    #[test]
    fn history_restarts_on_a_gap_or_a_new_width() {
        let mut history = OutputHistory::new(256, HISTORY_FRAMES);
        let capacity = history.samples.capacity();
        let mut out = vec![9.0f32; 20 * 2];
        history.push(0, 256, &outputs(0, 100, 256));
        assert_eq!(history.take(80, 20, 254, 2, &mut out), 20);
        assert_eq!(out[..2], [output(80, 254), output(80, 255)]);
        // A new width restarts at its first frame.
        history.push(100, 2, &outputs(100, 100, 2));
        assert_eq!(history.take(90, 20, 0, 2, &mut out), 10);
        assert!(out[..20].iter().all(|&s| s == 0.0));
        assert_eq!(out[20..22], [output(100, 0), output(100, 1)]);
        assert_eq!(history.take(100, 20, 254, 2, &mut out), 0);
        // A gap restarts too: what came before is gone.
        history.push(500, 2, &outputs(500, 100, 2));
        assert_eq!(history.take(190, 20, 0, 2, &mut out), 0);
        assert_eq!(history.take(500, 20, 0, 2, &mut out), 20);
        assert_eq!(out[38..40], [output(519, 0), output(519, 1)]);
        assert_eq!(history.samples.capacity(), capacity);
        // Too wide for the history: nothing is held.
        let mut small = OutputHistory::new(2, HISTORY_FRAMES);
        small.push(0, 4, &outputs(0, 10, 4));
        assert_eq!(small.take(0, 10, 0, 2, &mut out[..20]), 0);
    }

    /// A feed read as the engine reads it (each 1 ms pass writes the card
    /// up to its input lead ahead, a feed's frames taken its delay behind
    /// the card's), against packets that arrive a packet after their first
    /// frame plus `late` frames (the sender's wake, the trip, the two
    /// clocks' difference). Gives the card frames written as silence, and
    /// whether every read said how far it had read (so a packet stored
    /// after it is counted late). The feed's packets are `feed_packet`
    /// frames (0: the card's, not said to the feed). Media and card frames
    /// are one here.
    fn feed_read_by_passes(
        rate: u32,
        input_lead: u32,
        feed_packet: u32,
        late: u64,
    ) -> (Vec<u64>, bool) {
        feed_read_by_passes_told(rate, input_lead, feed_packet, true, late)
    }

    /// [`feed_read_by_passes`], the feed told its packet length or not
    /// (`told`).
    fn feed_read_by_passes_told(
        rate: u32,
        input_lead: u32,
        feed_packet: u32,
        told: bool,
        late: u64,
    ) -> (Vec<u64>, bool) {
        let feed_packet_told = if told { feed_packet } else { 0 };
        let format = crate::rules::CardFormat::new(rate, 1000).unwrap();
        let card_packet = format.packet_frames();
        let packet = u64::from(if feed_packet == 0 {
            card_packet
        } else {
            feed_packet
        });
        let feed_least = feed_least_delay(
            crate::rt::least_delay(input_lead, format),
            card_packet,
            feed_packet_told,
        );
        // The default delay: 10 ms.
        let delay = format.frames_in_ms(10.0);
        let (mut writer, reader) = ring(2, 8192);
        let media = MediaClock {
            sample_rate: rate,
            offset: 0,
        };
        let mut feeds =
            [InputFeed::span(0, 2, reader, media, delay).with_packet_frames(feed_packet_told)];
        let line = locked(0);
        let mut block = vec![0.0f32; 960 * 2];
        let mut scratch = vec![0.0f32; 960 * 2];
        let pass = f64::from(rate) / 1000.0;
        let mut arrived = 0u64;
        let mut next_in: Option<u64> = None;
        let mut silent = Vec::new();
        let mut marked = true;
        for k in 0..1000 {
            // An odd phase, so the passes fall all over the packets.
            let now = 20_000.0 + 0.37 * pass + k as f64 * pass;
            // Every packet arrived by now, in order.
            while (arrived + 1) * packet + late <= now as u64 {
                let from = arrived * packet;
                let samples: Vec<f32> = (from..from + packet)
                    .flat_map(|ts| [value(0, ts as u32, 0), value(0, ts as u32, 1)])
                    .collect();
                writer.put(from as u32, &samples);
                arrived += 1;
            }
            let present = now as u64;
            let to = present + u64::from(input_lead);
            let from = next_in.unwrap_or(to);
            if from < to {
                let n = (to - from) as usize;
                let out = &mut block[..n * 2];
                let least = crate::rt::least_delay(input_lead, format);
                assemble_inputs(
                    &line,
                    &mut feeds,
                    2,
                    from,
                    n,
                    out,
                    &mut scratch,
                    least,
                    card_packet,
                );
                for (i, frame) in out.as_chunks::<2>().0.iter().enumerate() {
                    if frame[0] == 0.0 {
                        silent.push(from + i as u64);
                    }
                }
                let read_to = (to - u64::from(delay.max(feed_least))) as u32;
                marked &= writer.played() == Some(read_to);
            }
            next_in = Some(to);
        }
        (silent, marked)
    }

    /// The bridge reads a feed's ring itself, not through a playout, so it
    /// says itself how far it has read: a packet stored behind that, whose
    /// frames went to the card as silence, is then counted late
    /// (`ReceiveCounts::late`) rather than kept without a word, which is
    /// how the bench's silent frames went unseen.
    #[test]
    fn each_read_of_a_feed_says_how_far_it_has_read() {
        for rate in [44_100, 48_000] {
            let (_, marked) = feed_read_by_passes(rate, 336, 0, 0);
            assert!(marked, "{rate} Hz: a read did not say how far it read");
        }
    }

    /// The bench's silent runs: on a card of PipeWire's input lead (a cycle
    /// of 5 packets and two more, 336 frames) at 44.1 kHz, a feed at the
    /// default 10 ms (441 frames) was read 105 frames behind the card's
    /// present, so a packet's last frame had 57 frames (1.3 ms) to be late
    /// by; a packet 1.5 ms late was read before it came, its frames silent.
    /// At 48 kHz the same delay left 2 ms, and the same lateness was
    /// heard. The least delay now leaves 2 ms after a packet of the card's
    /// packet time, at every rate.
    #[test]
    fn a_packet_late_by_1_5_ms_is_heard_at_44_1_khz_as_at_48_khz() {
        for rate in [44_100, 48_000] {
            let late = u64::from(rate) * 15 / 10_000;
            let (silent, _) = feed_read_by_passes(rate, 336, 0, late);
            assert!(
                silent.is_empty(),
                "{rate} Hz: {} card frames silent, first {:?}",
                silent.len(),
                silent.first()
            );
            // The control: the model does make silence of a packet later
            // than the room (3 ms, past the 2 ms after the packet).
            let late = u64::from(rate) * 3 / 1_000;
            let (silent, _) = feed_read_by_passes(rate, 336, 0, late);
            assert!(
                !silent.is_empty(),
                "{rate} Hz: a packet 3 ms late was heard"
            );
        }
    }

    /// After the stream restarts, the feed (still read by the old stream's
    /// media clock until it is made again) says nothing of how far it read,
    /// so that the new stream's packets are not counted late against the
    /// old stream's positions; a feed made after the restart says again.
    #[test]
    fn a_feed_says_nothing_of_its_reads_after_the_stream_restarted() {
        let (mut writer, reader) = ring(2, 4096);
        writer.put(0, &[0.5; 2 * 480]);
        let media = MediaClock {
            sample_rate: 48_000,
            offset: 0,
        };
        let mut feeds = [InputFeed::span(0, 2, reader.clone(), media, 480)];
        let mut block = vec![0.0f32; 48 * 2];
        let mut scratch = vec![0.0f32; 48 * 2];
        let line = locked(0);
        let mut read = |feeds: &mut [InputFeed], first: u64| {
            assemble_inputs(&line, feeds, 2, first, 48, &mut block, &mut scratch, 0, 48);
        };
        read(&mut feeds, 480);
        assert_eq!(writer.played(), Some(48));
        writer.note_restart();
        writer.reset();
        read(&mut feeds, 528);
        assert_eq!(writer.played(), None);
        let mut feeds = [InputFeed::span(0, 2, reader, media, 480)];
        read(&mut feeds, 576);
        assert_eq!(writer.played(), Some(144));
    }

    /// A feed sent in packets longer than the card's (4 ms, 192 frames at
    /// 48 kHz) was read at the card's least delay, which counts the card's
    /// own packet: on PipeWire's card at the default 10 ms that left 480 -
    /// 336 - 192 = -48 frames after a packet's last frame, so every packet
    /// was read before it had all come. The least delay is moved back by
    /// the difference (480 + 144 = 624 frames), so a 4 ms feed packet 1.5 ms
    /// late is heard, on PipeWire's card's lead and on the Mac's, at 48
    /// and 44.1 kHz; and the control: 5 ms late, past the room, is not.
    #[test]
    fn a_feed_in_packets_longer_than_the_cards_keeps_the_room() {
        assert_eq!(feed_least_delay(480, 48, 192), 624);
        assert_eq!(feed_least_delay(480, 48, 48), 480);
        assert_eq!(feed_least_delay(480, 48, 12), 480);
        assert_eq!(feed_least_delay(480, 48, 0), 480);
        // PipeWire's card's lead, and the Mac card's (its default, 3 ms:
        // `anyway_card::DEFAULT_INPUT_LEAD`, a macOS-only crate here).
        for lead in [336, 144] {
            for rate in [44_100, 48_000] {
                // 4 ms at the rate, as AES67 counts it (192 frames at
                // 44.1 kHz too).
                let packet = 192;
                let late = u64::from(rate) * 15 / 10_000;
                let (silent, marked) = feed_read_by_passes(rate, lead, packet, late);
                assert!(
                    silent.is_empty(),
                    "lead {lead}, {rate} Hz: {} card frames silent, first {:?}",
                    silent.len(),
                    silent.first()
                );
                assert!(marked, "lead {lead}, {rate} Hz: a read was not said");
                // Past the room in every case (the Mac's lead leaves 3 ms
                // at 48 kHz, its default delay of 10 ms binding).
                let late = u64::from(rate) * 5 / 1_000;
                let (silent, _) = feed_read_by_passes(rate, lead, packet, late);
                assert!(
                    !silent.is_empty(),
                    "lead {lead}, {rate} Hz: 5 ms late heard"
                );
            }
        }
    }

    /// Without the feed's packet length (the old rule, or a feed not told
    /// it), the same 4 ms feed on PipeWire's card at 48 kHz is silent even
    /// with its packets on time: the floor's side of the test above.
    #[test]
    fn a_feed_in_longer_packets_read_at_the_cards_least_delay_is_silent() {
        let (silent, _) = feed_read_by_passes_told(48_000, 336, 192, false, 0);
        assert!(!silent.is_empty());
        let (silent, _) = feed_read_by_passes_told(48_000, 336, 192, true, 0);
        assert!(silent.is_empty());
    }
}
