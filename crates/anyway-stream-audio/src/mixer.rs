// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! Several received streams played on one output, each on chosen channels.
//!
//! [`Mixer::render`] is what a sound card's callback runs: once per block it
//! plays every feed as [`crate::start_playback`] plays its one stream, and
//! sums each into the output channels its map names. A feed added on an
//! output another feed holds crossfades with it there once its first audio
//! plays. It needs no sound card, so it can be driven block by block from
//! a test.
//!
//! Feeds come and go through a channel of [`MixerCommand`]s. Everything a
//! feed needs is set aside by [`feed_state`] before it is sent, and a feed
//! that is done with is sent back out on the retired channel rather than
//! dropped, so the callback, once running, asks for no memory and frees
//! none. The channels are `std::sync::mpsc::sync_channel`s; it takes no lock
//! only if they are used as [`Mixer::new`] says. Sending and receiving on a
//! bounded channel asks for no memory.
//!
//! A feed added to a card that has run for 200 ms starts at once: the mixer
//! remembers what the card asks for (see `card.rs`), and the feed counts what
//! its buffer holds of the stream already. On a card just opened it listens
//! first, for what is left of the 200 ms.
//!
//! What plays on an output goes on until the feed that is to take it over has
//! audio there, however long that takes ([`PlayerStats::start`] says when it
//! has happened): see `FeedState::begins`.

use std::fmt;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::mpsc::{Receiver, SyncSender, TrySendError};
use std::sync::Arc;

use anyway_stream::anchor::{Anchor, MediaAnchor};
use anyway_stream::clock::{ClockModel, ClockSource, MediaClock};
use anyway_stream::playout::{LinkOffset, OffsetStep, Playout};
use anyway_stream::ring::RingReader;
use anyway_stream::sleep;

use crate::card::{card_need, CardMemory};
use crate::{FeedStart, PlayerStats, NOT_KNOWN, RESERVED_FRAMES};

/// The most feeds one mixer plays; another is refused.
pub const MAX_FEEDS: usize = 64;

/// How long a feed takes to fade in or out, and to take an output over from
/// the feeds before it. Long enough, along [`fade_curve`], that a changeover
/// between unrelated sounds has no click; chosen by ear, against others.
const FADE_MS: u32 = 5;

/// How much less than its delay allows for the newest audio may be ahead of a
/// feed that begins, beyond how late packets are known to run: their length,
/// and their way. More, and its stream may be in a gap.
const RECENT_MS: u32 = 5;
/// How far ahead of its first block a feed looks for a hole, at most.
const LOOK_MS: u32 = 60;

/// No packet for so long is a gap: longer than the bunches a wireless network
/// brings them in (100 ms and a little).
const GAP_MS: u32 = 250;
/// How long the packets of a feed that is never whole have to come, with no
/// gap, until it takes its outputs as it is.
const POOR_MS: u32 = 2_000;
/// Of so much of such a stream, half has to be there. What came before counts
/// for half as much each time it is through.
const SHARE_MS: u32 = 1_000;
/// No packet for so long, and nobody waits for what a feed plays any more: the
/// receiver takes the stream for stopped by then
/// ([`anyway_stream::receiver::STOPPED_AFTER_NS`]), and a network that came
/// back would have brought it.
const DEAD_MS: u32 = (anyway_stream::receiver::STOPPED_AFTER_NS / 1_000_000) as u32;

/// What another feed is on an output that a new one is to take.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Cover {
    /// There is none.
    Nobody,
    /// One whose stream has stopped ([`DEAD_MS`]).
    Dead,
    /// One that is heard.
    Heard,
}

/// The gains of a feed fading in, a frame at a time: a raised cosine, each
/// frame at its middle, so that it runs the same both ways and what is left
/// to the feed before (1 less the gain) is the same curve down. The two add
/// up to 1: the same signal on both feeds is heard unchanged, and unrelated
/// ones dip by 3 dB in the middle.
fn fade_curve(device_rate: u32) -> Box<[f32]> {
    let frames = (device_rate * FADE_MS / 1000).max(1);
    let gain = |frame| {
        let through = (f64::from(frame) + 0.5) / f64::from(frames);
        (0.5 - 0.5 * (std::f64::consts::PI * through).cos()) as f32
    };
    (0..frames).map(gain).collect()
}

/// What a feed plays and where. `#[non_exhaustive]`: build one with
/// [`FeedConfig::new`] and set the fields it leaves at a default.
#[non_exhaustive]
pub struct FeedConfig {
    /// Where the stream's audio is read from.
    pub reader: RingReader,
    /// The clock that maps local time to the stream's PTP time. When it
    /// gives no model the feed plays silence.
    pub clock: Arc<dyn ClockSource>,
    /// How late packets are running, in frames (see
    /// [`crate::start_playback`]).
    pub running_late: Arc<AtomicU32>,
    /// The stream's media clock: its sample rate and offset.
    pub media: MediaClock,
    /// How far behind the media clock the stream is played, to cover the
    /// network and the card (see [`LinkOffset`]).
    pub link_offset: LinkOffset,
    /// Channels in the stream.
    pub stream_channels: usize,
    /// One entry for each output channel of the device: the stream channel
    /// that feeds it, or `None` to leave it alone. One stream channel may
    /// feed several outputs (`[Some(0), Some(0)]` plays a mono stream on
    /// both channels of a stereo device).
    pub map: Vec<Option<u16>>,
}

impl FeedConfig {
    /// A feed of `stream_channels` channels read from `reader`, timed by
    /// `clock` and played at `media` behind it by `link_offset`, its stream
    /// channels sent to the device's outputs by `map`. The lateness is
    /// [`FeedConfig::running_late`], a fresh counter at zero: replace it
    /// with the one the receive keeps when the clock is not the network's.
    pub fn new(
        reader: RingReader,
        clock: Arc<dyn ClockSource>,
        media: MediaClock,
        link_offset: LinkOffset,
        stream_channels: usize,
        map: Vec<Option<u16>>,
    ) -> Self {
        FeedConfig {
            reader,
            clock,
            running_late: Arc::new(AtomicU32::new(0)),
            media,
            link_offset,
            stream_channels,
            map,
        }
    }
}

/// Names a feed to the mixer.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct FeedId(pub u32);

/// Up to [`MAX_FEEDS`] feeds a [`MixerCommand`] is for, held in place: the
/// callback that reads the command frees nothing.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct FeedSet {
    ids: [FeedId; MAX_FEEDS],
    len: usize,
}

impl FeedSet {
    /// These feeds; `None` if they are more than [`MAX_FEEDS`].
    pub fn new(feeds: &[FeedId]) -> Option<FeedSet> {
        let mut ids = [FeedId(0); MAX_FEEDS];
        ids.get_mut(..feeds.len())?.copy_from_slice(feeds);
        let len = feeds.len();
        Some(FeedSet { ids, len })
    }

    /// The feeds.
    pub fn ids(&self) -> &[FeedId] {
        &self.ids[..self.len]
    }
}

impl fmt::Debug for FeedSet {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_set().entries(self.ids()).finish()
    }
}

/// What a mixer is told between blocks.
#[derive(Debug)]
#[non_exhaustive]
// In place on purpose: a box would be freed by the callback.
#[allow(clippy::large_enum_variant)]
pub enum MixerCommand {
    /// Starts playing a feed. One whose id is already playing, one beyond
    /// [`MAX_FEEDS`], or one made for another device is retired at once.
    Add(FeedId, Box<FeedState>),
    /// Fades a feed out and then retires it. A feed that is silent (it
    /// takes nothing, or has not begun to sound) goes at once, and gives
    /// its place back in the same block.
    ///
    /// To change from one feed to another, add the new one and remove the
    /// old once [`PlayerStats::start`] says that the new one has begun:
    /// until then the old one is what is heard. Removed before, it fades
    /// out then and there, into silence unless the new one begins in that
    /// very block.
    Remove(FeedId),
    /// Takes a feed out as if it had never been added, if nothing of it has
    /// been heard yet: the feeds before it keep their outputs. One that has
    /// begun to sound, or is fading in, plays on. Which of the two it was,
    /// [`PlayerStats::start`] says a few blocks later. Only the mixer can
    /// tell: a feed may begin in any block.
    RemoveUnheard(FeedId),
    /// Allows the network of these feeds this many microseconds, if that
    /// makes their delay shorter ([`LinkOffset::can_lower`]). The delay
    /// comes down 1 ms in 2 s, with no gap.
    ///
    /// All of them come down by the same time, the most that every one of
    /// them can, and in the same blocks: feeds that were in step stay so,
    /// on the way too. If one cannot come down (its card still being
    /// learned, an offset that was chosen, one for two legs), none does.
    /// Feeds told in separate commands can end apart, by milliseconds, as
    /// each comes down by what it can. Ids that are not playing here are
    /// passed over.
    ///
    /// A feed held on the way (see [`FeedState::anchor_to`]) goes straight to
    /// the end when it plays again, and is ahead of the others until they
    /// are there.
    LowerNetwork(FeedSet, u32),
}

/// A feed made ready to play: its configuration and all the memory it
/// will need. Made by [`feed_state`], outside the sound card's callback.
pub struct FeedState {
    id: Option<FeedId>,
    reader: RingReader,
    clock: Arc<dyn ClockSource>,
    running_late: Arc<AtomicU32>,
    media: MediaClock,
    link_offset: LinkOffset,
    stream_channels: usize,
    map: Vec<Option<u16>>,
    device_channels: usize,
    device_rate: u32,
    rate_ratio: f64,
    playout: Playout,
    scratch: Vec<f32>,
    model: Option<ClockModel>,
    /// The newest frame received as of the block before, to tell a stream
    /// that is late from one that has stopped.
    last_newest: Option<u32>,
    stats: Arc<PlayerStats>,
    /// The gains of a fade, worked out beforehand (see [`fade_curve`]).
    fade: Box<[f32]>,
    /// How far the feed has faded in, in frames of a fade: 0 is silent, all
    /// of them full. Back down once it is being removed.
    level: usize,
    /// The ring's head when it was first seen to have one: every frame
    /// from there on was received after the stream began.
    first_head: Option<u32>,
    /// Whether the link offset was told what the mixer knows of the card.
    card_told: bool,
    /// Whether the feed has played audio, and so is fading in.
    started: bool,
    /// Stream frames of blocks played for it with a clock, until it starts.
    waited: u32,
    /// Stream frames since its last packet came (the most there is before it
    /// has seen one come), and, until it starts, those for which its packets
    /// have come with no gap ([`GAP_MS`]).
    no_packet: u32,
    comes: u32,
    /// Of the frames its stream moved on by lately ([`SHARE_MS`]), without
    /// gaps, until it starts: those that came, and all.
    share: (u32, u32),
    /// The newest frame received, as of the block before.
    last_head: Option<u32>,
    /// Whether this block's play gave the feed its first audio: earlier
    /// feeds on its outputs start fading out now.
    just_started: bool,
    /// Whether this block's play gave anything to mix.
    sounding: bool,
    /// Whether the feed is fading out, to be retired.
    removing: bool,
    /// Whether the feed is taking its outputs over from the feeds before it,
    /// and for how many frames it has been. What it takes stays taken, so
    /// this goes on to the end even if the feed is removed meanwhile.
    taking: bool,
    taken_frames: usize,
    /// The outputs that later feeds have taken for good, by output channel:
    /// the feed is not heard there any more, and takes nothing there.
    lost: Vec<bool>,
    /// The outputs a later feed began to take in the very block in which this
    /// one was removed: that change is its fade there, and it has none of its
    /// own.
    given: Vec<bool>,
    /// Where the stream's media clock offset, and whether it may be played,
    /// come from, if it can change (see [`FeedState::anchor_to`]), and what
    /// it last said.
    anchor: Option<(MediaAnchor, Anchor)>,
    /// The stream's restarts as last seen, to tell the link offset of one.
    restarts: u64,
    /// Stream frames of blocks since the newest frame received last moved
    /// on (a stall), and of blocks held: how long a discontinuity took.
    quiet_frames: u32,
    held_frames: u32,
    /// The previous block's local time and device frames, to tell how the
    /// callback's time moved against the frames it played.
    last_block: Option<(i64, usize)>,
    /// After a sleep, the stream frames held since the stream was checked
    /// again (see [`FeedState::play`]); `None` when not waking.
    waking: Option<u32>,
    /// Whether the hold under way in `waking` is for the interface having
    /// been away rather than a sleep: its silence is that cause.
    waking_from_away: bool,
}

impl FeedState {
    /// What the feed is doing, readable from another thread.
    pub fn stats(&self) -> Arc<PlayerStats> {
        self.stats.clone()
    }

    /// The id it was added under, once it has been sent to a mixer.
    pub fn id(&self) -> Option<FeedId> {
        self.id
    }

    /// Plays the stream by `anchor` from now on: its offset in place of
    /// the one in [`FeedConfig::media`], silence while it holds playback
    /// (counted as [`anyway_stream::delivery::SilenceCause::AwaitingDescription`],
    /// or [`anyway_stream::delivery::SilenceCause::Sleep`] after the machine
    /// slept until the stream is checked again, and nothing read or
    /// steered meanwhile), and one jump, counted as a resync, each time it
    /// re-anchors. Call before sending the feed to a
    /// mixer; the callback reads it without a lock.
    pub fn anchor_to(&mut self, anchor: MediaAnchor) {
        let now = anchor.read();
        self.media.offset = now.offset;
        self.anchor = Some((anchor, now));
    }

    /// Runs one block of the feed's playout into its scratch space: the
    /// per-block logic of [`crate::start_playback`]'s callback, unchanged.
    /// Returns false when there is nothing to play yet (no clock, or the
    /// card still being learned). `cover` is what the feeds before it are on
    /// the outputs this one is to take.
    fn play(
        &mut self,
        frames: usize,
        play_local: i64,
        ahead: i64,
        known: &mut Known,
        cover: Cover,
    ) -> bool {
        let as_before = known.card.as_before();
        // How far the callback's time moved beyond the frames played
        // since the block before: said with a resync made in this block.
        let callback_moved = self
            .last_block
            .replace((play_local, frames))
            .map(|(at, played)| {
                play_local - at - played as i64 * 1_000_000_000 / self.device_rate as i64
            });
        // The stream restarted, or was re-anchored: the blocks around it
        // say nothing of the network, and a raise of the offset made from
        // them is undone.
        let stream_block = (frames as f64 * self.rate_ratio).ceil() as u32;
        let (restarts, _) = self.reader.restarts();
        if restarts != self.restarts {
            self.restarts = restarts;
            self.link_offset
                .discontinuity(self.quiet_frames.saturating_add(stream_block));
        }
        if let Some((anchor, last)) = &mut self.anchor {
            // Being written this instant: the last answer is as good.
            let now = anchor.try_read().unwrap_or(*last);
            if now.epoch != last.epoch {
                self.playout.resync();
                let took = self
                    .held_frames
                    .saturating_add(self.quiet_frames)
                    .saturating_add(stream_block);
                self.link_offset.discontinuity(took);
                self.held_frames = 0;
            }
            *last = now;
            self.media.offset = now.offset;
            // The machine slept and the stream has not been checked since:
            // the clock's time may be from before the sleep, so nothing is
            // read by it.
            // The interface the stream comes in on is away: nothing comes,
            // and its silence is that, not loss.
            if anchor.away() {
                // As after a sleep, the few packets after it is back are
                // waited for too (below).
                self.waking = Some(0);
                self.waking_from_away = true;
                self.held_frames = self.held_frames.saturating_add(stream_block);
                self.playout.deliver_away(frames, Some(play_local));
                return false;
            }
            if anchor.asleep(&now) {
                self.waking = Some(0);
                self.waking_from_away = false;
                self.held_frames = self.held_frames.saturating_add(stream_block);
                self.playout.deliver_asleep(frames, Some(play_local));
                return false;
            }
            if !now.playing {
                // Held for the stream's description: that is the cause
                // from here.
                self.waking = None;
                self.held_frames = self.held_frames.saturating_add(stream_block);
                self.playout.deliver_held(frames, Some(play_local));
                return false;
            }
            // Checked after a sleep, the stream holds only the few packets
            // that checked it: what the playout would read for a link
            // offset and the card's delay more was sent while asleep, and
            // its silence is the sleep's too.
            if let Some(waited) = self.waking {
                let delay = (ahead as f64 * self.media.sample_rate as f64 / 1e9).ceil() as u32;
                let reach = self.link_offset.frames() + delay + 2 * stream_block;
                if waited < reach {
                    self.waking = Some(waited.saturating_add(stream_block));
                    self.held_frames = self.held_frames.saturating_add(stream_block);
                    if self.waking_from_away {
                        self.playout.deliver_away(frames, Some(play_local));
                    } else {
                        self.playout.deliver_asleep(frames, Some(play_local));
                    }
                    return false;
                }
                self.waking = None;
                self.held_frames = 0;
            }
        }
        let media = self.media;
        let stream_channels = self.stream_channels;
        // Looked for from the first block on, settling or not, so that it
        // is as close as can be seen to the stream's first frame.
        if self.first_head.is_none() {
            self.first_head = self.reader.head();
        }
        // If the clock is being updated this instant, the last answer
        // is as good.
        // A clock that has gone away is carried on from the
        // last it gave; before the first, there is nothing to play to.
        // And whether the model was republished since, and how far that
        // moved PTP time here.
        let mut model_moved = None;
        if let Some(Some(latest)) = self.clock.try_clock() {
            if let Some(before) = self.model.filter(|before| *before != latest) {
                model_moved = Some(latest.ptp_ns(play_local) - before.ptp_ns(play_local));
            }
            self.model = Some(latest);
        }
        let Some(model) = self.model else {
            self.playout.deliver_silence(frames, Some(play_local));
            return false;
        };
        // What the card needs before audio can be late: its delay to
        // playing this block, the block, and the resampler's reach
        // ahead.
        let reach_ahead = self.playout.reach_ahead();
        let (card, block) = card_need(
            ahead,
            frames,
            media.sample_rate,
            self.device_rate,
            reach_ahead,
        );
        // Told at the feed's first block with a clock, not when it is added:
        // the card may have changed since.
        if !std::mem::replace(&mut self.card_told, true)
            && !as_before
            && known.clock_is(&self.clock, play_local.saturating_sub(ahead))
        {
            let rate = media.sample_rate;
            known.card.tell(&mut self.link_offset, rate, reach_ahead);
        }
        let newest = self.reader.head();
        // Seen to move: what is there at the first look may be old.
        let came = matches!((self.last_head, newest), (Some(was), Some(now)) if was != now);
        if !self.started {
            self.count_share(newest);
        }
        self.no_packet = match came {
            true => 0,
            false => self.no_packet.saturating_add(block),
        };
        self.last_head = newest;
        if !self.started {
            self.waited = self.waited.saturating_add(block);
            self.comes = match self.no_packet < media.sample_rate / 1000 * GAP_MS {
                true => self.comes.saturating_add(block),
                false => 0,
            };
        }
        self.link_offset
            .glide_left(self.playout.stats().glide_frames);
        match self.link_offset.before_block(card, block) {
            OffsetStep::Settling => {
                self.playout.deliver_silence(frames, Some(play_local));
                return false;
            }
            OffsetStep::Play { raised } => {
                if raised {
                    self.playout.restart();
                }
            }
        }
        // Retimed (by PTP, or from the stream's own packets): the offset
        // allows the network what one made for that timing would.
        if let Some(stream_timed) = self.clock.stream_timed() {
            if self.link_offset.follow_timing(stream_timed) {
                self.playout.restart();
            }
        }
        // Packets that come in bunches need more than the card does.
        if self
            .link_offset
            .cover_network(self.running_late.load(Ordering::Relaxed))
        {
            self.playout.restart();
        }
        // A raise that the delay, still on its way down, covers.
        self.playout.glide(self.link_offset.take_glide());
        let offset = self.link_offset.frames();
        let (frame, fraction) = media.position(model.ptp_ns(play_local));
        let target = (media.timestamp(frame).wrapping_sub(offset), fraction);

        self.scratch.resize(frames * stream_channels, 0.0);
        // Before the block is read: what is held now, it reads.
        let head = self.reader.head().filter(|_| !self.started);
        self.playout
            .render_timed(&mut self.reader, target, &mut self.scratch, play_local);
        let newest = self.reader.head();
        let shared = &self.stats;
        shared
            .underrun_frames
            .store(self.reader.underrun_frames(), Ordering::Relaxed);
        if let (Some(newest), Some((next, _))) = (newest, self.playout.position()) {
            let needed = next.wrapping_add(self.playout.reach_ahead());
            let margin = newest.wrapping_sub(needed) as i32;
            let margin_us = margin as i64 * 1_000_000 / media.sample_rate as i64;
            shared.margin_us.fetch_min(margin_us, Ordering::Relaxed);
            // Late while the stream keeps arriving: move the offset
            // rather than play part of every block as silence.
            let arrived = newest.wrapping_sub(self.last_newest.unwrap_or(newest));
            self.last_newest = Some(newest);
            self.quiet_frames = match arrived {
                0 => self.quiet_frames.saturating_add(block),
                _ => 0,
            };
            if self.link_offset.after_block(margin, arrived, block) {
                self.playout.restart();
            }
            if let Some(worst) = self.link_offset.take_beyond_ceiling() {
                let worst_us = worst as i64 * 1_000_000 / media.sample_rate as i64;
                shared.late_beyond_us.fetch_max(worst_us, Ordering::Relaxed);
            }
        }
        // What it is now, on the way to a shorter one too.
        let left = self.playout.stats().glide_frames.round() as i64;
        let offset = i64::from(self.link_offset.frames()) + left;
        let offset_us = offset * 1_000_000 / media.sample_rate as i64;
        shared.offset_us.store(offset_us, Ordering::Relaxed);
        shared
            .offset_raises
            .store(self.link_offset.raises() as u64, Ordering::Relaxed);

        let s = self.playout.stats();
        shared
            .correction_ppb
            .store((s.correction_ppm * 1e3) as i64, Ordering::Relaxed);
        let error_us = s.error_frames * 1e6 / media.sample_rate as f64;
        shared.error_us.store(error_us as i64, Ordering::Relaxed);
        if s.resyncs != shared.resyncs.load(Ordering::Relaxed) {
            if let Some(resync) = self.playout.last_resync() {
                shared
                    .resync_ahead_us
                    .store(ahead / 1_000, Ordering::Relaxed);
                shared
                    .resync_callback_ns
                    .store(callback_moved.unwrap_or(NOT_KNOWN), Ordering::Relaxed);
                shared
                    .resync_model_ns
                    .store(model_moved.unwrap_or(NOT_KNOWN), Ordering::Relaxed);
                shared
                    .resync_ppb
                    .store((s.correction_ppm * 1e3) as i64, Ordering::Relaxed);
                shared
                    .last_resync_error_us
                    .store((resync.error_s * 1e6) as i64, Ordering::Relaxed);
                shared
                    .last_resync_rule
                    .store(resync.rule.code(), Ordering::Release);
            }
        }
        shared.resyncs.store(s.resyncs, Ordering::Relaxed);
        shared.gaps.store(s.gaps, Ordering::Relaxed);
        if !self.started && self.begins(card, block, head, cover, as_before) {
            self.started = true;
            self.just_started = true;
        }
        true
    }

    /// The stream has moved on to `newest`: counts what came of it. Before the
    /// block's time without a packet is counted, which says whether that was a
    /// gap. A jump of the timestamps is none of the stream's audio, and what was
    /// before it says nothing of what comes.
    fn count_share(&mut self, newest: Option<u32>) {
        let ms = self.media.sample_rate / 1000;
        let (Some(was), Some(now)) = (self.last_head, newest) else {
            return;
        };
        let on = now.wrapping_sub(was);
        if on == 0 || self.no_packet >= ms * GAP_MS {
            return;
        }
        if on > ms * SHARE_MS {
            self.share = (0, 0);
            return;
        }
        let (came, all) = &mut self.share;
        *came += self.reader.arrivals(was, on).0;
        *all += on;
        if *all >= ms * SHARE_MS {
            (*came, *all) = (*came / 2, *all / 2);
        }
    }

    /// Whether half of the stream's audio has come lately, to a millisecond.
    fn has_half(&self) -> bool {
        let ms = self.media.sample_rate / 1000;
        let (came, all) = self.share;
        all >= ms * SHARE_MS / 4 && 2 * came + ms >= all
    }

    /// Whether the block just played is the one the feed begins with: from
    /// here it fades in, and takes its outputs from the feeds before it.
    /// `card` is what the card needs for a block of `block` stream frames, and
    /// `head` was the newest frame before it was read.
    ///
    /// It begins as soon as the ring holds everything from what the block
    /// needs to the newest frame, and that is as new as the feed's delay
    /// allows for: of this stream since it last began, and of these channels.
    /// So nobody hears a fade over silence, nor a stream in a gap, whose
    /// audio ends just ahead.
    ///
    /// That is not to be had of every stream: one that loses packets all the
    /// time is never whole, and one that comes later than was allowed for is
    /// never so new. After 200 ms it is enough that the fade is whole, half
    /// of the block and of what is ahead is there, and packets still come.
    ///
    /// Nor does every stream ever have that: with regular loss, or a hair later
    /// than an allowance that is fixed (a pair's), no block is whole. Once its
    /// packets have come for 2 s with no gap, it is as good as it will be, and
    /// begins with any block that has some audio. Not at the end of a gap: the
    /// 2 s begin anew there. And not with less than half of its audio of late:
    /// a packet now and then is no stream to give a whole one up for.
    ///
    /// And where no other feed is heard that would be cut off (`cover`),
    /// 200 ms are enough by themselves once frames from before the feed are
    /// past: a stream that has stopped is then heard from its first packet on.
    /// Where one is, it goes on for as long as this takes. One whose own
    /// stream has died gives way after 200 ms too, but only to packets.
    fn begins(
        &self,
        card: u32,
        block: u32,
        head: Option<u32>,
        cover: Cover,
        as_before: bool,
    ) -> bool {
        let Some((next, _)) = self.playout.position() else {
            return false;
        };
        let block_start = next.wrapping_sub(block);
        let reach = self.playout.reach_ahead();
        // Twice the reach ahead: the reach behind is a frame less.
        let after = |first: u32| block_start.wrapping_sub(first) as i32 >= 2 * reach as i32;
        let by_time = self.first_head.is_some_and(after);
        if as_before {
            return by_time;
        }
        let ms = self.media.sample_rate / 1000;
        let waited = self.waited >= ms * LinkOffset::SETTLES_MS;
        let free = match cover {
            Cover::Nobody => true,
            Cover::Dead => self.no_packet < ms * GAP_MS,
            Cover::Heard => false,
        };
        if waited && free && by_time {
            return true;
        }
        let (Some(head), Some(first)) = (head, self.reader.held_from()) else {
            return false;
        };
        // `head` is the frame after the newest.
        let from = block_start.wrapping_sub(reach);
        let needs = block + 2 * reach;
        let ahead = head.wrapping_sub(from.wrapping_add(needs)) as i32;
        if !after(first) {
            return false;
        }
        let there = head.wrapping_sub(block_start) as i32;
        if self.comes >= ms * POOR_MS && there > 0 && self.has_half() {
            return self.reader.arrivals(block_start, block.min(there as u32)).0 > 0;
        }
        if ahead < 0 {
            return false;
        }
        let ahead = ahead as u32;
        let look = needs + ahead.min(ms * LOOK_MS);
        let held = |frames: u32| self.reader.arrivals(from, frames).0;
        // What there would be ahead if packets took no time.
        let allowed = self.link_offset.frames().saturating_sub(card);
        let late = self.running_late.load(Ordering::Relaxed);
        if ahead + late + ms * RECENT_MS >= allowed && held(look) == look {
            return true;
        }
        let fade = (2 * reach + ms * FADE_MS).min(needs);
        waited
            && self.quiet_frames <= ms * RECENT_MS
            && held(fade) == fade
            && 2 * held(needs) >= needs
            && 2 * held(look) >= look
    }

    /// Adds the block just played into `data` by the map, moving the fades
    /// on a frame at a time. Nearly every block has none to move: then each
    /// output the feed plays on is gone over by itself, for the same bits.
    fn mix_into(&mut self, data: &mut [f32]) {
        let audible = self.sounding && self.started;
        if !audible && self.removing {
            // Silent (its stream held, say), it has nothing left to fade.
            self.level = 0;
        }
        if !audible && !self.taking {
            return;
        }
        if self.removing || self.taking || self.level < self.fade.len() {
            return self.mix_fading(data, audible);
        }
        for (output, source_channel) in self.map.iter().enumerate() {
            let Some(source_channel) = source_channel.filter(|_| !self.lost[output]) else {
                continue;
            };
            let slots = data.iter_mut().skip(output).step_by(self.device_channels);
            let samples = self.scratch.iter().skip(usize::from(source_channel));
            for (slot, sample) in slots.zip(samples.step_by(self.stream_channels)) {
                *slot += *sample;
            }
        }
    }

    /// [`FeedState::mix_into`] while something fades. `data` holds what the
    /// feeds before this one are heard as: while it takes their outputs, it
    /// turns that whole sum down, whatever fades are under way in it, by as
    /// much as its own gain goes up. So any number of changes within one
    /// fade each go on from what is heard, and never add up to a swell.
    /// Not `audible` (its clock gone, say), it takes but adds nothing.
    fn mix_fading(&mut self, data: &mut [f32], audible: bool) {
        for (frame, out) in data.chunks_exact_mut(self.device_channels).enumerate() {
            let left = match self.fade.get(self.taken_frames) {
                Some(gain) if self.taking => {
                    self.taken_frames += 1;
                    1.0 - gain
                }
                _ if self.taking => 0.0,
                _ => 1.0,
            };
            let own = match (audible, self.removing) {
                (false, _) => 0.0,
                (true, true) if self.level == 0 => 0.0,
                (true, true) => {
                    self.level -= 1;
                    self.fade[self.level]
                }
                (true, false) => {
                    let gain = self.fade.get(self.level).copied();
                    self.level += usize::from(gain.is_some());
                    gain.unwrap_or(1.0)
                }
            };
            for (output, (slot, source_channel)) in out.iter_mut().zip(&self.map).enumerate() {
                let Some(source_channel) = source_channel.filter(|_| !self.lost[output]) else {
                    continue;
                };
                if self.taking {
                    *slot *= left;
                }
                if audible {
                    let at = frame * self.stream_channels + usize::from(source_channel);
                    // As long as its own fade would be, and no longer.
                    let given = self.given[output] && own > 0.0;
                    *slot += self.scratch[at] * if given { 1.0 } else { own };
                }
            }
        }
    }

    /// The most that `covers` says of the outputs it is to take.
    fn covered_by(&self, covers: &[Cover]) -> Cover {
        let outputs = self.map.iter().zip(covers);
        let taken = outputs.filter(|(source, _)| source.is_some());
        taken
            .map(|(_, cover)| *cover)
            .max()
            .unwrap_or(Cover::Nobody)
    }

    /// Says in `covers` what it is to the feeds after it.
    fn cover(&self, covers: &mut [Cover]) {
        if !self.started || !self.sounding || self.removing {
            return;
        }
        let dead = self.no_packet >= self.media.sample_rate / 1000 * DEAD_MS;
        let own = if dead { Cover::Dead } else { Cover::Heard };
        for (output, cover) in covers.iter_mut().enumerate() {
            if self.map[output].is_some() && !self.lost[output] {
                *cover = own.max(*cover);
            }
        }
    }

    /// Whether nothing of it has been heard yet, nor taken from others.
    fn unheard(&self) -> bool {
        self.level == 0 && self.taken_frames == 0
    }

    /// Whether it has faded out after being removed, and what it was taking
    /// is taken.
    fn finished(&self) -> bool {
        self.removing && self.level == 0 && !self.taking
    }
}

/// Gone with the output it waited in, or refused: it never begins.
impl Drop for FeedState {
    fn drop(&mut self) {
        self.stats.never_began();
    }
}

impl fmt::Debug for FeedState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("FeedState")
            .field("id", &self.id)
            .field("stream_channels", &self.stream_channels)
            .field("map", &self.map)
            .finish_non_exhaustive()
    }
}

/// Makes a feed ready to send to a mixer for a device of `device_channels`
/// channels at `device_rate`, setting aside all the memory it will need.
/// Refuses a map that names a channel the device does not have.
pub fn feed_state(
    config: FeedConfig,
    device_rate: u32,
    device_channels: usize,
) -> Result<Box<FeedState>, String> {
    let FeedConfig {
        reader,
        clock,
        running_late,
        media,
        link_offset,
        stream_channels,
        map,
    } = config;
    if stream_channels == 0 {
        return Err("a stream has to have at least one channel".into());
    }
    if map.len() != device_channels {
        return Err(format!(
            "the map has {} entries for a device of {device_channels} channels",
            map.len()
        ));
    }
    for (output, source) in map.iter().enumerate() {
        if let Some(source) = source.filter(|s| *s as usize >= stream_channels) {
            return Err(format!(
                "output channel {output} is mapped to stream channel {source}, \
                 but the stream has {stream_channels} channels"
            ));
        }
    }
    // Only the channels that go somewhere are read and resampled: each is
    // by itself, so what is heard is the same, and a stream of 64 of which
    // one is played costs what a mono one does.
    let mut played: Vec<u16> = map.iter().flatten().copied().collect();
    played.sort_unstable();
    played.dedup();
    let place = |channel: u16| played.binary_search(&channel).ok().map(|at| at as u16);
    let map: Vec<Option<u16>> = map.iter().map(|source| source.and_then(place)).collect();
    if played.is_empty() {
        played.push(0); // Nothing is heard; it is timed and counted as ever.
    }
    let reader = reader.of_channels(&played);
    let stream_channels = played.len();
    let playout = Playout::new(stream_channels, media.sample_rate, device_rate);
    let stats = Arc::new(PlayerStats {
        delivery: playout.delivery(),
        ..PlayerStats::default()
    });
    stats.margin_us.store(i64::MAX, Ordering::Relaxed);
    let model = clock.clock();
    Ok(Box::new(FeedState {
        id: None,
        reader,
        clock,
        running_late,
        media,
        link_offset,
        stream_channels,
        device_channels,
        device_rate,
        rate_ratio: media.sample_rate as f64 / device_rate as f64,
        playout,
        scratch: Vec::with_capacity(RESERVED_FRAMES * stream_channels),
        model,
        last_newest: None,
        stats,
        fade: fade_curve(device_rate),
        level: 0,
        first_head: None,
        card_told: false,
        started: false,
        waited: 0,
        no_packet: u32::MAX,
        comes: 0,
        share: (0, 0),
        last_head: None,
        just_started: false,
        sounding: false,
        removing: false,
        taking: false,
        taken_frames: 0,
        lost: vec![false; map.len()],
        given: vec![false; map.len()],
        map,
        anchor: None,
        restarts: 0,
        quiet_frames: 0,
        held_frames: 0,
        last_block: None,
        waking: None,
        waking_from_away: false,
    }))
}

/// What a mixer knows that its feeds begin with.
struct Known {
    /// What the card asked for lately, whatever played.
    card: CardMemory,
    /// The clocks new feeds asked about in this block, by address, and the
    /// answer: the feeds of one stream all begin by the same.
    clocks: Vec<(usize, bool)>,
}

impl Known {
    /// Whether `clock` can be played by at once, `now` (local time). A
    /// stream's own is listened to until it is 200 ms old: it goes to the
    /// earliest packets as they come, most in its first moments.
    fn clock_is(&mut self, clock: &Arc<dyn ClockSource>, now: i64) -> bool {
        let address = Arc::as_ptr(clock).cast::<()>() as usize;
        if let Some((_, said)) = self.clocks.iter().find(|(at, _)| *at == address) {
            return *said;
        }
        let said = match clock.began_ns() {
            Some(began) => {
                now.saturating_sub(began) >= i64::from(LinkOffset::SETTLES_MS) * 1_000_000
            }
            None => clock.stream_timed() != Some(true),
        };
        if self.clocks.len() < self.clocks.capacity() {
            self.clocks.push((address, said));
        }
        said
    }
}

/// Plays up to [`MAX_FEEDS`] feeds onto one output, each by its map.
pub struct Mixer {
    device_channels: usize,
    device_rate: u32,
    commands: Receiver<MixerCommand>,
    retired: SyncSender<Box<FeedState>>,
    // Boxed so that a feed comes and goes as the box it was made in: the
    // callback neither makes nor frees one.
    #[allow(clippy::vec_box)]
    feeds: Vec<Box<FeedState>>,
    /// Feeds done with that the retired channel had no room for yet,
    /// oldest first.
    #[allow(clippy::vec_box)]
    retiring: Vec<Box<FeedState>>,
    known: Known,
    /// What the feeds before one are on each output, while a block is played.
    covers: Vec<Cover>,
}

impl Mixer {
    /// A mixer for a device of `device_channels` channels at
    /// `device_rate`. Commands come in on `commands`; feeds it is done
    /// with, removed or refused, go out on `retired`, to be dropped by
    /// whoever receives them.
    ///
    /// [`Mixer::render`] uses only `try_recv` and `try_send` on them, but
    /// a channel still takes a lock to wake a thread blocked on its other
    /// end. So for render to take no lock:
    /// - both channels are made by `std::sync::mpsc::sync_channel` with a
    ///   capacity greater than 0 (a capacity of 0 locks on every operation,
    ///   and cannot be told from here);
    /// - whoever sends commands uses `try_send`, never `send`;
    /// - whoever drains `retired` polls it with `try_recv`, never `recv`
    ///   or `recv_timeout`.
    ///
    /// # Panics
    ///
    /// If `device_channels` is 0: a device needs at least one channel.
    pub fn new(
        device_channels: usize,
        device_rate: u32,
        commands: Receiver<MixerCommand>,
        retired: SyncSender<Box<FeedState>>,
    ) -> Mixer {
        assert!(
            device_channels > 0,
            "a mixer's device has to have at least one channel"
        );
        Mixer {
            device_channels,
            device_rate,
            commands,
            retired,
            feeds: Vec::with_capacity(MAX_FEEDS),
            retiring: Vec::with_capacity(MAX_FEEDS),
            known: Known {
                card: CardMemory::new(device_rate),
                clocks: Vec::with_capacity(MAX_FEEDS),
            },
            covers: vec![Cover::Nobody; device_channels],
        }
    }

    /// Brings the feeds of `set` down together: see
    /// [`MixerCommand::LowerNetwork`].
    fn lower_network(&mut self, set: &FeedSet, network_us: u32) {
        let named = |f: &FeedState| !f.removing && f.id.is_some_and(|id| set.ids().contains(&id));
        let down_s = self
            .feeds
            .iter()
            .filter(|feed| named(feed))
            .map(|feed| {
                let rate = f64::from(feed.media.sample_rate);
                let network = (f64::from(network_us) * rate / 1e6).ceil() as u32;
                let late = feed.running_late.load(Ordering::Relaxed);
                f64::from(feed.link_offset.can_lower(network, late)) / rate
            })
            .fold(f64::INFINITY, f64::min);
        if !down_s.is_finite() {
            return;
        }
        for feed in self.feeds.iter_mut().filter(|feed| named(feed)) {
            // To the nearest frame, and no more than it can.
            let down = (down_s * f64::from(feed.media.sample_rate) + 1e-6).floor() as u32;
            feed.link_offset.lower_by(down);
            feed.playout.glide(down as i32);
        }
    }

    /// Fills `data` (interleaved, the device's channel count) with every
    /// feed's audio. `play_local_ns` is the local time at which the
    /// block's first frame reaches the converter, `ahead_ns` how long from
    /// now that is. Asks for no memory and frees none for blocks of up to
    /// the reserved size, and takes no lock when the channels are used as
    /// [`Mixer::new`] says.
    pub fn render(&mut self, data: &mut [f32], play_local_ns: i64, ahead_ns: i64) {
        self.send_retired();
        // A refused feed has to have somewhere to wait if the retired
        // channel is full, so commands wait while there is no room.
        while self.retiring.len() < self.retiring.capacity() {
            match self.commands.try_recv() {
                Ok(MixerCommand::Add(id, feed)) => self.add(id, feed),
                Ok(MixerCommand::Remove(id)) => self.remove(id),
                Ok(MixerCommand::RemoveUnheard(id)) => {
                    let mut feeds = self.feeds.iter();
                    if feeds.any(|feed| feed.id == Some(id) && !feed.started) {
                        self.remove(id);
                    }
                }
                Ok(MixerCommand::LowerNetwork(set, network_us)) => {
                    self.lower_network(&set, network_us);
                }
                Err(_) => break,
            }
        }

        data.fill(0.0);
        let frames = data.len() / self.device_channels;
        let sleeps = sleep::monitor().poll();
        self.known
            .card
            .before_block(play_local_ns, ahead_ns, frames, sleeps);
        self.known.clocks.clear();
        self.covers.fill(Cover::Nobody);
        let any_waits = self.feeds.iter().any(|feed| !feed.started);
        for feed in &mut self.feeds {
            let cover = match feed.started {
                true => Cover::Nobody,
                false => feed.covered_by(&self.covers),
            };
            feed.sounding = feed.play(frames, play_local_ns, ahead_ns, &mut self.known, cover);
            if any_waits {
                feed.cover(&mut self.covers);
            }
        }
        self.known.card.after_block(play_local_ns, ahead_ns, frames);
        self.mix(data);
    }

    /// The block's second half: adds what each feed just played into
    /// `data`, silent so far, and retires the feeds that have faded out.
    fn mix(&mut self, data: &mut [f32]) {
        // A feed whose first audio plays now takes its outputs from the
        // feeds before it, which fade out on them as it fades in. Until
        // then they keep them, and they keep them for good if it never
        // plays, or is removed before it sounds. An earlier feed not heard
        // yet, for it has not started or starts in this very block, has
        // nothing to fade: it loses them at once.
        for index in 0..self.feeds.len() {
            let feed = &mut self.feeds[index];
            if std::mem::take(&mut feed.just_started) && !feed.removing {
                feed.taking = true;
                self.hand_over(index, FeedState::unheard);
                self.give(index);
            }
        }
        // In the order they came: each turns down what those before it put
        // there.
        for feed in &mut self.feeds {
            feed.mix_into(data);
        }
        for index in 0..self.feeds.len() {
            let feed = &mut self.feeds[index];
            if feed.taking && feed.taken_frames == feed.fade.len() {
                feed.taking = false;
                // Said only now, when nothing of the feeds before it is heard
                // there any more, and they and their channels can go.
                feed.stats.set_start(FeedStart::Began);
                self.hand_over(index, |_| true);
            }
        }

        let mut index = 0;
        while index < self.feeds.len() {
            if self.feeds[index].finished() && self.retiring.len() < self.retiring.capacity() {
                self.let_go(index);
            } else {
                index += 1;
            }
        }
    }

    /// Gives the outputs of the feed at `index` to it for good, from those
    /// before it that `from` picks.
    fn hand_over(&mut self, index: usize, from: impl Fn(&FeedState) -> bool) {
        let (earlier, rest) = self.feeds.split_at_mut(index);
        let feed = &rest[0];
        for other in earlier.iter_mut().filter(|other| from(other)) {
            for (output, lost) in other.lost.iter_mut().enumerate() {
                *lost |= feed.map[output].is_some() && !feed.lost[output];
            }
        }
    }

    /// The feed at `index` begins to take its outputs now. One before it that
    /// was heard in full, and removed just now, gives them to it: both fades
    /// would else go one over the other, and the sound dip between them.
    fn give(&mut self, index: usize) {
        let (earlier, rest) = self.feeds.split_at_mut(index);
        let feed = &rest[0];
        for other in earlier {
            if other.removing && other.level == other.fade.len() {
                for (output, given) in other.given.iter_mut().enumerate() {
                    *given |= feed.map[output].is_some() && !feed.lost[output];
                }
            }
        }
    }

    /// Lets a feed go: once it has faded out if it is heard, or else at
    /// once, so that its place is free for a feed added right after. The
    /// caller makes sure there is room to keep it.
    fn remove(&mut self, id: FeedId) {
        let Some(index) = self.feeds.iter().position(|f| f.id == Some(id)) else {
            return;
        };
        let feed = &mut self.feeds[index];
        feed.removing = true;
        if !feed.sounding {
            feed.level = 0;
        }
        if feed.finished() {
            self.let_go(index);
        }
    }

    /// Takes out the feed at `index`, which is done with.
    fn let_go(&mut self, index: usize) {
        let mut feed = self.feeds.remove(index);
        feed.playout.end_silence();
        self.retire(feed);
    }

    fn add(&mut self, id: FeedId, mut feed: Box<FeedState>) {
        feed.id = Some(id);
        if self.feeds.len() >= MAX_FEEDS
            || feed.device_channels != self.device_channels
            || feed.device_rate != self.device_rate
            || self.feeds.iter().any(|f| f.id == Some(id))
        {
            self.retire(feed);
            return;
        }
        self.feeds.push(feed);
    }

    /// Sends a feed out, or keeps it to send on a later block, behind any
    /// already waiting. The caller makes sure there is room to keep it.
    fn retire(&mut self, feed: Box<FeedState>) {
        feed.stats.never_began();
        if !self.retiring.is_empty() {
            self.retiring.push(feed);
            return;
        }
        if let Err(TrySendError::Full(feed) | TrySendError::Disconnected(feed)) =
            self.retired.try_send(feed)
        {
            self.retiring.push(feed);
        }
    }

    fn send_retired(&mut self) {
        while !self.retiring.is_empty() {
            let feed = self.retiring.remove(0);
            if let Err(TrySendError::Full(feed) | TrySendError::Disconnected(feed)) =
                self.retired.try_send(feed)
            {
                self.retiring.insert(0, feed);
                return;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::f64::consts::TAU;
    use std::sync::atomic::AtomicBool;
    use std::sync::mpsc::{sync_channel, Receiver, SyncSender};

    use anyway_stream::clock::ClockModel;
    use anyway_stream::ring::{ring, RingWriter};
    use anyway_stream::stream_clock::SharedStreamClock;

    const RATE: u32 = 48_000;
    /// 10 ms: a whole number of cycles of both test tones.
    const BLOCK: usize = 480;
    const BLOCK_NS: i64 = 10_000_000;
    const AHEAD_NS: i64 = 5_000_000;
    /// 50 ms: well beyond what this card needs.
    const OFFSET: u32 = 2400;
    const PTP_START: i64 = 1_797_000_000_000_000_000;
    const MEDIA: MediaClock = MediaClock {
        sample_rate: RATE,
        offset: 0,
    };
    /// Blocks for a new feed to learn the card (200 ms) and fade in.
    const SETTLED: usize = 40;

    /// A sender of a cosine, writing a ring as packets would.
    struct Tone {
        writer: RingWriter,
        channels: usize,
        freq: f64,
        level: f32,
        next: i64,
    }

    impl Tone {
        fn write_until(&mut self, end: i64) {
            let mut samples = Vec::new();
            for frame in self.next..end {
                let cycles = frame.rem_euclid(RATE as i64) as f64 * self.freq / RATE as f64;
                let sample = (cycles * TAU).cos() as f32 * self.level;
                // Odd stream channels carry it upside down, so that which
                // stream channel an output plays can be seen.
                for channel in 0..self.channels {
                    samples.push(if channel % 2 == 1 { -sample } else { sample });
                }
            }
            if !samples.is_empty() {
                self.writer.put(MEDIA.timestamp(self.next), &samples);
            }
            self.next = self.next.max(end);
        }
    }

    /// A mixer driven as a sound card would drive it, with exact timing.
    struct Bench {
        mixer: Mixer,
        commands: SyncSender<MixerCommand>,
        retired: Receiver<Box<FeedState>>,
        clock: Arc<SharedStreamClock>,
        tones: Vec<Tone>,
        device_channels: usize,
        block: i64,
        /// What each output channel played.
        out: Vec<Vec<f32>>,
        /// How late each automatic feed is told its packets run.
        late: Vec<Arc<AtomicU32>>,
    }

    impl Bench {
        fn new(device_channels: usize) -> Self {
            Self::with_retired(device_channels, 128)
        }

        fn with_retired(device_channels: usize, retired_capacity: usize) -> Self {
            let (commands, command_rx) = sync_channel(128);
            let (retired_tx, retired) = sync_channel(retired_capacity);
            let clock = Arc::new(SharedStreamClock::new());
            clock.publish(Some(ClockModel::fixed(0, PTP_START)));
            Bench {
                mixer: Mixer::new(device_channels, RATE, command_rx, retired_tx),
                commands,
                retired,
                clock,
                tones: Vec::new(),
                device_channels,
                block: 0,
                out: vec![Vec::new(); device_channels],
                late: Vec::new(),
            }
        }

        /// A bench of one output playing one tone, and the tone's stats.
        fn with_one_tone() -> (Self, Arc<PlayerStats>) {
            let mut bench = Bench::new(1);
            let config = bench.config(1000.0, 0.5, 1, vec![Some(0)]);
            let feed = feed_state(config, RATE, 1).unwrap();
            let stats = feed.stats();
            bench
                .commands
                .try_send(MixerCommand::Add(FeedId(1), feed))
                .unwrap();
            (bench, stats)
        }

        fn now_frame(&self) -> i64 {
            MEDIA.frame(PTP_START + self.block * BLOCK_NS)
        }

        fn config(
            &mut self,
            freq: f64,
            level: f32,
            channels: usize,
            map: Vec<Option<u16>>,
        ) -> FeedConfig {
            let (writer, reader) = ring(channels, RATE as usize);
            self.tones.push(Tone {
                writer,
                channels,
                freq,
                level,
                next: self.now_frame(),
            });
            FeedConfig {
                reader,
                clock: self.clock.clone(),
                running_late: Arc::new(AtomicU32::new(0)),
                media: MEDIA,
                link_offset: LinkOffset::fixed(RATE, OFFSET),
                stream_channels: channels,
                map,
            }
        }

        fn add(&mut self, id: u32, freq: f64, level: f32, channels: usize, map: Vec<Option<u16>>) {
            let config = self.config(freq, level, channels, map);
            let feed = feed_state(config, RATE, self.device_channels).unwrap();
            self.commands
                .try_send(MixerCommand::Add(FeedId(id), feed))
                .unwrap();
        }

        /// The last tone added sends nothing until `blocks` blocks from now.
        fn start_late(&mut self, blocks: i64) {
            let start = self.now_frame() + blocks * BLOCK as i64;
            self.tones.last_mut().unwrap().next = start;
        }

        fn remove(&mut self, id: u32) {
            self.commands
                .try_send(MixerCommand::Remove(FeedId(id)))
                .unwrap();
        }

        /// Adds a feed of its own tone with an automatic offset of 10 ms
        /// for the network.
        fn add_automatic(&mut self, id: u32, map: Vec<Option<u16>>) -> Arc<PlayerStats> {
            let config = FeedConfig {
                link_offset: LinkOffset::automatic(RATE, 480),
                ..self.config(1000.0, 0.5, 1, map)
            };
            self.late.push(config.running_late.clone());
            let feed = feed_state(config, RATE, self.device_channels).unwrap();
            let stats = feed.stats();
            let add = MixerCommand::Add(FeedId(id), feed);
            self.commands.try_send(add).unwrap();
            stats
        }

        fn run(&mut self, blocks: usize) {
            self.run_ahead(blocks, AHEAD_NS);
        }

        /// Blocks on a card that plays each one `delay` ms after it asked for
        /// it, of audio that comes `late` ms after it was sent.
        fn run_slow(&mut self, blocks: usize, delay: i64, late: i64) {
            let ahead = delay * 1_000_000;
            let mut data = vec![0.0f32; BLOCK * self.device_channels];
            for _ in 0..blocks {
                let now = self.now_frame() - late * 48;
                self.tones.iter_mut().for_each(|t| t.write_until(now));
                let local = self.block * BLOCK_NS;
                self.mixer.render(&mut data, local + ahead, ahead);
                for (channel, out) in self.out.iter_mut().enumerate() {
                    out.extend(data.iter().skip(channel).step_by(self.device_channels));
                }
                self.block += 1;
            }
        }

        /// Blocks that reach the converter `ahead` after they are asked for,
        /// played at the time they always are.
        fn run_ahead(&mut self, blocks: usize, ahead: i64) {
            let mut data = vec![0.0f32; BLOCK * self.device_channels];
            for _ in 0..blocks {
                let local = self.block * BLOCK_NS;
                let now = self.now_frame();
                for tone in &mut self.tones {
                    tone.write_until(now);
                }
                // Whatever the buffer held before must not come out.
                data.fill(1.0);
                self.mixer.render(&mut data, local + AHEAD_NS, ahead);
                for (channel, out) in self.out.iter_mut().enumerate() {
                    out.extend(data.iter().skip(channel).step_by(self.device_channels));
                }
                self.block += 1;
            }
        }
    }

    /// The amplitude of a tone of freq Hz in samples that hold a whole
    /// number of its cycles.
    fn amplitude(samples: &[f32], freq: f64) -> f64 {
        let (mut re, mut im) = (0.0, 0.0);
        for (n, sample) in samples.iter().enumerate() {
            let phase = n as f64 * freq / RATE as f64 * TAU;
            re += *sample as f64 * phase.cos();
            im += *sample as f64 * phase.sin();
        }
        2.0 * (re * re + im * im).sqrt() / samples.len() as f64
    }

    fn db(amplitude: f64) -> f64 {
        20.0 * amplitude.log10()
    }

    /// The largest change between samples of a cosine of freq Hz.
    fn tone_step(freq: f64, level: f32) -> f32 {
        (level as f64 * 2.0 * (std::f64::consts::PI * freq / RATE as f64).sin()) as f32
    }

    /// Every millisecond from `from` on has a peak of at least `floor`.
    fn assert_no_gap(out: &[f32], from: usize, floor: f32) {
        for (ms, window) in out[from..].as_chunks::<48>().0.iter().enumerate() {
            let peak = window.iter().fold(0.0f32, |p, s| p.max(s.abs()));
            assert!(peak >= floor, "peak {peak} {ms} ms on");
        }
    }

    fn largest_step(samples: &[f32]) -> f32 {
        samples
            .windows(2)
            .map(|pair| (pair[1] - pair[0]).abs())
            .fold(0.0, f32::max)
    }

    /// Two channels of a stream of 8, one of them on two outputs, sound bit
    /// for bit as from a stream that has just the two; and a feed that plays
    /// one of 64 takes the room of a mono stream's.
    #[test]
    fn a_feed_reads_only_the_channels_it_plays_and_sounds_the_same() {
        let run = |channels: usize, map: [Option<u16>; 4]| {
            let mut bench = Bench::new(4);
            bench.add(1, 997.0, 0.5, channels, map.to_vec());
            bench.run(200);
            bench.out
        };
        let few = run(2, [Some(1), Some(0), None, Some(1)]);
        let many = run(8, [Some(5), Some(2), None, Some(5)]);
        assert!(few[0].iter().any(|s| *s != 0.0) && few[2].iter().all(|s| *s == 0.0));
        assert!(few == many, "the same samples on every output");
        let mut bench = Bench::new(2);
        let mut room = |channels: usize, map: [Option<u16>; 2]| {
            let config = bench.config(997.0, 0.5, channels, map.to_vec());
            let feed = feed_state(config, RATE, 2).unwrap();
            feed.playout.reserved_bytes() + feed.scratch.capacity() * 4
        };
        let mono = room(1, [Some(0), Some(0)]);
        assert_eq!(room(64, [Some(63), Some(63)]), mono);
        assert_eq!(room(64, [None, None]), mono);
    }

    #[test]
    fn two_feeds_play_on_their_own_channels() {
        let mut bench = Bench::new(4);
        bench.add(1, 1000.0, 0.5, 2, vec![Some(0), Some(1), None, None]);
        bench.add(2, 2000.0, 0.25, 2, vec![None, None, Some(0), Some(1)]);
        bench.run(SETTLED + 20);
        for (channel, out) in bench.out.iter().enumerate() {
            let last = &out[out.len() - 10 * BLOCK..];
            let (mine, level, other) = if channel < 2 {
                (1000.0, 0.5, 2000.0)
            } else {
                (2000.0, 0.25, 1000.0)
            };
            let error = db(amplitude(last, mine)) - db(level);
            assert!(error.abs() < 0.1, "channel {channel}: {error} dB off");
            let crosstalk = db(amplitude(last, other));
            assert!(crosstalk < -100.0, "channel {channel}: {crosstalk} dB");
        }
        // Each pair's second output plays its stream's second channel.
        for pair in [0, 2] {
            let (first, second) = (&bench.out[pair], &bench.out[pair + 1]);
            assert!(first.iter().zip(second).all(|(a, b)| *a == -*b));
        }
    }

    #[test]
    fn a_mono_stream_plays_on_every_output_it_is_mapped_to() {
        let mut bench = Bench::new(2);
        bench.add(1, 1000.0, 0.5, 1, vec![Some(0), Some(0)]);
        bench.run(SETTLED + 10);
        let last = &bench.out[0][bench.out[0].len() - 10 * BLOCK..];
        let error = db(amplitude(last, 1000.0)) - db(0.5);
        assert!(error.abs() < 0.1, "{error} dB off");
        assert!(bench.out[0] == bench.out[1], "the outputs differ");
    }

    #[test]
    fn a_removed_feed_fades_and_is_retired() {
        let mut bench = Bench::new(2);
        bench.add(1, 1000.0, 0.5, 1, vec![Some(0), None]);
        bench.run(SETTLED);
        let start = bench.out[0].len();
        bench.remove(1);
        bench.run(3);
        let out = &bench.out[0];
        let own = largest_step(&out[start - BLOCK..start]);
        assert!(own > 0.05, "the tone was not playing: {own}");
        let fade = largest_step(&out[start - 1..start + BLOCK]);
        let allowed = own + 1.0 / 480.0 + 1e-6;
        assert!(
            fade <= allowed,
            "step of {fade} in the fade, {allowed} allowed"
        );
        assert!(
            out[start + BLOCK..].iter().all(|s| *s == 0.0),
            "sound after the fade"
        );
        let feed = bench.retired.try_recv().expect("the feed was not retired");
        assert_eq!(feed.id(), Some(FeedId(1)));
    }

    #[test]
    fn adding_a_feed_does_not_disturb_another() {
        let mut alone = Bench::new(2);
        alone.add(1, 1000.0, 0.5, 1, vec![Some(0), None]);
        alone.run(30);
        alone.run(SETTLED + 20);

        let mut joined = Bench::new(2);
        joined.add(1, 1000.0, 0.5, 1, vec![Some(0), None]);
        joined.run(30);
        joined.add(2, 2000.0, 0.25, 1, vec![None, Some(0)]);
        joined.run(SETTLED + 20);

        assert!(amplitude(&alone.out[0][alone.out[0].len() - BLOCK..], 1000.0) > 0.4);
        let other = &joined.out[1];
        assert!(amplitude(&other[other.len() - BLOCK..], 2000.0) > 0.2);
        assert!(alone.out[0] == joined.out[0], "feed A's channel changed");
    }

    #[test]
    fn a_later_feed_takes_the_channel() {
        let mut both = Bench::new(1);
        both.add(1, 1000.0, 0.5, 1, vec![Some(0)]);
        both.run(SETTLED);
        let start = both.out[0].len();
        both.add(2, 2000.0, 0.25, 1, vec![Some(0)]);
        both.run(SETTLED + 20);

        // What the second feed plays on its own, added at the same moment.
        let mut second = Bench::new(1);
        second.run(SETTLED);
        second.add(2, 2000.0, 0.25, 1, vec![Some(0)]);
        second.run(SETTLED + 20);
        let first_audio = second.out[0]
            .iter()
            .position(|s| *s != 0.0)
            .expect("the second feed never played");

        let out = &both.out[0];
        // No gap: both tones peak together every millisecond, and through
        // a crossfade their sum never falls below the quieter one's peak,
        // less what the gains move within that millisecond (48 of 480).
        assert_no_gap(out, start - BLOCK, 0.25 * (1.0 - 48.0 / 480.0) - 1e-6);
        let error = db(amplitude(&out[out.len() - 10 * BLOCK..], 2000.0)) - db(0.25);
        assert!(error.abs() < 0.1, "second feed {error} dB off");
        assert!(
            out[first_audio + BLOCK..] == second.out[0][first_audio + BLOCK..],
            "the first feed is still heard 10 ms after the second began"
        );
    }

    #[test]
    fn a_feed_whose_audio_comes_late_fades_in_on_its_audio() {
        let mut bench = Bench::new(1);
        bench.add(1, 1000.0, 0.5, 1, vec![Some(0)]);
        // Nothing arrives until long after the card has been learned.
        bench.start_late(SETTLED as i64);
        bench.run(2 * SETTLED + 20);
        let out = &bench.out[0];
        let allowed = tone_step(1000.0, 0.5) + 1.0 / 480.0 + 1e-6;
        let step = largest_step(out);
        assert!(step <= allowed, "step of {step}, {allowed} allowed");
        let error = db(amplitude(&out[out.len() - 10 * BLOCK..], 1000.0)) - db(0.5);
        assert!(error.abs() < 0.1, "{error} dB off");
    }

    #[test]
    fn a_later_feed_whose_audio_comes_late_leaves_no_gap() {
        let mut bench = Bench::new(1);
        bench.add(1, 1000.0, 0.5, 1, vec![Some(0)]);
        bench.run(SETTLED);
        let start = bench.out[0].len();
        bench.add(2, 2000.0, 0.25, 1, vec![Some(0)]);
        bench.start_late(SETTLED as i64);
        bench.run(2 * SETTLED + 20);
        let out = &bench.out[0];
        assert_no_gap(out, start - BLOCK, 0.25 * (1.0 - 48.0 / 480.0) - 1e-6);
        let allowed = tone_step(1000.0, 0.5) + tone_step(2000.0, 0.25) + 1.0 / 480.0 + 1e-6;
        let step = largest_step(&out[start - BLOCK..]);
        assert!(step <= allowed, "step of {step}, {allowed} allowed");
        let error = db(amplitude(&out[out.len() - 10 * BLOCK..], 2000.0)) - db(0.25);
        assert!(error.abs() < 0.1, "second feed {error} dB off");
    }

    #[test]
    fn an_earlier_feed_whose_output_was_taken_before_it_played_stays_unheard() {
        let mut bench = Bench::new(1);
        bench.add(1, 1000.0, 0.5, 1, vec![Some(0)]);
        // The earlier feed's audio arrives only long after the later
        // feed has taken the output.
        bench.start_late(2 * SETTLED as i64);
        bench.add(2, 2000.0, 0.25, 1, vec![Some(0)]);
        bench.run(3 * SETTLED + 20);

        let mut alone = Bench::new(1);
        alone.add(2, 2000.0, 0.25, 1, vec![Some(0)]);
        alone.run(3 * SETTLED + 20);
        let error = db(amplitude(
            &alone.out[0][alone.out[0].len() - 10 * BLOCK..],
            2000.0,
        )) - db(0.25);
        assert!(error.abs() < 0.1, "the later feed alone is {error} dB off");
        assert!(
            bench.out[0] == alone.out[0],
            "the earlier feed was heard on an output already taken from it"
        );
    }

    /// Mixing with no fade under way gives the bits of mixing with every
    /// gain worked out, with fades that begin, end and cross in any block.
    #[test]
    fn mixing_is_to_the_bit_what_it_is_with_every_gain_worked_out() {
        let mut random = 0x9e37_79b9_7f4a_7c15u64;
        let mut next = |below: u64| {
            random ^= random << 13;
            random ^= random >> 7;
            random ^= random << 17;
            (random >> 11) % below
        };
        let (mut steady, mut fading) = (0, 0);
        for round in 0..300 {
            let channels = 1 + round % 9;
            let outputs = 1 + next(12) as usize;
            let map: Vec<Option<u16>> = (0..outputs)
                .map(|_| (next(3) > 0).then(|| next(channels as u64) as u16))
                .collect();
            let mut bench = Bench::new(outputs);
            let config = bench.config(1000.0, 0.5, channels, map);
            let Ok(mut now) = feed_state(config, RATE, outputs) else {
                continue; // a map with no output at all
            };
            let config = bench.config(1000.0, 0.5, channels, now.map.clone());
            let mut then = feed_state(config, RATE, outputs).unwrap();
            for _ in 0..40 {
                let frames = 48 + next(433) as usize;
                let scratch: Vec<f32> = (0..frames * channels)
                    .map(|_| next(1 << 24) as f32 / (1 << 23) as f32 - 1.0)
                    .collect();
                // Zeros of both signs and other feeds' audio are there.
                let mut a: Vec<f32> = (0..frames * outputs)
                    .map(|_| [0.0, -0.0, 0.3, -0.7][next(4) as usize])
                    .collect();
                let mut b = a.clone();
                let taken = (next(20) == 0).then(|| next(outputs as u64) as usize);
                let removed = next(60) == 0;
                for feed in [&mut now, &mut then] {
                    feed.scratch.clone_from(&scratch);
                    feed.removing |= removed;
                    feed.started = true;
                    feed.sounding = true;
                    if let Some(output) = taken {
                        feed.lost[output] = true;
                    }
                }
                match now.level == now.fade.len() && !now.removing {
                    true => steady += 1,
                    false => fading += 1,
                }
                now.mix_into(&mut a);
                then.mix_fading(&mut b, true);
                let same = a.iter().zip(&b).all(|(a, b)| a.to_bits() == b.to_bits());
                assert!(same, "other bits in round {round}");
                assert_eq!(now.level, then.level);
            }
        }
        assert!(steady > 1_000 && fading > 1_000, "{steady} {fading}");
    }

    /// The mixing alone, at any rate and in blocks of any size: feeds of
    /// made-up audio that start and are removed at exact frames.
    struct Hand {
        mixer: Mixer,
        rate: u32,
        /// Each feed's id, start, removal and audio by frame.
        feeds: Vec<HandFeed>,
    }

    type HandFeed = (FeedId, usize, usize, fn(usize) -> f32);

    const NEVER: usize = usize::MAX;

    impl Hand {
        fn new(rate: u32, outputs: usize) -> Self {
            let (_, commands) = sync_channel(1);
            let (retired, _) = sync_channel(64);
            Hand {
                mixer: Mixer::new(outputs, rate, commands, retired),
                rate,
                feeds: Vec::new(),
            }
        }

        /// Feeds of one channel, on the outputs named.
        fn add(&mut self, outputs: &[usize], from: usize, to: usize, audio: fn(usize) -> f32) {
            let all = self.mixer.device_channels;
            let map = (0..all).map(|o| outputs.contains(&o).then_some(0));
            let config = Bench::new(all).config(1000.0, 0.5, 1, map.collect());
            let id = FeedId(self.feeds.len() as u32);
            self.mixer
                .add(id, feed_state(config, self.rate, all).unwrap());
            self.feeds.push((id, from, to, audio));
        }

        /// `frames` frames in blocks of up to `block`, cut where a feed
        /// starts or is removed, output by output.
        fn play(&mut self, frames: usize, block: usize) -> Vec<Vec<f32>> {
            let outputs = self.mixer.device_channels;
            let mut out = vec![Vec::new(); outputs];
            let mut at = 0;
            while at < frames {
                let events = self.feeds.iter().flat_map(|f| [f.1, f.2]);
                let next = events.filter(|e| *e > at).min().unwrap_or(frames);
                let end = next.min(at + block).min(frames);
                for feed in &mut self.mixer.feeds {
                    let known = self.feeds.iter().find(|f| Some(f.0) == feed.id);
                    let (_, from, to, audio) = known.unwrap();
                    feed.just_started = at == *from;
                    feed.started = at >= *from;
                    feed.removing = at >= *to;
                    feed.sounding = true;
                    feed.scratch = (at..end).map(audio).collect();
                }
                let mut data = vec![0.0; (end - at) * outputs];
                self.mixer.mix(&mut data);
                for (output, out) in out.iter_mut().enumerate() {
                    out.extend(data.iter().skip(output).step_by(outputs));
                }
                at = end;
            }
            out
        }
    }

    /// The curve chosen by ear, as the sample listened to was made: a raised
    /// cosine, each frame at its middle.
    fn curve(frame: usize, frames: usize) -> f64 {
        let t = (frame as f64 + 0.5) / frames as f64;
        0.5 - 0.5 * (std::f64::consts::PI * t).cos()
    }

    /// The largest change of the curve's gain from a frame to the next.
    fn curve_step(frames: usize) -> f32 {
        (std::f64::consts::PI / 2.0 / frames as f64) as f32
    }

    fn sine(frame: usize) -> f32 {
        (frame as f64 * 0.13).sin() as f32 * 0.5
    }

    fn other_sine(frame: usize) -> f32 {
        (frame as f64 * 0.31 + 1.0).sin() as f32 * 0.8
    }

    #[test]
    fn a_fade_is_the_chosen_curve_over_5_ms_at_every_rate() {
        for (rate, frames) in [(44_100, 220), (48_000, 240), (96_000, 480)] {
            let mut hand = Hand::new(rate, 1);
            hand.add(&[0], 0, 5_000, |_| 1.0);
            hand.add(&[0], 2_000, NEVER, |_| 0.0);
            hand.add(&[0], 3_000, NEVER, |_| 1.0);
            hand.feeds[0].2 = NEVER;
            let out = &hand.play(4_000, 128)[0];
            for (from, rises) in [(0, true), (2_000, false), (3_000, true)] {
                for frame in 0..frames {
                    let gain = curve(frame, frames);
                    let expected = if rises { gain } else { 1.0 - gain };
                    let error = f64::from(out[from + frame]) - expected;
                    assert!(error.abs() < 1e-6, "{rate} Hz, frame {frame}: {error}");
                }
                let after = &out[from + frames..from + 1_000];
                let level = if rises { 1.0 } else { 0.0 };
                assert!(after.iter().all(|s| *s == level), "{rate} Hz: not over");
            }
            // And a feed removed goes the same way down.
            let mut hand = Hand::new(rate, 1);
            hand.add(&[0], 0, 1_000, |_| 1.0);
            let out = &hand.play(2_000, 128)[0];
            for frame in 0..frames {
                let error = f64::from(out[1_000 + frame]) - (1.0 - curve(frame, frames));
                assert!(error.abs() < 1e-6, "{rate} Hz, frame {frame}: {error}");
            }
            assert!(out[1_000 + frames..].iter().all(|s| *s == 0.0));
            assert!(hand.mixer.feeds.is_empty(), "the feed was not retired");
        }
    }

    /// The same signal on both: no dip and no bump. Different ones: never
    /// above the louder peak, nor further from the two than the curve has it.
    #[test]
    fn a_changeover_neither_swells_nor_dips() {
        let mut hand = Hand::new(RATE, 1);
        hand.add(&[0], 0, NEVER, sine);
        hand.add(&[0], 1_000, NEVER, sine);
        let out = &hand.play(2_000, 64)[0];
        for (frame, sample) in out.iter().enumerate().skip(240) {
            let error = sample - sine(frame);
            assert!(error.abs() < 1e-6, "frame {frame}: {error} off");
        }

        let mut hand = Hand::new(RATE, 1);
        hand.add(&[0], 0, NEVER, sine);
        hand.add(&[0], 1_000, NEVER, other_sine);
        let out = &hand.play(2_000, 64)[0];
        for (frame, sample) in out.iter().enumerate().take(1_240).skip(1_000) {
            let gain = curve(frame - 1_000, 240) as f32;
            let expected = sine(frame) * (1.0 - gain) + other_sine(frame) * gain;
            assert!((sample - expected).abs() < 1e-6, "frame {frame}");
            assert!(sample.abs() <= 0.8 + 1e-6);
        }
    }

    /// A third feed, or the first stream back again as a new feed, comes
    /// `after` frames into the fade: what is heard goes on from where it is.
    #[test]
    fn a_change_within_a_fade_goes_on_from_the_present_level() {
        for after in [1, 7, 48, 120, 200, 239, 240, 300] {
            // The same signal on all: nothing at all is heard of it.
            let mut hand = Hand::new(RATE, 1);
            for from in [0, 1_000, 1_000 + after, 1_000 + 2 * after] {
                hand.add(&[0], from, NEVER, sine);
            }
            let out = &hand.play(3_000, 48)[0];
            for (frame, sample) in out.iter().enumerate().skip(240) {
                let error = sample - sine(frame);
                assert!(error.abs() < 1e-6, "{after}: frame {frame} is {error} off");
            }
            // Levels of 1, -1 and 1 again: each step is the curves' own, of
            // two that overlap at most.
            let mut hand = Hand::new(RATE, 1);
            hand.add(&[0], 0, NEVER, |_| 1.0);
            hand.add(&[0], 1_000, NEVER, |_| -1.0);
            hand.add(&[0], 1_000 + after, NEVER, |_| 1.0);
            let out = &hand.play(3_000, 48)[0][240..];
            let step = largest_step(out);
            assert!(
                step <= 2.0 * 2.0 * curve_step(240),
                "{after}: a step of {step}"
            );
            assert!(out.iter().all(|s| s.abs() <= 1.0 + 1e-6));
            assert!(out[1_000 + after..].iter().all(|s| *s == 1.0));
        }
    }

    /// The feed that takes an output is itself removed within the fade: it
    /// goes back down, and what it took stays taken, without a jump.
    #[test]
    fn a_feed_removed_within_its_fade_leaves_no_step() {
        for after in [1, 60, 120, 239] {
            let mut hand = Hand::new(RATE, 2);
            hand.add(&[0, 1], 0, NEVER, |_| 1.0);
            hand.add(&[0], 1_000, 1_000 + after, |_| 1.0);
            let out = hand.play(2_000, 48);
            let step = largest_step(&out[0][240..]);
            assert!(step <= 2.0 * curve_step(240), "{after}: a step of {step}");
            assert!(out[0][1_240 + after..].iter().all(|s| *s == 0.0));
            assert!(out[1][240..].iter().all(|s| *s == 1.0), "output 2 changed");
            assert_eq!(hand.mixer.feeds.len(), 1, "the feed was not retired");
            // A third takes the output while the second is going.
            let mut hand = Hand::new(RATE, 1);
            hand.add(&[0], 0, NEVER, |_| 1.0);
            hand.add(&[0], 1_000, 1_000 + after, |_| 1.0);
            hand.add(&[0], 1_000 + 2 * after, NEVER, |_| 1.0);
            let out = hand.play(3_000, 48);
            let step = largest_step(&out[0][240..]);
            assert!(step <= 3.0 * curve_step(240), "{after}: a step of {step}");
            assert!(out[0][1_240 + 2 * after..].iter().all(|s| *s == 1.0));
        }
    }

    /// The feed that takes an output falls silent within the fade (its
    /// clock gone, its stream held): the one before it goes on fading out.
    #[test]
    fn a_feed_that_falls_silent_within_its_fade_brings_nothing_back() {
        let mut hand = Hand::new(RATE, 1);
        hand.add(&[0], 0, NEVER, |_| 1.0);
        hand.add(&[0], 960, NEVER, |_| 0.0);
        let before = hand.play(1_080, 120)[0][1_079];
        let mut rest = Vec::from([before]);
        for _ in 0..4 {
            for (feed, level) in hand.mixer.feeds.iter_mut().zip([1.0, 9.0]) {
                feed.just_started = false;
                feed.sounding = level == 1.0;
                feed.scratch = vec![level; 60];
            }
            let mut data = [0.0; 60];
            hand.mixer.mix(&mut data);
            rest.extend(data);
        }
        assert!(largest_step(&rest) <= curve_step(240), "{rest:?}");
        assert!(rest[121..].iter().all(|s| *s == 0.0));
    }

    /// Every place taken by feeds that have sounded and are silent now, their
    /// streams held, their interface away or the machine having slept: all
    /// removed, one added in the same breath plays.
    #[test]
    fn silent_feeds_removed_leave_their_places_at_once() {
        use anyway_stream::anchor::AnchorWriter;
        use anyway_stream::sleep::SleepMonitor;
        for silence in ["held", "away", "asleep"] {
            if silence == "asleep" && !cfg!(feature = "test-hooks") {
                continue; // A sleep cannot be made up without them.
            }
            let sleeps: &'static SleepMonitor = Box::leak(Box::new(SleepMonitor::new()));
            sleeps.poll();
            let mut bench = Bench::new(MAX_FEEDS);
            let mut anchors = Vec::new();
            for id in 0..MAX_FEEDS {
                let map = (0..MAX_FEEDS).map(|o| (o == id).then_some(0)).collect();
                let config = bench.config(1000.0, 0.5, 1, map);
                let mut feed = feed_state(config, RATE, MAX_FEEDS).unwrap();
                let anchor = AnchorWriter::watching(MEDIA.offset, &sleeps.cursor());
                feed.anchor_to(anchor.reader());
                anchors.push(anchor);
                let add = MixerCommand::Add(FeedId(id as u32), feed);
                bench.commands.try_send(add).unwrap();
            }
            bench.run(SETTLED);
            assert!(bench.mixer.feeds.iter().all(|f| f.started && f.sounding));
            match silence {
                "held" => anchors.iter_mut().for_each(|a| a.hold(MEDIA.offset)),
                "away" => anchors.iter_mut().for_each(|a| a.set_away(true)),
                #[cfg(feature = "test-hooks")]
                _ => sleeps.fake_sleep_for_test(2_000_000_000),
                #[cfg(not(feature = "test-hooks"))]
                _ => unreachable!(),
            }
            bench.run(2);
            assert!(bench.mixer.feeds.iter().all(|f| f.started && !f.sounding));
            (0..MAX_FEEDS).for_each(|id| bench.remove(id as u32));
            let map = (0..MAX_FEEDS).map(|o| (o == 0).then_some(0)).collect();
            bench.add(1_000, 2000.0, 0.25, 1, map);
            bench.run(SETTLED);
            let gone = bench.retired.try_iter().count();
            assert_eq!(gone, MAX_FEEDS, "{silence}: feeds given back");
            let last = &bench.out[0][bench.out[0].len() - 10 * BLOCK..];
            let error = db(amplitude(last, 2000.0)) - db(0.25);
            assert!(
                error.abs() < 0.1,
                "{silence}: the new feed is {error} dB off"
            );
        }
    }

    /// Held in the very block of its removal, or removed while held in the
    /// middle of taking an output: what is still heard there fades to its
    /// end, and only then is the feed let go.
    #[test]
    fn a_silent_feed_removed_cuts_off_nothing_still_heard() {
        let mut hand = Hand::new(RATE, 1);
        hand.add(&[0], 0, NEVER, |_| 1.0);
        hand.add(&[0], 960, NEVER, |_| 0.0);
        let before = hand.play(1_080, 120)[0][1_079];
        let mut rest = Vec::from([before]);
        for block in 0..8 {
            if let Some(feed) = hand.mixer.feeds.get_mut(1) {
                feed.sounding = false;
                feed.just_started = false;
                feed.scratch = vec![9.0; 60];
                assert!(block <= 2, "still there after block {block}");
            }
            if block == 0 {
                hand.mixer.remove(FeedId(1));
                assert_eq!(hand.mixer.feeds.len(), 2, "gone within its takeover");
            }
            hand.mixer.feeds[0].just_started = false;
            hand.mixer.feeds[0].scratch = vec![1.0; 60];
            let mut data = [0.0; 60];
            hand.mixer.mix(&mut data);
            rest.extend(data);
        }
        assert!(largest_step(&rest) <= curve_step(240), "{rest:?}");
        assert!(rest[121..].iter().all(|s| *s == 0.0));
        // One that sounds is faded, however soon after a silence.
        let mut hand = Hand::new(RATE, 1);
        hand.add(&[0], 0, NEVER, |_| 1.0);
        hand.play(480, 48);
        hand.mixer.remove(FeedId(0));
        assert_eq!(hand.mixer.feeds.len(), 1, "a feed that sounds was cut off");
    }

    #[test]
    fn blocks_of_any_size_give_the_same_samples() {
        let run = |block: usize| {
            let mut hand = Hand::new(RATE, 2);
            hand.add(&[0, 1], 0, NEVER, sine);
            hand.add(&[0], 1_000, NEVER, other_sine);
            hand.add(&[0, 1], 1_100, 2_500, sine);
            hand.add(&[1], 1_150, 1_250, other_sine);
            hand.play(4_000, block)
        };
        let one = run(1);
        for block in [32, 48, 64, 100, 128, 240, 256, 480, 512, 1_000, 1_024] {
            assert!(run(block) == one, "blocks of {block}");
        }
    }

    /// The whole mixer, its feeds timed and played as ever: from where the
    /// second is first heard, the same samples whatever the block.
    #[test]
    fn a_real_changeover_is_the_same_in_blocks_of_32_to_1024() {
        let run = |block: usize| {
            let mut bench = Bench::new(1);
            bench.add(1, 0.0, 0.5, 1, vec![Some(0)]);
            let mut data = vec![0.0f32; block];
            let mut out = Vec::new();
            for at in 0..48_000 / block {
                if at == 24_000 / block {
                    bench.add(2, 0.0, 0.25, 1, vec![Some(0)]);
                    let from = (at * block) as i64;
                    bench.tones[1].next = MEDIA.frame(PTP_START) + from;
                }
                let frame = (at * block) as i64;
                let now = MEDIA.frame(PTP_START) + frame;
                bench.tones.iter_mut().for_each(|t| t.write_until(now));
                let local = frame * 1_000_000_000 / i64::from(RATE);
                bench.mixer.render(&mut data, local + AHEAD_NS, AHEAD_NS);
                out.extend_from_slice(&data);
            }
            let settled = &out[24_000..];
            let level = settled[0];
            let first = settled.iter().position(|s| (*s - level).abs() > 1e-6);
            settled[first.expect("no changeover")..][..1_000].to_vec()
        };
        let one = run(32);
        assert!((one[999] - 0.25).abs() < 1e-4 && one[0] > 0.499);
        for block in [48, 64, 128, 240, 256, 480, 512, 1_024] {
            let out = run(block);
            let apart = out.iter().zip(&one).map(|(a, b)| (a - b).abs());
            let apart = apart.fold(0.0, f32::max);
            assert!(apart < 1e-6, "blocks of {block}: {apart} apart");
        }
    }

    /// Energy of `samples` between two frequencies, in dB of a full-scale
    /// sine, through a Blackman-Harris window (sidelobes under -92 dB).
    fn band_db(samples: &[f32], keep: impl Fn(f64) -> bool) -> f64 {
        let n = samples.len() as f64;
        let mut gain = 0.0;
        let windowed: Vec<f64> = (samples.iter().enumerate())
            .map(|(i, s)| {
                let x = TAU * i as f64 / n;
                let w = 0.35875 - 0.48829 * x.cos() + 0.14128 * (2.0 * x).cos()
                    - 0.01168 * (3.0 * x).cos();
                gain += w * w;
                f64::from(*s) * w
            })
            .collect();
        let mut energy = 0.0;
        for bin in 1..samples.len() / 2 {
            let freq = bin as f64 * f64::from(RATE) / n;
            if keep(freq) {
                let (sin, cos) = (TAU * bin as f64 / n).sin_cos();
                let (mut re, mut im, mut c, mut s) = (0.0, 0.0, 1.0f64, 0.0f64);
                for x in &windowed {
                    re += x * c;
                    im += x * s;
                    (c, s) = (c * cos - s * sin, s * cos + c * sin);
                }
                energy += re * re + im * im;
            }
        }
        10.0 * (4.0 * energy / (n * gain) + 1e-30).log10()
    }

    /// What a changeover between two tones adds outside them, at twelve
    /// places of their waves: the straight 10 ms it was until
    /// 0.1.0-beta.14 against the smooth 5 ms.
    #[test]
    fn a_changeover_is_heard_only_as_the_two_tones() {
        let mut worst = [f64::MIN; 3];
        for place in 0..12 {
            let mut bench = Bench::new(1);
            bench.add(1, 440.0, 0.5, 1, vec![Some(0)]);
            bench.run(SETTLED + place);
            let start = bench.out[0].len();
            bench.add(2, 1_010.0, 0.5, 1, vec![Some(0)]);
            bench.run(SETTLED);
            let mut second = Bench::new(1);
            second.run(SETTLED + place);
            second.add(2, 1_010.0, 0.5, 1, vec![Some(0)]);
            second.run(SETTLED);
            let heard = second.out[0].iter().position(|s| *s != 0.0).unwrap();
            assert!(heard > start);
            // 40 ms around the change, and as much of each tone alone.
            let window = |from: usize| &bench.out[0][from..from + 1_920];
            let change = window(heard - 720);
            let near = |f: f64, by: f64| (f - 440.0).abs() < by || (f - 1_010.0).abs() < by;
            let bands: [&dyn Fn(f64) -> bool; 3] =
                [&|f| !near(f, 500.0), &|f| f > 2_500.0, &|f| f > 5_000.0];
            for (worst, band) in worst.iter_mut().zip(bands) {
                *worst = worst.max(band_db(change, band));
            }
            let alone = band_db(window(heard - 2_880), bands[2]);
            assert!(alone < -100.0, "the tone alone is at {alone} dB");
        }
        println!("outside the tones by 500 Hz, above 2.5 kHz, above 5 kHz: {worst:.1?} dB");
        assert!(worst[2] < -90.0, "{} dB above 5 kHz", worst[2]);
    }

    /// Two changes of one stream's map whose feeds start in the same block
    /// (measured in Anyway Route on a busy machine: 1.25 of the level).
    #[test]
    fn two_feeds_that_start_in_one_block_do_not_swell() {
        let mut bench = Bench::new(1);
        bench.add(1, 1000.0, 0.5, 1, vec![Some(0)]);
        bench.run(SETTLED);
        let from = bench.out[0].len() - BLOCK;
        bench.add(2, 1000.0, 0.5, 1, vec![Some(0)]);
        bench.add(3, 1000.0, 0.5, 1, vec![Some(0)]);
        bench.run(SETTLED + 20);
        let out = &bench.out[0][from..];
        let highest = out.iter().fold(0.0f32, |p, s| p.max(s.abs()));
        assert!(highest < 0.505, "the 0.5 tone swells to {highest}");
        assert_no_gap(&bench.out[0], from, 0.49);
        let step = largest_step(out);
        assert!(step < 1.05 * tone_step(1000.0, 0.5), "a step of {step}");
    }

    /// The first of them is not heard at all where the second takes it, and
    /// is whole on the output only it has.
    #[test]
    fn a_feed_taken_in_the_block_it_starts_is_unheard_there_only() {
        let mut bench = Bench::new(2);
        bench.add(1, 1000.0, 0.5, 1, vec![Some(0), Some(0)]);
        bench.add(2, 2000.0, 0.5, 1, vec![Some(0), None]);
        // Feed 1 alone on output 2 is what it would be with no feed 2.
        bench.run(SETTLED + 20);
        let mut alone = Bench::new(2);
        alone.add(1, 1000.0, 0.5, 1, vec![Some(0), Some(0)]);
        alone.run(SETTLED + 20);
        assert!(bench.out[1] == alone.out[1], "output 2 changed");
        // And output 1 is what feed 2 alone would be.
        let mut second = Bench::new(2);
        second.add(2, 2000.0, 0.5, 1, vec![Some(0), None]);
        second.run(SETTLED + 20);
        assert!(bench.out[0] == second.out[0], "feed 1 is heard on output 1");
        assert_no_gap(&bench.out[0], bench.out[0].len() - 10 * BLOCK, 0.49);
    }

    #[test]
    fn a_feed_removed_in_the_block_it_starts_takes_nothing() {
        // The block in which the later feed's first audio plays.
        let mut probe = Bench::new(1);
        probe.run(SETTLED);
        probe.add(2, 2000.0, 0.25, 1, vec![Some(0)]);
        probe.start_late(SETTLED as i64);
        probe.run(2 * SETTLED);
        let first_audio = probe.out[0]
            .iter()
            .position(|s| *s != 0.0)
            .expect("the later feed never played");
        let starts = first_audio / BLOCK;

        let mut bench = Bench::new(1);
        bench.add(1, 1000.0, 0.5, 1, vec![Some(0)]);
        bench.run(SETTLED);
        bench.add(2, 2000.0, 0.25, 1, vec![Some(0)]);
        bench.start_late(SETTLED as i64);
        bench.run(starts - SETTLED);
        // Its removal arrives with its first audio.
        bench.remove(2);
        bench.run(SETTLED);
        let out = &bench.out[0];
        let error = db(amplitude(&out[out.len() - 10 * BLOCK..], 1000.0)) - db(0.5);
        assert!(error.abs() < 0.1, "the earlier feed is {error} dB off");
        let retired = bench
            .retired
            .try_recv()
            .expect("the later feed was not retired");
        assert_eq!(retired.id(), Some(FeedId(2)));
    }

    #[test]
    fn a_feed_counts_what_it_played_and_logs_its_silence() {
        use anyway_stream::delivery::SilenceCause;
        let mut bench = Bench::new(1);
        bench.add(1, 1000.0, 0.5, 1, vec![Some(0)]);
        bench.run(SETTLED + 10);
        // The network loses the next 20 ms.
        let hole_block = bench.block;
        let hole = bench.now_frame();
        bench.tones[0].write_until(hole);
        bench.tones[0].next = hole + 960;
        bench.run(20);
        let stats = bench.mixer.feeds[0].stats();
        let counts = stats.delivery();
        let blocks = (SETTLED + 30) as u64;
        assert_eq!(counts.delivered_frames, blocks * BLOCK as u64);
        assert_eq!(
            counts.audio_frames + counts.silent_frames,
            counts.delivered_frames
        );
        assert_eq!(counts.open, None);
        let mut runs = stats.silence_runs();
        let begun = runs.next_run().unwrap();
        assert_eq!(begun.cause, SilenceCause::NotStarted);
        assert_eq!(
            (begun.start_frame, begun.start_local_ns),
            (0, Some(AHEAD_NS))
        );
        let lost = runs.next_run().unwrap();
        assert_eq!(lost.cause, SilenceCause::Missing);
        assert_eq!(
            (lost.frames, lost.media_frames, lost.missing_frames),
            (960, 960, 960)
        );
        assert_eq!(lost.media_start, Some(MEDIA.timestamp(hole)));
        // Read 50 ms (the offset) after it was due to be sent.
        let due = hole_block * BLOCK_NS + OFFSET as i64 * 1_000_000_000 / RATE as i64;
        assert_eq!(lost.start_local_ns, Some(due));
        assert_eq!(runs.next_run(), None);
        assert_eq!(
            counts.silent_frames,
            begun.frames + lost.frames,
            "nothing else was silent"
        );
    }

    impl Bench {
        /// Blocks played with nothing written: the stream stalls.
        fn run_stalled(&mut self, blocks: usize) {
            let mut data = vec![0.0f32; BLOCK * self.device_channels];
            for _ in 0..blocks {
                let local = self.block * BLOCK_NS;
                self.mixer.render(&mut data, local + AHEAD_NS, AHEAD_NS);
                for (channel, out) in self.out.iter_mut().enumerate() {
                    out.extend(data.iter().skip(channel).step_by(self.device_channels));
                }
                self.block += 1;
            }
        }
    }

    /// The case seen on hardware: the sender restarts on timestamps half a
    /// day from the old offset's. Held while its description is read
    /// again, the feed plays silence of its own kind and resyncs not at
    /// all; re-anchored, it resyncs once and plays, its offset untouched.
    #[test]
    fn a_resync_says_whether_the_callback_or_the_clock_model_moved() {
        // The callback's time moves 100 ms beyond its frames: said so,
        // the model unchanged.
        let (mut bench, stats) = Bench::with_one_tone();
        bench.run(SETTLED + 20);
        assert_eq!(stats.read().2, 0);
        assert_eq!(stats.last_resync_detail(), None);
        bench.block += 10;
        bench.run(1);
        assert_eq!(stats.read().2, 1);
        let detail = stats.last_resync_detail().unwrap();
        assert_eq!(detail.rule, anyway_stream::playout::ResyncRule::Jump);
        assert_eq!(detail.ahead_ms, 5.0);
        assert_eq!(detail.callback_moved_ms, Some(100.0));
        assert_eq!(detail.model_moved_ms, None);
        // The clock model is republished 80 ms on: said so, the callback
        // keeping time.
        let (mut bench, stats) = Bench::with_one_tone();
        bench.run(SETTLED + 20);
        bench
            .clock
            .publish(Some(ClockModel::fixed(0, PTP_START + 80_000_000)));
        bench.run(1);
        assert_eq!(stats.read().2, 1);
        let detail = stats.last_resync_detail().unwrap();
        assert_eq!(detail.callback_moved_ms, Some(0.0));
        assert_eq!(detail.model_moved_ms, Some(80.0));
        assert!(detail.correction_ppm.is_finite());
    }

    #[test]
    fn a_held_stream_is_silent_of_its_own_kind_and_resyncs_once_when_reanchored() {
        use anyway_stream::delivery::SilenceCause;
        const SKEW: u32 = 2_000_000_000;
        let mut bench = Bench::new(1);
        let mut anchor = anyway_stream::anchor::AnchorWriter::new(MEDIA.offset);
        let config = bench.config(1000.0, 0.5, 1, vec![Some(0)]);
        let mut feed = feed_state(config, RATE, 1).unwrap();
        feed.anchor_to(anchor.reader());
        let stats = feed.stats();
        bench
            .commands
            .try_send(MixerCommand::Add(FeedId(1), feed))
            .unwrap();
        bench.run(SETTLED + 20);
        let offset = stats.offset();
        assert_eq!(stats.read().2, 0);
        // The restart: the ring is told, and the tone carries on on
        // timestamps SKEW frames on.
        let tone = &mut bench.tones[0];
        tone.writer.note_restart();
        tone.writer.reset();
        let skewed = |tone: &mut Tone, end: i64| {
            let mut samples = Vec::new();
            for frame in tone.next..end {
                let cycles = frame.rem_euclid(RATE as i64) as f64 * 1000.0 / RATE as f64;
                samples.push((cycles * TAU).cos() as f32 * 0.5);
            }
            if !samples.is_empty() {
                let at = MEDIA.timestamp(tone.next).wrapping_add(SKEW);
                tone.writer.put(at, &samples);
            }
            tone.next = tone.next.max(end);
        };
        anchor.hold(MEDIA.offset);
        let mut data = vec![0.0f32; BLOCK];
        for _ in 0..150 {
            let now = bench.now_frame();
            skewed(&mut bench.tones[0], now);
            bench
                .mixer
                .render(&mut data, bench.block * BLOCK_NS + AHEAD_NS, AHEAD_NS);
            assert!(data.iter().all(|s| *s == 0.0));
            bench.block += 1;
        }
        let held = stats.delivery();
        assert_eq!(
            held.open.map(|o| (o.waiting, o.frames)),
            Some((true, 150 * 480))
        );
        assert_eq!(stats.read().2, 0, "no resync while held");
        // The new description: re-anchored on the new offset.
        anchor.reanchor(MEDIA.offset.wrapping_add(SKEW));
        let mut played = Vec::new();
        for _ in 0..60 {
            let now = bench.now_frame();
            skewed(&mut bench.tones[0], now);
            bench
                .mixer
                .render(&mut data, bench.block * BLOCK_NS + AHEAD_NS, AHEAD_NS);
            played.extend_from_slice(&data);
            bench.block += 1;
        }
        assert_eq!(stats.read().2, 1, "one resync, at the re-anchor");
        assert_eq!(stats.offset(), offset, "the delay is as it was");
        let error = db(amplitude(&played[played.len() - 10 * BLOCK..], 1000.0)) - db(0.5);
        assert!(error.abs() < 0.1, "{error} dB off");
        let counts = stats.delivery();
        assert_eq!(
            counts.silent_frames_for(SilenceCause::AwaitingDescription),
            150 * 480
        );
        assert_eq!(
            counts.audio_frames + counts.silent_frames,
            counts.delivered_frames
        );
    }

    /// A stream 400 ms late, steadily: later than any delay covers. It
    /// plays as silence counted as late, the delay is not raised for it,
    /// and how late it is can be said.
    #[test]
    fn audio_later_than_any_delay_is_late_silence_and_said() {
        use anyway_stream::delivery::SilenceCause;
        let mut bench = Bench::new(1);
        let config = bench.config(1000.0, 0.5, 1, vec![Some(0)]);
        let feed = feed_state(config, RATE, 1).unwrap();
        let stats = feed.stats();
        bench
            .commands
            .try_send(MixerCommand::Add(FeedId(1), feed))
            .unwrap();
        bench.run(SETTLED + 20);
        let delay = stats.offset();
        assert_eq!(stats.take_late_beyond_ms(), None);
        let mut data = vec![0.0f32; BLOCK];
        for _ in 0..200 {
            let late_by = 400 * 48;
            let now = bench.now_frame();
            bench.tones[0].write_until(now - late_by);
            bench
                .mixer
                .render(&mut data, bench.block * BLOCK_NS + AHEAD_NS, AHEAD_NS);
            bench.block += 1;
        }
        assert_eq!(stats.offset(), delay, "not raised");
        let late = stats.take_late_beyond_ms().expect("said");
        assert!((340.0..460.0).contains(&late), "{late} ms");
        let counts = stats.delivery();
        let open = counts.open.map_or(0, |o| o.frames);
        let late_frames = counts.silent_frames_for(SilenceCause::Late);
        assert!(
            late_frames + open > 150 * 480,
            "{late_frames} late, {open} under way: {counts:?}"
        );
    }

    /// A card that plays long after it asked, as a Bluetooth or AirPlay
    /// output does: a stream is played on it whole, however its offset is
    /// made, and late packets still raise what is left for the network.
    #[test]
    fn a_card_with_a_long_delay_plays_whole() {
        type Made = fn() -> LinkOffset;
        let made: [(&str, Made); 4] = [
            ("automatic", || LinkOffset::automatic(RATE, 480)),
            ("told", || LinkOffset::told(RATE, 2_880)),
            ("two paths", || LinkOffset::redundant(RATE, 960, 12_000)),
            ("fixed", || LinkOffset::fixed(RATE, OFFSET)),
        ];
        for delay in [5, 90, 150, 240, 300, 800, 2_000] {
            for (what, link_offset) in made {
                let mut bench = Bench::new(1);
                let config = FeedConfig {
                    link_offset: link_offset(),
                    ..bench.config(1000.0, 0.5, 1, vec![Some(0)])
                };
                let feed = feed_state(config, RATE, 1).unwrap();
                let stats = feed.stats();
                let add = MixerCommand::Add(FeedId(1), feed);
                bench.commands.try_send(add).unwrap();
                // Learned in 0.2 s, and then the first audio it has.
                bench.run_slow(SETTLED + 20, delay, 0);
                let from = bench.out[0].len();
                bench.run_slow(100, delay, 0);
                let peaks = bench.out[0][from..].as_chunks::<48>().0.iter();
                let silent = peaks.filter(|ms| ms.iter().all(|s| s.abs() < 0.4)).count();
                let offset = stats.offset();
                assert_eq!(silent, 0, "{what}, {delay} ms: of 1000 ms; {offset:?}");
                if what != "automatic" {
                    continue;
                }
                // The packets come 40 ms later from now on.
                bench.run_slow(40, delay, 40);
                let from = bench.out[0].len();
                bench.run_slow(100, delay, 40);
                assert_no_gap(&bench.out[0], from, 0.4);
            }
        }
    }

    /// A card whose delay changes: what it says in one block alone changes
    /// nothing for long, and a long delay that comes, goes (another output
    /// takes over) or wanders is followed. Never silent for good, nor left
    /// far behind.
    #[test]
    fn a_cards_delay_that_changes_is_followed() {
        type Made = fn() -> LinkOffset;
        let made: [(&str, Made); 4] = [
            ("automatic", || LinkOffset::automatic(RATE, 480)),
            ("told", || LinkOffset::told(RATE, 2_880)),
            ("two paths", || LinkOffset::redundant(RATE, 960, 12_000)),
            ("fixed", || LinkOffset::fixed(RATE, 4_800)),
        ];
        // The delay in ms: at first, for one block (from the start, or
        // after 1 s), and from then on; and how far behind it may be left.
        type Change = (Option<i64>, i64, Option<i64>, i64, f64);
        let changes: [Change; 11] = [
            (None, 5, Some(3_000), 5, 500.0),
            (Some(3_000), 5, None, 5, 500.0),
            (None, 2_000, None, 5, 260.0),
            (None, 1_000, None, 5, 260.0),
            (None, 300, None, 5, 260.0),
            (None, 5, Some(1_000), 5, 500.0),
            (None, 5, None, 300, 560.0),
            (None, 5, None, 2_000, 2_260.0),
            (None, 300, None, 2_000, 2_260.0),
            (None, 2_000, None, 300, 560.0),
            (None, 2_000, Some(5), 2_000, 2_260.0),
        ];
        for (first, at, once, then, behind) in changes {
            for (what, link_offset) in made {
                let mut bench = Bench::new(1);
                let config = FeedConfig {
                    link_offset: link_offset(),
                    ..bench.config(1000.0, 0.5, 1, vec![Some(0)])
                };
                let feed = feed_state(config, RATE, 1).unwrap();
                let stats = feed.stats();
                let add = MixerCommand::Add(FeedId(1), feed);
                bench.commands.try_send(add).unwrap();
                if let Some(delay) = first {
                    bench.run_slow(1, delay, 0);
                }
                bench.run_slow(100, at, 0);
                if let Some(delay) = once {
                    bench.run_slow(1, delay, 0);
                }
                let from = bench.out[0].len();
                bench.run_slow(220, then, 0);
                let ms = bench.out[0][from..].as_chunks::<48>().0.iter();
                let quiet: Vec<bool> = ms.map(|ms| ms.iter().all(|s| s.abs() < 0.4)).collect();
                let (silent, last) = (
                    quiet.iter().filter(|q| **q).count(),
                    quiet[1_700..].iter().filter(|q| **q).count(),
                );
                let (offset, _) = stats.offset().unwrap();
                let told = format!(
                    "{what}: {first:?} {at} {once:?} {then}: {silent} ms silent, {offset} ms behind"
                );
                println!("measured: {told}");
                assert_eq!(last, 0, "{told}");
                assert!(silent < 700, "{told}");
                assert!(offset <= behind, "{told}");
            }
        }
        // Wandering between 150 and 250 ms.
        for (what, link_offset) in made {
            let mut bench = Bench::new(1);
            let config = FeedConfig {
                link_offset: link_offset(),
                ..bench.config(1000.0, 0.5, 1, vec![Some(0)])
            };
            let feed = feed_state(config, RATE, 1).unwrap();
            let add = MixerCommand::Add(FeedId(1), feed);
            bench.commands.try_send(add).unwrap();
            for n in 0..300 {
                bench.run_slow(1, 150 + (n * 37) % 100, 0);
            }
            let from = bench.out[0].len() - 100 * BLOCK;
            let ms = bench.out[0][from..].as_chunks::<48>().0.iter();
            let silent = ms.filter(|ms| ms.iter().all(|s| s.abs() < 0.4)).count();
            println!("measured: {what}, wandering: {silent} of 1000 ms silent");
            assert!(silent < 20, "{what}, wandering: {silent}");
        }
    }

    /// Whole milliseconds of `out` from `from` on: whether each is silent.
    fn silent_ms(out: &[f32], from: usize) -> Vec<bool> {
        let ms = out[from..].as_chunks::<48>().0.iter();
        ms.map(|ms| ms.iter().all(|s| s.abs() < 0.4)).collect()
    }

    /// A stream timed from its own packets on an output that becomes slower
    /// or faster while its packets run later or less late, in any order: it
    /// sounds again within 300 ms of the last change (of the lateness, once
    /// it is told), and then without a gap.
    #[test]
    fn a_stream_told_its_lateness_sounds_whatever_changes_and_in_what_order() {
        let mut slowest = 0;
        let mut check = |what: &str, phases: &[(i64, i64)]| {
            let mut bench = Bench::new(1);
            let config = FeedConfig {
                link_offset: LinkOffset::told(RATE, 2_880),
                ..bench.config(1000.0, 0.5, 1, vec![Some(0)])
            };
            let told = config.running_late.clone();
            let feed = feed_state(config, RATE, 1).unwrap();
            let add = MixerCommand::Add(FeedId(1), feed);
            bench.commands.try_send(add).unwrap();
            // The latest of the last ten seconds, as a receive tells it.
            let mut lates = vec![0; 5];
            for (n, &(card, late)) in phases.iter().enumerate() {
                // Told a second after it begins. If more was told already,
                // only the output's change is to be heard, from its start.
                let known = late <= *lates[lates.len() - 5..].iter().max().unwrap();
                let begins = bench.out[0].len();
                bench.run_slow(100, card, late);
                lates.extend([late, late]);
                let latest = lates[lates.len() - 5..].iter().max().unwrap();
                told.store((latest * 48) as u32, Ordering::Relaxed);
                let from = if known { begins } else { bench.out[0].len() };
                bench.run_slow(300, card, late);
                let silent = silent_ms(&bench.out[0], from);
                let sounds = silent.iter().rposition(|s| *s).map_or(0, |ms| ms + 1);
                slowest = slowest.max(sounds);
                assert!(sounds <= 300, "{what} {phases:?}, phase {n}: {sounds} ms");
            }
        };
        for then in [40, 70, 90, 300] {
            check("the card first", &[(5, 0), (then, 0), (then, 120)]);
            check("the packets first", &[(5, 0), (5, 120), (then, 120)]);
            check("both at once", &[(5, 0), (then, 120), (5, 0), (then, 60)]);
        }
        let mut state = 0x2545_f491_4f6c_dd1du64;
        let mut below = |n: u64| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            ((state >> 11) % n) as i64
        };
        let rounds = std::env::var("SLOWER_ROUNDS").map_or(4, |n| n.parse().unwrap());
        for _ in 0..rounds {
            let phases: Vec<_> = (0..8)
                .map(|_| {
                    let most = [90, 400][below(2) as usize];
                    (5 + below(most), below(370))
                })
                .collect();
            check("random", &phases);
        }
        println!("sounds at the latest {slowest} ms after");
    }

    /// The bench's clock, saying it is timed from the stream's packets
    /// when told to, as a receive's does once retimed.
    struct Retimable {
        clock: Arc<SharedStreamClock>,
        stream_timed: AtomicBool,
    }

    impl ClockSource for Retimable {
        fn clock(&self) -> Option<ClockModel> {
            self.clock.clock()
        }

        fn try_clock(&self) -> Option<Option<ClockModel>> {
            self.clock.try_clock()
        }

        fn stream_timed(&self) -> Option<bool> {
            Some(self.stream_timed.load(Ordering::Relaxed))
        }
    }

    #[test]
    fn a_feed_retimed_from_its_packets_plays_with_the_allowance_of_one() {
        let mut bench = Bench::new(1);
        let config = bench.config(1000.0, 0.5, 1, vec![Some(0)]);
        let clock = Arc::new(Retimable {
            clock: bench.clock.clone(),
            stream_timed: AtomicBool::new(false),
        });
        let config = FeedConfig {
            clock: clock.clone(),
            link_offset: LinkOffset::automatic(RATE, 480),
            ..config
        };
        let feed = feed_state(config, RATE, 1).unwrap();
        let stats = feed.stats();
        bench
            .commands
            .try_send(MixerCommand::Add(FeedId(1), feed))
            .unwrap();
        bench.run(SETTLED + 20);
        let (by_ptp, raises) = stats.offset().expect("playing");
        clock.stream_timed.store(true, Ordering::Relaxed);
        bench.run(20);
        let (retimed, raised) = stats.offset().expect("playing");
        assert!(
            (retimed - by_ptp - 50.0).abs() < 0.1,
            "{by_ptp} ms by PTP, {retimed} ms retimed"
        );
        assert_eq!(raised, raises + 1);
        // Back by PTP: not lowered.
        clock.stream_timed.store(false, Ordering::Relaxed);
        bench.run(20);
        assert_eq!(stats.offset(), Some((retimed, raised)));
    }

    fn only(id: u32) -> FeedSet {
        FeedSet::new(&[FeedId(id)]).unwrap()
    }

    /// Found by review: a raise 1 s into a glide restarted the playout at
    /// the glide's end and a little more, 5 ms less than the delay there
    /// was, which had been enough.
    #[test]
    fn a_raise_during_a_glide_never_cuts_the_delay() {
        let second = RATE as usize / BLOCK;
        // What the card needs more, once: within the delay there is, and
        // past it.
        for (more_us, restarts) in [(100, false), (3_000, false), (12_000, true)] {
            let mut bench = Bench::new(1);
            let stats = bench.add_automatic(1, vec![Some(0)]);
            bench.run(SETTLED + 20);
            // What the card needs: all of it but the network's 10 ms.
            let card = stats.offset().unwrap().0 - 10.0;
            let lower = MixerCommand::LowerNetwork(only(1), 2_000);
            bench.commands.try_send(lower).unwrap();
            bench.run(second);
            let (before, raises) = stats.offset().unwrap();
            let from = bench.out[0].len() - BLOCK;
            bench.run_ahead(1, AHEAD_NS + more_us * 1_000);
            let (after, raised) = stats.offset().unwrap();
            assert_eq!(raised, raises + 1, "{more_us}");
            assert!(after > before - 0.01, "{more_us}: {before}, then {after}");
            bench.run(second);
            let step = largest_step(&bench.out[0][from..]);
            let smooth = step <= tone_step(1000.0, 0.5) * 1.001;
            assert_eq!(smooth, !restarts, "{more_us}: {step}");
            // On its way to the raised end, not the old one.
            bench.run(20 * second);
            let (end, _) = stats.offset().unwrap();
            let needed = card + more_us as f64 / 1e3 + 2.0;
            if !restarts {
                assert!(end >= needed - 0.1 && end < before, "{more_us}: {end}");
            }
        }
    }

    #[test]
    fn feeds_told_together_stay_in_step_all_the_way() {
        let second = RATE as usize / BLOCK;
        let mut bench = Bench::new(2);
        let one = bench.add_automatic(1, vec![Some(0), None]);
        let other = bench.add_automatic(2, vec![None, Some(0)]);
        // The second's packets run 1 ms late: it can come down by less.
        bench.late.last().unwrap().store(48, Ordering::Relaxed);
        bench.run(SETTLED + 20);
        let before = one.offset().unwrap().0;
        assert_eq!(one.offset(), other.offset());
        let both = FeedSet::new(&[FeedId(1), FeedId(2), FeedId(99)]).unwrap();
        let lower = MixerCommand::LowerNetwork(both, 3_000);
        bench.commands.try_send(lower).unwrap();
        let from = bench.out[0].len();
        for _ in 0..16 {
            bench.run(second);
            assert_eq!(one.offset(), other.offset());
        }
        // By what both can: 10 ms to the 6 the second needs.
        let after = one.offset().unwrap().0;
        assert!((before - after - 4.0).abs() < 0.1, "{before}, {after}");
        assert_eq!(bench.out[0][from..], bench.out[1][from..], "to the sample");

        // One that cannot come down keeps the others where they are.
        let config = bench.config(1000.0, 0.5, 1, vec![Some(0), None]);
        let fixed = feed_state(config, RATE, 2).unwrap();
        let add = MixerCommand::Add(FeedId(3), fixed);
        bench.commands.try_send(add).unwrap();
        bench.run(SETTLED);
        bench.late.last().unwrap().store(0, Ordering::Relaxed);
        let set = FeedSet::new(&[FeedId(1), FeedId(3)]).unwrap();
        let lower = MixerCommand::LowerNetwork(set, 2_000);
        bench.commands.try_send(lower).unwrap();
        bench.run(2 * second);
        assert_eq!(one.offset().unwrap().0, after);
        assert!(FeedSet::new(&[FeedId(0); MAX_FEEDS + 1]).is_none());
    }

    #[test]
    fn a_feed_told_to_comes_down_slowly_without_a_gap() {
        let mut bench = Bench::new(1);
        let config = bench.config(1000.0, 0.5, 1, vec![Some(0)]);
        let config = FeedConfig {
            link_offset: LinkOffset::automatic(RATE, 480),
            ..config
        };
        let feed = feed_state(config, RATE, 1).unwrap();
        let stats = feed.stats();
        let add = MixerCommand::Add(FeedId(1), feed);
        bench.commands.try_send(add).unwrap();
        bench.run(SETTLED + 20);
        let (before, raises) = stats.offset().expect("playing");
        let playing = bench.out[0].len() - 10 * BLOCK;
        // 10 ms for the network to 3.
        let lower = MixerCommand::LowerNetwork(only(1), 3_000);
        bench.commands.try_send(lower).unwrap();
        let second = RATE as usize / BLOCK;
        bench.run(7 * second);
        let (halfway, _) = stats.offset().unwrap();
        assert!((before - halfway - 3.5).abs() < 0.1, "{before}, {halfway}");
        bench.run(8 * second);
        let (after, raised) = stats.offset().unwrap();
        assert!((before - after - 7.0).abs() < 0.1, "{before}, {after}");
        assert_eq!(raised, raises);
        assert_eq!(stats.resyncs.load(Ordering::Relaxed), 0);
        let heard = &bench.out[0][playing..];
        assert_no_gap(heard, 0, 0.49);
        assert!(largest_step(heard) <= tone_step(1000.0, 0.5) * 1.001);
    }

    #[test]
    fn a_backlog_read_at_once_after_a_stall_leaves_the_delay_alone() {
        let mut bench = Bench::new(1);
        let config = bench.config(1000.0, 0.5, 1, vec![Some(0)]);
        let config = FeedConfig {
            link_offset: LinkOffset::automatic(RATE, 480),
            ..config
        };
        let feed = feed_state(config, RATE, 1).unwrap();
        let stats = feed.stats();
        bench
            .commands
            .try_send(MixerCommand::Add(FeedId(1), feed))
            .unwrap();
        bench.run(SETTLED + 20);
        let before = stats.offset().unwrap();
        // Half a second with nothing, then 50 packets of it at once, then
        // the stream in time again.
        let stalled_at = bench.tones[0].next;
        bench.run_stalled(50);
        bench.tones[0].write_until(stalled_at + 50 * 48);
        bench.run_stalled(1);
        bench.run(50);
        assert_eq!(stats.offset(), Some(before), "the delay was raised");
    }

    #[test]
    #[should_panic(expected = "at least one channel")]
    fn a_mixer_for_a_device_of_no_channels_is_refused() {
        let (_commands, command_rx) = sync_channel(1);
        let (retired_tx, _retired) = sync_channel(1);
        Mixer::new(0, RATE, command_rx, retired_tx);
    }

    #[test]
    fn a_map_of_the_wrong_length_is_refused() {
        let mut bench = Bench::new(4);
        let config = bench.config(1000.0, 0.5, 2, vec![Some(0), Some(1)]);
        let error = feed_state(config, RATE, 4).unwrap_err();
        assert!(
            error.contains("2 entries") && error.contains("4 channels"),
            "{error}"
        );
    }

    #[test]
    fn a_map_naming_a_stream_channel_the_stream_lacks_is_refused() {
        let mut bench = Bench::new(4);
        let config = bench.config(1000.0, 0.5, 2, vec![Some(0), Some(1), Some(2), None]);
        let error = feed_state(config, RATE, 4).unwrap_err();
        assert!(error.contains("stream channel 2"), "{error}");
    }

    #[test]
    fn a_65th_feed_is_retired_at_once() {
        let mut bench = Bench::new(2);
        for id in 0..65 {
            bench.add(id, 1000.0, 0.1, 1, vec![Some(0), None]);
        }
        bench.run(1);
        let feed = bench.retired.try_recv().expect("nothing retired");
        assert_eq!(feed.id(), Some(FeedId(64)));
        assert!(bench.retired.try_recv().is_err());
    }

    #[test]
    fn a_retired_feed_waits_for_room_rather_than_being_dropped() {
        let mut bench = Bench::with_retired(2, 1);
        bench.add(1, 1000.0, 0.5, 1, vec![Some(0), None]);
        bench.add(2, 2000.0, 0.25, 1, vec![None, Some(0)]);
        bench.run(SETTLED);
        bench.remove(1);
        bench.remove(2);
        bench.run(2);
        let first = bench.retired.try_recv().expect("nothing retired");
        assert!(bench.retired.try_recv().is_err(), "the channel holds one");
        bench.run(1);
        let second = bench.retired.try_recv().expect("the second was lost");
        let mut ids = [first.id(), second.id()];
        ids.sort_by_key(|id| id.map(|FeedId(n)| n));
        assert_eq!(ids, [Some(FeedId(1)), Some(FeedId(2))]);
    }
}

#[cfg(test)]
#[path = "mixer_attack.rs"]
mod attack;

#[cfg(test)]
#[path = "mixer_start.rs"]
mod start;
